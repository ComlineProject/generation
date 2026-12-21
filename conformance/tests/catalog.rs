//! The catalog every generator's claims report is made against.
//!
//! Specification owns it, as `codegen.json`; `spec/` vendors it
//! (`vendor-codegen.sh`), and `Feature::ALL` must list its features, in its
//! order, with its titles and descriptions. A feature lands in the spec first.

use std::fs;
use std::path::Path;

use comline_codegen::features::Feature;

#[test]
fn the_features_are_the_specs() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/codegen.json");
    let spec: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let wanted: Vec<(&str, &str, &str)> = spec["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let s = |k: &str| f[k].as_str().unwrap();
            (s("id"), s("title"), s("description"))
        })
        .collect();
    let found: Vec<(&str, &str, &str)> = Feature::ALL
        .iter()
        .map(|f| (f.id(), f.title(), f.description()))
        .collect();
    assert!(
        found == wanted,
        "`Feature::ALL` isn't specification's codegen.json (spec/REV): change the spec's catalog first, then re-vendor with vendor-codegen.sh <rev>\n\
         found:  {found:#?}\nwanted: {wanted:#?}"
    );
}
