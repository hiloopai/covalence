//! Reproduce branch memory and checkpoint pack measurements using deterministic trees.

use std::collections::HashMap;

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::{
    BranchPack, Child, CidDict, CompactBranch, Layout, LexiconLayout, LexiconTree, Node,
    PackBranch, baseline_branch_memory_bytes,
};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

const ENTRIES: u32 = 24_000;
const CHECKPOINTS: i64 = 11;

fn entries(workload: usize) -> Vec<(Bytes, Value)> {
    let teams = ["core", "docs", "runtime", "storage", "testing", "tooling"];
    let mut entries: Vec<_> = (0..ENTRIES)
        .map(|i| {
            let team = teams[i as usize % teams.len()];
            let digest = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, &i.to_le_bytes());
            let key: Bytes = match workload {
                0 => match i % 5 {
                    0 => format!("refs/tags/v{}.{}.{}", i / 1000, i / 100 % 10, i % 100),
                    1 => format!("refs/remotes/origin/{team}/integration/{i:05}"),
                    _ => format!("refs/heads/feature/{team}/task-{i:05}"),
                }
                .into(),
                1 => {
                    let oid: String = digest.digest()[..20]
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect();
                    format!("vc.cov.git.repo.v1/{team}/service-{}/obj/{oid}", i % 37).into()
                }
                2 => if i % 3 == 0 {
                    format!("milawa/checkpoint/{team}/stage-{}/record-{i:05}", i % 23)
                } else {
                    format!(
                        "silmaril/level05/theorem/{team}/book-{}/lemma-{i:05}",
                        i % 23
                    )
                }
                .into(),
                _ => Bytes::copy_from_slice(&digest.digest()[..16 + i as usize % 17]),
            };
            (key, Value::Integer(i64::from(i)))
        })
        .collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    entries
}

struct Record {
    children: Vec<Child>,
    wire: usize,
}

fn branches(cas: &dyn Cas, cid: Cid<Bdasl>, records: &mut Vec<Record>) -> usize {
    let bytes = cas.get(&cid.into()).unwrap().unwrap();
    match LexiconLayout::decode(Value::decode(&bytes).unwrap()).unwrap() {
        Node::Leaf(_) => 0,
        Node::Branch(children) => {
            let depth = 1 + children
                .iter()
                .map(|child| branches(cas, child.cid, records))
                .max()
                .unwrap();
            records.push(Record {
                children,
                wire: bytes.len(),
            });
            depth
        }
    }
}

fn ratio(before: usize, after: usize) -> f64 {
    before as f64 / after as f64
}

fn measurements() {
    println!(
        "| Workload | Branches | Children | Baseline decoded B | Compact decoded B | Decoded ratio | Baseline payload B | Compact payload B | Payload ratio | Shared CID slots |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for (workload, name) in [
        "Git refs",
        "ObjectIndex",
        "Silmaril / Milawa",
        "Opaque keys",
    ]
    .into_iter()
    .enumerate()
    {
        let cas = MemoryCas::default().into_dyn();
        let tree = LexiconTree::build(cas.clone(), entries(workload)).unwrap();
        let mut records = Vec::new();
        assert!(branches(&*cas, tree.root(), &mut records) >= 2);
        let mut dict = CidDict::default();
        let mut children = 0;
        let mut baseline = 0;
        let mut compact = 0;
        let mut baseline_payload = 0;
        let mut compact_payload = 0;
        for record in &records {
            let branch = CompactBranch::from_children(&record.children, &mut dict).unwrap();
            children += branch.len();
            baseline += baseline_branch_memory_bytes(&record.children);
            compact += branch.memory_bytes();
            baseline_payload += record
                .children
                .iter()
                .map(|child| 36 + 8 + child.key.len())
                .sum::<usize>();
            compact_payload += branch.payload_bytes();
        }
        let decoded_ratio = ratio(baseline, compact);
        println!(
            "| {name} | {} | {children} | {baseline} | {compact} | {decoded_ratio:.3}x | {baseline_payload} | {compact_payload} | {:.3}x | {} |",
            records.len(),
            ratio(baseline_payload, compact_payload),
            dict.len(),
        );
        if workload < 3 {
            assert!(baseline >= 3 * compact, "{name}: {decoded_ratio:.3}x");
        }
    }
    println!(
        "\nDecoded bytes measure branch representations. The shared CID dictionary, cache wrappers, and allocator overhead are outside these per-branch measurements."
    );
}

fn checkpoints() {
    let cas = MemoryCas::default().into_dyn();
    let keys = entries(0);
    let mut tree = LexiconTree::build(cas.clone(), keys.iter().cloned()).unwrap();
    let mut records = Vec::new();
    let mut bases = Vec::new();
    let mut previous = HashMap::new();
    for revision in 0..CHECKPOINTS {
        if revision > 0 {
            for edit in 0..4 {
                let key = keys[(revision as usize * 997 + edit * 3989) % keys.len()]
                    .0
                    .clone();
                tree = tree.insert(key, Value::Integer(-revision)).unwrap();
            }
        }
        let start = records.len();
        branches(&*cas, tree.root(), &mut records);
        let mut latest = HashMap::new();
        for (index, record) in records.iter().enumerate().skip(start) {
            // Branch levels may share a first key. Include the number of keys
            // under the branch to match the same level across checkpoints.
            let count = record.children.iter().map(|child| child.count).sum::<u64>();
            let identity = (record.children[0].key.clone(), count);
            bases.push(previous.get(&identity).copied());
            latest.insert(identity, index);
        }
        previous = latest;
    }
    let branches: Vec<_> = records
        .iter()
        .zip(bases)
        .map(|(record, parent_or_base)| PackBranch {
            children: &record.children,
            parent_or_base,
        })
        .collect();
    let wire = records.iter().map(|record| record.wire).sum::<usize>();
    let packed = BranchPack::encode(&branches).unwrap();
    let branch_count = branches.len();
    let decoded = BranchPack::decode(&packed).unwrap();
    for (children, original) in decoded.into_iter().zip(records) {
        let before = LexiconLayout::encode(&Node::Branch(original.children))
            .unwrap()
            .encode()
            .unwrap();
        let after = LexiconLayout::encode(&Node::Branch(children))
            .unwrap()
            .encode()
            .unwrap();
        assert_eq!(before, after);
    }
    println!("\n| Checkpoints | Branch records | Raw DRISL B | Packed B | Wire ratio |");
    println!("| ---: | ---: | ---: | ---: | ---: |");
    println!(
        "| {CHECKPOINTS} | {} | {wire} | {} | {:.3}x |",
        branch_count,
        packed.len(),
        ratio(wire, packed.len())
    );
}

#[cfg(not(test))]
fn main() {
    measurements();
    checkpoints();
}

#[cfg(test)]
#[test]
fn realistic_trees_meet_decoded_branch_reduction() {
    measurements();
    checkpoints();
}
