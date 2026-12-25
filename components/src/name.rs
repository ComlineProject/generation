use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The owner of Comline's own components.
const OFFICIAL: &str = "comline";

/// A component's name: `<owner>/<name>`, as in `comline/rust`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);

impl Name {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn owner(&self) -> &str {
        self.0.split_once('/').expect("checked when made").0
    }

    /// Whether it names one of Comline's own. The name alone proves nothing
    /// about who made the file.
    pub fn is_official(&self) -> bool {
        self.owner() == OFFICIAL
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Name {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        // Lowercase only, so two names never differ by case alone.
        let part = |p: &str| {
            p.starts_with(|c: char| c.is_ascii_lowercase())
                && !p.ends_with('-')
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        };
        match text.split_once('/') {
            Some((owner, name)) if part(owner) && part(name) => Ok(Name(text.to_string())),
            _ => Err(format!(
                "`{text}` isn't a component's name: one is `<owner>/<name>`, in lowercase letters, \
                 digits and `-`, like `comline/rust`"
            )),
        }
    }
}

impl TryFrom<String> for Name {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Name> for String {
    fn from(name: Name) -> String {
        name.0
    }
}
