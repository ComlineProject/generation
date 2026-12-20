//! `features.json`, at the repository root: the catalog every generator's
//! claims report is made against (`features::catalog`), for an observatory to
//! read. `CONFORMANCE_BLESS=1` rewrites it, and a stale one fails here.

use std::fs;
use std::path::Path;

use comline_codegen::features;

#[test]
fn the_catalog_is_current() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../features.json");
    let wanted = serde_json::to_string_pretty(&features::catalog()).unwrap() + "\n";
    if std::env::var_os("CONFORMANCE_BLESS").is_some() {
        fs::write(&path, wanted).unwrap();
    } else {
        let found = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            found == wanted,
            "`features.json` is out of date - run with CONFORMANCE_BLESS=1"
        );
    }
}
