//! Compare pinned SHA-1 commit roots and a shallow history frontier.
//!
//! Takes a Git directory, tip, comma-separated input commit IDs, then the
//! omitted parent IDs. Git supplies only raw commit bodies; the checked
//! object view rehashes each body before the evaluator receives it.

use std::{collections::BTreeSet, env, process::Command, sync::Arc, time::Instant};

use covalence_cas_memory::MemoryCas;
use covalence_git_object::{Absence, Kind, MemoryObjects, ObjectFormat, to_hex};
use covalence_git_query::{Answer, Limits, Reason, Scope, history, roots};

fn main() {
    let mut args = env::args().skip(1);
    let repo = args.next().expect("Git repository directory");
    let parse = |id: &str| ObjectFormat::Sha1.from_hex(id).expect("SHA-1 object ID");
    let tip = parse(&args.next().expect("history tip"));
    let input = args
        .next()
        .expect("commit IDs separated by comma")
        .split(',')
        .map(parse)
        .collect::<BTreeSet<_>>();
    assert!(input.contains(&tip));
    let omitted = args.map(|id| parse(&id)).collect::<BTreeSet<_>>();
    assert!(input.is_disjoint(&omitted));

    let load = Instant::now();
    let mut objects = MemoryObjects::new(ObjectFormat::Sha1);
    for id in &input {
        let body = Command::new("git")
            .args([
                "-C",
                &repo,
                "-c",
                "protocol.allow=never",
                "cat-file",
                "commit",
                &to_hex(id),
            ])
            .output()
            .expect("run Git");
        assert!(body.status.success(), "no local commit {}", to_hex(id));
        objects
            .insert_claimed(*id, Kind::Commit, body.stdout.into())
            .unwrap();
    }
    for id in omitted {
        objects.mark_absent(id, Absence::Shallow);
    }
    println!("load-ns {}", load.elapsed().as_nanos());

    let cas = Arc::new(MemoryCas::default());
    let start = Instant::now();
    let Answer::Complete(found) = roots(&objects, cas.clone(), &input, Limits::default()).unwrap()
    else {
        panic!("the pinned inputs must have complete commit headers");
    };
    println!("roots-ns {}", start.elapsed().as_nanos());
    for id in found.rows {
        println!("root {}", to_hex(&id));
    }

    let start = Instant::now();
    let answer = history(&objects, cas, &BTreeSet::from([tip]), Limits::default()).unwrap();
    println!("history-ns {}", start.elapsed().as_nanos());
    let Answer::Partial { known, frontier } = answer else {
        panic!("expected a shallow frontier");
    };
    for id in known.rows.intersection(&input) {
        println!("history-available {}", to_hex(id));
    }
    for gap in frontier {
        let (Scope::Commit(id), Reason::Absent(Absence::Shallow)) = (&gap.scope, gap.reason) else {
            panic!("unexpected history gap: {gap:?}");
        };
        println!("frontier-shallow {}", to_hex(id));
    }
}
