//! A generator known only by its description, as the same [`Generator`] a
//! built-in one registers: the checks that read a generator's support table,
//! versions and documentation links then treat both alike.

use std::sync::Mutex;

use eyre::eyre;

use crate::docs::Topic;
use crate::features::{Feature, Since, State, Support};
use crate::protocol::{LanguageInfo, SupportInfo};
use crate::versions::{LangVersion, Versions};
use crate::{fingerprint, Generator};

/// `info` as a [`Generator`]. It can be asked anything but to generate, which
/// fails: that takes the program that was described.
///
/// - A feature or topic this build doesn't know, from a newer generator, is left
///   out.
/// - A version that isn't one is an error, since `info` may come from anywhere.
///
/// A [`Generator`] holds what lives as long as the program, so each distinct
/// description is kept in memory, once.
pub fn generator(info: &LanguageInfo) -> Result<Generator, String> {
    static KNOWN: Mutex<Vec<(LanguageInfo, Generator)>> = Mutex::new(Vec::new());
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, generator)) = known.iter().find(|(i, _)| i == info) {
        return Ok(*generator);
    }
    check(info)?;
    let generator = keep(info);
    known.push((info.clone(), generator));
    Ok(generator)
}

/// Every version in `info` is one: the checks count on it.
fn check(info: &LanguageInfo) -> Result<(), String> {
    let versions = &info.versions;
    let gates = info.support.iter().filter_map(|s| s.since.as_ref());
    let all = [&versions.floor, &versions.verified_up_to]
        .into_iter()
        .chain(&versions.changes)
        .chain(gates.map(|(version, _)| version));
    for version in all {
        if LangVersion::parse(version).is_none() {
            return Err(format!(
                "its description for `{}` has the version `{version}`, which isn't one",
                info.id
            ));
        }
    }
    Ok(())
}

fn keep(info: &LanguageInfo) -> Generator {
    let support = info.support.iter().filter_map(|s| {
        let feature = Feature::from_id(&s.feature)?;
        Some((feature, support(s)?))
    });
    let docs = info
        .docs
        .iter()
        .filter_map(|(topic, url)| Some((Topic::from_id(topic)?, text(url))));
    Generator {
        language: text(&info.id),
        ext: text(&info.ext),
        version: text(&info.version),
        generate: |_| {
            Err(eyre!(
                "this generator is only described here, and can't be run"
            ))
        },
        support: list(support),
        versions: Versions {
            floor: text(&info.versions.floor),
            changes: list(info.versions.changes.iter().map(|c| text(c))),
            verified_up_to: text(&info.versions.verified_up_to),
            forward_compatible: info.versions.forward_compatible,
        },
        docs: list(docs),
        // Its responses state their own fingerprint.
        api_revision: 0,
        parts: fingerprint::no_parts,
    }
}

fn support(info: &SupportInfo) -> Option<Support> {
    Some(Support {
        state: State::from_id(&info.state)?,
        note: info.note.as_deref().map(text),
        tracking: info.tracking.as_deref().map(text),
        since: info.since.as_ref().map(|(version, why)| Since {
            version: text(version),
            why: text(why),
        }),
    })
}

fn text(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

fn list<T>(items: impl Iterator<Item = T>) -> &'static [T] {
    Box::leak(items.collect::<Vec<T>>().into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: Generator = Generator {
        language: "rust",
        ext: "rs",
        version: "0.3.0",
        generate: |_| Ok(vec![]),
        support: &[
            (Feature::ALL[0], Support::supported()),
            (
                Feature::ALL[1],
                Support::partial("a limit")
                    .tracked("core#1")
                    .from("1.75.0", "a reason"),
            ),
            (Feature::ALL[2], Support::ignored("no effect")),
            (Feature::ALL[3], Support::unsupported("not yet")),
        ],
        versions: Versions {
            floor: "1.70.0",
            changes: &["1.75.0"],
            verified_up_to: "1.99.0",
            forward_compatible: false,
        },
        docs: &[(Topic::Connections, "https://x/connections")],
        api_revision: 1,
        parts: fingerprint::no_parts,
    };

    #[test]
    fn a_description_gives_back_the_generator_it_came_from() {
        let info = LanguageInfo::from(&REAL);
        let described = generator(&info).unwrap();
        assert_eq!(described.support, REAL.support);
        assert_eq!(described.versions, REAL.versions);
        assert_eq!(described.docs, REAL.docs);
        // So describing it again is the same description.
        assert_eq!(LanguageInfo::from(&described), info);
    }

    #[test]
    fn the_same_description_is_kept_once() {
        let info = LanguageInfo::from(&REAL);
        let (one, two) = (generator(&info).unwrap(), generator(&info).unwrap());
        assert!(std::ptr::eq(one.support, two.support));
    }

    #[test]
    fn what_a_newer_generator_adds_is_left_out() {
        let mut info = LanguageInfo::from(&REAL);
        info.support[0].feature = "from-the-future".into();
        info.support[1].state = "almost".into();
        info.docs.insert("a-new-topic".into(), "https://x".into());
        let described = generator(&info).unwrap();
        assert_eq!(described.support, &REAL.support[2..]);
        assert_eq!(described.docs, REAL.docs);
    }

    #[test]
    fn a_version_that_is_not_one_is_refused() {
        let break_one: [fn(&mut LanguageInfo); 4] = [
            |i| i.versions.floor = "old".into(),
            |i| i.versions.verified_up_to = String::new(),
            |i| i.versions.changes.push("1.x".into()),
            |i| i.support[1].since = Some(("soon".into(), "why".into())),
        ];
        for change in break_one {
            let mut info = LanguageInfo::from(&REAL);
            change(&mut info);
            let refused = generator(&info).unwrap_err();
            assert!(refused.contains("which isn't one"), "{refused}");
        }
    }

    #[test]
    fn it_does_not_generate() {
        let described = generator(&LanguageInfo::from(&REAL)).unwrap();
        let bytes = crate::protocol::encode(&crate::protocol::Request::describe()).unwrap();
        let mut registry = crate::Registry::new();
        registry.register(described);
        // It can be listed and described like any other.
        assert!(matches!(
            crate::protocol::respond(&registry, &bytes),
            crate::protocol::Response::Describe(d) if d.languages == [LanguageInfo::from(&REAL)]
        ));
    }
}
