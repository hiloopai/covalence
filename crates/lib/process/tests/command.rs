use covalence_lib_process::{AbsolutePath, Argv, RelativeName};

#[test]
fn commands_reject_ambiguous_paths_and_embedded_nuls() {
    for name in [
        "", "/a", "a/", "a//b", ".", "a/../b", "a/./b", r"a\b", "a\0b", "a\nb",
    ] {
        assert!(name.parse::<RelativeName>().is_err(), "{name:?}");
    }
    assert!("x".repeat(255).parse::<RelativeName>().is_ok());
    assert!("x".repeat(256).parse::<RelativeName>().is_err());

    for path in ["", "a", "//", "/a/", "/a/../b", "/a\0"] {
        assert!(path.parse::<AbsolutePath>().is_err(), "{path:?}");
    }
    assert!(Argv::new(Vec::<String>::new()).is_err());
    assert!(Argv::new([""]).is_err());
    assert!(Argv::new(["a", "b\0"]).is_err());
    assert!(Argv::new(["a", ""]).is_ok());
}
