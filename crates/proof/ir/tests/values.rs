use covalence_proof_ir::{Name, Natural};
#[test]
fn literals_cannot_smuggle_source_syntax_or_lose_precision() {
    for invalid in ["", "01", "-1", " 2", "1; axiom p : False"] {
        assert!(Natural::new(invalid).is_err());
    }
    let huge = "9999999999999999999999999999999999999999999999999";
    assert_eq!(Natural::new(huge).unwrap().digits(), huge);
    assert_ne!(Name::new(["A.B"]).unwrap(), Name::new(["A", "B"]).unwrap());
    assert!(Name::new([""]).is_err());
}
