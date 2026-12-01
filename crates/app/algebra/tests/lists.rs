use covalence_app_algebra::{logic::LogicShell, numeral};
use serde_json::json;

fn result(sheet: &serde_json::Value) -> &serde_json::Value {
    &sheet["steps"].as_array().unwrap().last().unwrap()["receipt"]["judgment"]["rhs"]["args"][1]
}

#[test]
fn list_mode_exposes_universal_laws_and_checked_inspection_without_assumptions() {
    let mut shell = LogicShell::default();
    let start = shell.start("lists").unwrap();
    let theorems = start["theorems"].as_array().unwrap();
    assert_eq!(theorems.len(), 18);
    let expected = covalence_math_list::expected_theorems();
    for entry in theorems {
        let name = entry["name"].as_str().unwrap();
        let statement = expected.iter().find(|(key, _)| key == name).unwrap();
        let rhs = covalence_math_hol::canonical_syntax(&statement.1);
        assert_eq!(
            entry["receipt"]["judgment"],
            json!({"$type":"vc.cov.judgment","lhs":{"$type":"vc.cov.tm#all","args":[]},"rhs":rhs})
        );
    }
    for (command, expected) in [
        ("len [0, 1, 255]", numeral(3)),
        ("len []", numeral(0)),
        ("at 2 [0, 1, 255]", numeral(255)),
        (
            "cat [7, 8] [9]",
            covalence_math_list::list(
                &covalence_app_algebra::nat(),
                &[numeral(7), numeral(8), numeral(9)],
            ),
        ),
        (
            "flatten [[7, 8], [], [9]]",
            covalence_math_list::list(
                &covalence_app_algebra::nat(),
                &[numeral(7), numeral(8), numeral(9)],
            ),
        ),
        ("bytes-len [0, 255]", numeral(2)),
        (
            "bytes-at 1 [0, 255]",
            covalence_math_bytes::byte_literal(255),
        ),
        (
            "bytes-cat [0] [255]",
            covalence_math_bytes::bytes_literal(&[0, 255]),
        ),
    ] {
        let checked = shell.command(command).unwrap();
        assert_eq!(result(&checked), &expected, "{command}");
        let receipt = &checked["steps"].as_array().unwrap().last().unwrap()["receipt"];
        assert_eq!(receipt["judgment"]["lhs"]["args"], json!([]));
        assert_eq!(
            shell.replay(receipt["proof"].as_str().unwrap()).unwrap()["receipt"],
            *receipt
        );
    }
    let expanded = shell.command("bytes [0, 255]").unwrap();
    assert_eq!(
        result(&expanded),
        &covalence_math_list::list(
            &covalence_math_bytes::byte_type(),
            &[
                covalence_math_bytes::byte_literal(0),
                covalence_math_bytes::byte_literal(255)
            ]
        )
    );
}

#[test]
fn malformed_lists_and_failed_byte_bounds_preserve_the_proof_sheet() {
    let mut shell = LogicShell::default();
    shell.start("lists").unwrap();
    let before = shell.snapshot().unwrap();
    for command in [
        "len [-1]",
        "len [1.5]",
        "len [true]",
        "len {}",
        "len [1] [2]",
        "at -1 [0]",
        "at 1 [0]",
        "at 0 []",
        "cat [0] [false]",
        "flatten [0]",
        "bytes [256]",
        "bytes [-1]",
        "bytes [1.5]",
        "bytes-at 2 [0,255]",
        "bytes-at 0 []",
        "bytes-cat [0] [256]",
        "bytes [0] trailing",
        "assume forged",
    ] {
        assert!(shell.command(command).is_err(), "{command}");
        assert_eq!(shell.snapshot().unwrap(), before, "{command}");
    }
    let checked = shell.command("bytes-len []").unwrap();
    assert_eq!(result(&checked), &numeral(0));
    assert_eq!(
        checked["steps"].as_array().unwrap().len(),
        before["steps"].as_array().unwrap().len() + 1
    );
    assert_eq!(checked["theorems"], before["theorems"]);
    assert!(shell.start("unrecognized").is_err());
    assert_eq!(shell.snapshot().unwrap(), checked);
}
