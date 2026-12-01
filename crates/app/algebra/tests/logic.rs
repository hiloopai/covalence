use covalence_app_algebra::logic::LogicShell;
#[test]
fn logic_modes_expose_checked_contexts_and_commands_keep_authority() {
    let mut shell = LogicShell::default();
    let prop = shell.start("propositional").unwrap();
    assert_eq!(prop["theorems"].as_array().unwrap().len(), 4);
    let modus = prop["theorems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "modus_ponens")
        .unwrap();
    assert_eq!(
        modus["receipt"]["judgment"]["lhs"]["args"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let proof = modus["receipt"]["proof"].as_str().unwrap();
    assert_eq!(shell.replay(proof).unwrap()["receipt"], modus["receipt"]);
    let hol = shell.start("hol").unwrap();
    let n = hol["steps"].as_array().unwrap().len();
    let refl = shell.command("refl x").unwrap();
    assert_eq!(
        refl["steps"][n]["receipt"]["judgment"]["lhs"]["args"],
        serde_json::json!([])
    );
    let forall = shell.command(&format!("forall {n} x")).unwrap();
    assert_eq!(
        forall["steps"][n + 1]["receipt"]["judgment"]["rhs"]["$type"],
        "vc.cov.tm#forall"
    );
    let specialized = shell.command(&format!("specialize {} 7", n + 1)).unwrap();
    assert_eq!(
        specialized["steps"][n + 2]["receipt"]["judgment"]["rhs"]["args"][0]["value"]["$bytes"],
        "Bw"
    );
    assert!(shell.command("symm 99999").is_err());
    assert!(shell.command("assume evil").is_ok());
    let last = shell.snapshot().unwrap()["steps"].as_array().unwrap().len() - 1;
    assert!(shell.command(&format!("forall {last} evil")).is_ok()); // Nat variable is distinct from Bool evil.
    assert!(shell.command(&format!("specialize {n} 7")).is_err());
    assert!(shell.start("unknown").is_err());
}
