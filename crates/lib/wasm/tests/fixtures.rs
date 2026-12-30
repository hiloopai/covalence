use std::{fs, path::Path};

fn fixtures(write: bool) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors");
    for file in fs::read_dir(root).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "wat") {
            let bytes = wat::parse_file(&path).unwrap();
            let binary = path.with_extension("wasm");
            if write {
                fs::write(binary, bytes).unwrap();
            } else {
                assert_eq!(bytes, fs::read(binary).unwrap(), "{}", path.display());
            }
        }
    }
}

#[test]
fn checked_in_binaries_match_sources() {
    fixtures(false);
}

#[test]
#[ignore = "regenerates the shared corpus"]
fn regenerate() {
    fixtures(true);
}
