use super::*;

#[test]
fn replays_lean_inode_lifecycle() {
    let trace: Vec<serde_json::Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../prototypes/cas-provider-laws/vectors/inode-lifecycle.json"
    )))
    .unwrap();
    let mut table = Inodes::new(1 << 20, 128 << 20);
    table.limit_paths = 2; // One reusable slot plus the permanent root.
    for (i, row) in trace.iter().enumerate() {
        let number = |field: &str| row[field].as_u64().unwrap();
        let arg = number("arg");
        let name = number("name");
        let generation = number("generation");
        match row["op"].as_str().unwrap() {
            "lookup" => {
                let result = table.lookup(Path::parse(arg.to_string()).unwrap(), None);
                if name == arg {
                    assert_eq!(result.unwrap(), (2, generation), "row {i}");
                } else {
                    assert_eq!(
                        result.unwrap_err().raw_os_error(),
                        Some(libc::ENOSPC),
                        "row {i}"
                    );
                }
            }
            "forget" => table.forget(2, arg),
            "open" => {
                let result = table.open(2, arg);
                if name != 0 && arg == generation {
                    result.unwrap();
                } else {
                    assert_eq!(
                        result.unwrap_err().raw_os_error(),
                        Some(libc::ESTALE),
                        "row {i}"
                    );
                }
            }
            "close" => table.close(2),
            other => panic!("unknown vector operation {other}"),
        }
        assert_eq!(
            table.slots.get(1).map_or(0, |slot| slot.generation),
            generation,
            "row {i}"
        );
        if name == 0 {
            assert_eq!(
                table.path(2).unwrap_err().raw_os_error(),
                Some(libc::ESTALE),
                "row {i}"
            );
        } else {
            assert_eq!(
                table.path(2).unwrap(),
                (Path::parse(name.to_string()).unwrap(), generation),
                "row {i}"
            );
            let Occupant::Live(identity) = &table.slots[1].occupant else {
                unreachable!()
            };
            assert_eq!(
                (identity.lookups, identity.opens),
                (number("lookups"), number("opens")),
                "row {i}"
            );
        }
    }
}

#[test]
fn exhausted_generations_retire_the_slot_without_wrapping() {
    let mut table = Inodes::new(1 << 20, 128 << 20);
    let path = Path::parse("old").unwrap();
    let (ino, _) = table.lookup(path.clone(), None).unwrap();
    table.slots[1].generation = u64::MAX - 1;
    table.forget(ino, 1);
    assert_eq!(table.lookup(path.clone(), None).unwrap(), (ino, u64::MAX));
    table.forget(ino, 1);
    assert!(matches!(table.slots[1].occupant, Occupant::Retired));
    assert_eq!(table.lookup(path, None).unwrap(), (ino + 1, 1));
    table.forget(1, u64::MAX);
    assert_eq!(table.path(1).unwrap(), (Path::root(), 1));
}

#[test]
fn resolved_records_stop_at_the_budget_and_reuse_released_space() {
    let mut table = Inodes::new(RESOLVED_SLOTS + 2, 1 << 20);
    let resolved = || {
        Some(Resolved {
            reads: super::super::ReadPath::new(),
            attributes: (crate::backend::Kind::Directory, 0),
            directory: None,
        })
    };
    for i in 0..RESOLVED_SLOTS {
        let path = Path::parse(format!("n{i}")).unwrap();
        table.lookup(path, resolved()).unwrap();
    }
    let path = Path::parse("overflow").unwrap();
    let (extra, generation) = table.lookup(path.clone(), resolved()).unwrap();
    assert!(table.identity(extra).unwrap().0.resolved.is_none());
    assert_eq!(table.resolved_count, RESOLVED_SLOTS);

    table.forget(2, 1);
    assert_eq!(table.resolved_count, RESOLVED_SLOTS - 1);
    assert_eq!(table.lookup(path, resolved()).unwrap(), (extra, generation));
    assert!(table.identity(extra).unwrap().0.resolved.is_some());
    assert_eq!(table.resolved_count, RESOLVED_SLOTS);
}
