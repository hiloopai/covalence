use std::{hint::black_box, time::Instant};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::map;
use covalence_lib_dasl::Value;
use covalence_proto_milawa_corpus::{Arena, Node, NodeId, Reader, ingest, verify_corpus};

const FIXTURE: &str = include_str!("../../fixtures/eleven.events");
const PARSE_RUNS: usize = 250;
const BUILD_RUNS: usize = 25;
const DIFF_SWEEPS: usize = 250;

pub fn run() -> crate::Result<()> {
    let mut levels = vec![Vec::new()];
    let mut nodes = 0;
    let mut dense = 0;
    let mut tree = 0;
    Reader::new(FIXTURE).events(|event| {
        let arena = event.arena();
        nodes += arena.nodes().len();
        dense += arena.encode()?.len();
        tree += tree_value(arena, arena.root()).encode()?.len();
        if let Some(target) = event.epoch_target() {
            assert_eq!(target as usize, levels.len() + 1);
            levels.push(Vec::new());
        }
        levels.last_mut().unwrap().push(arena.to_sexpr()?);
        Ok(())
    })?;
    let events = levels.iter().map(Vec::len).sum::<usize>();
    let start = Instant::now();
    for _ in 0..PARSE_RUNS {
        Reader::new(black_box(FIXTURE)).events(|event| {
            black_box(event);
            Ok(())
        })?;
    }
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "Fixture: {} events, {nodes} nodes, {} input bytes, {} levels",
        events,
        FIXTURE.len(),
        levels.len()
    );
    println!(
        "Parse + lower ({PARSE_RUNS} runs): {:.0} events/s, {:.0} nodes/s, {:.3} MB/s",
        (events * PARSE_RUNS) as f64 / seconds,
        (nodes * PARSE_RUNS) as f64 / seconds,
        (FIXTURE.len() * PARSE_RUNS) as f64 / seconds / 1_000_000.0,
    );
    println!(
        "DRISL size: {dense} arena bytes, {tree} naive tree bytes, {:.3}x tree/arena",
        tree as f64 / dense as f64
    );

    let cas = std::sync::Arc::new(MemoryCas::default());
    let baseline = ingest(cas.clone(), FIXTURE)?;
    assert_eq!(verify_corpus(cas.clone(), baseline.root)?, baseline);
    let start = Instant::now();
    for _ in 0..BUILD_RUNS {
        assert_eq!(
            ingest(std::sync::Arc::new(MemoryCas::default()), FIXTURE)?,
            baseline
        );
    }
    println!(
        "Full CAS + checkpoints + sets ({BUILD_RUNS} fresh builds): {:.3} ms/build",
        start.elapsed().as_secs_f64() * 1000.0 / BUILD_RUNS as f64
    );

    let mut reversed = String::new();
    for (level, rows) in levels.iter_mut().enumerate() {
        // Leave the promotion first in successor slices.
        let independent = usize::from(level != 0);
        rows[independent..].reverse();
        for text in rows {
            reversed.push_str(text);
            reversed.push('\n');
        }
    }
    assert_eq!(
        ingest(std::sync::Arc::new(MemoryCas::default()), &reversed)?,
        baseline
    );
    println!(
        "Repeated-run and reversed within-level event order: identical manifest, checkpoints and set CIDs"
    );
    println!("Root: {}; {} stored blocks", baseline.root, cas.len());

    let start = Instant::now();
    let mut changes = 0;
    for _ in 0..DIFF_SWEEPS {
        for pair in baseline.levels.windows(2) {
            let from = Map::open(cas.clone(), pair[0].world.declarations);
            let to = Map::open(cas.clone(), pair[1].world.declarations);
            for entry in from.diff_iter(&to)? {
                black_box(entry?);
                changes += 1;
            }
        }
    }
    let diffs = DIFF_SWEEPS * (levels.len() - 1);
    println!(
        "Map::diff_iter ({diffs} adjacent diffs, {changes} changes, fresh map handles): {:.3} us/diff",
        start.elapsed().as_secs_f64() * 1_000_000.0 / diffs as f64
    );
    Ok(())
}

// Expand sharing into pair lists, preserving the atom types in DRISL.
fn tree_value(arena: &Arena, id: NodeId) -> Value {
    match arena.node(id).unwrap() {
        Node::Nil => Value::Null,
        Node::Sym(_) => map([("symbol", Value::String(arena.symbol(id).unwrap().into()))]),
        Node::Int(_) => {
            let decimal = arena.integer(id).unwrap();
            decimal.parse().map_or_else(
                |_| map([("integer", Value::String(decimal.into()))]),
                Value::Integer,
            )
        }
        Node::Str(_) => Value::String(arena.string(id).unwrap().into()),
        Node::Cons { car, cdr } => {
            Value::List(vec![tree_value(arena, car), tree_value(arena, cdr)])
        }
        Node::Import(_) => unreachable!("synthetic fixture is local"),
    }
}
