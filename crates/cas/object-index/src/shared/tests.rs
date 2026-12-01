//! Forced schedules and reopened-head checks. The first two tests come from
//! the group-commit model.

use super::*;
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Error as CasError;
use covalence_lib_cid::O256;
use covalence_lib_dasl::Value;
use serde_json::json;
use std::{collections::BTreeSet, sync::atomic::AtomicBool, thread};

fn domain(n: u8) -> DomainId {
    DomainId(O256::from_array([n; 32]))
}
fn obj(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}
fn base(cas: Arc<dyn Cas>) -> ObjectIndex {
    let mut h = ObjectIndex::empty(cas).unwrap();
    for i in 0..100 {
        h = h.put(obj(i), &Value::Null).unwrap();
    }
    for a in 0..3 {
        for i in 0..=a {
            h = h.attach(domain(a), obj(i)).unwrap().0;
        }
    }
    h
}

// Block one named reader in backing I/O after it has cloned the head.
#[derive(Default)]
struct Back {
    mem: MemoryCas,
    hold: AtomicBool,
    parked: AtomicBool,
}
impl Get for Back {
    fn get_unchecked(&self, k: &Cid) -> Result<Option<Bytes>, CasError> {
        if thread::current().name() == Some("slow-reader") && self.hold.load(Ordering::SeqCst) {
            self.parked.store(true, Ordering::SeqCst);
            until(|| !self.hold.load(Ordering::SeqCst));
        }
        self.mem.get_unchecked(k)
    }
}
impl Put for Back {
    fn put(&self, b: Bytes) -> Result<Cid, CasError> {
        self.mem.put(b)
    }
}
impl AsyncGet for Back {
    fn aget_unchecked<'a>(&'a self, k: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(k))
    }
}
impl AsyncPut for Back {
    fn aput(&self, b: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(b))
    }
}
impl Cas for Back {}
fn until(mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < end, "schedule did not reach checkpoint");
        thread::sleep(Duration::from_micros(100));
    }
}

#[derive(Default)]
struct Control {
    entered: AtomicUsize,
    granted: AtomicUsize,
    fail: AtomicUsize,
    failed_after_blocks: AtomicUsize,
    recorded: Mutex<BTreeMap<u64, Cid<Bdasl>>>,
}
impl Control {
    fn commit(&self, cas: &dyn Cas, b: &[Bytes], g: u64, r: Cid<Bdasl>) -> Result<(), Error> {
        let call = self.entered.fetch_add(1, Ordering::SeqCst) + 1;
        until(|| self.granted.load(Ordering::SeqCst) >= call);
        for (i, block) in b.iter().enumerate() {
            cas.put(block.clone())?;
            if call == self.fail.load(Ordering::SeqCst) && i == b.len() / 2 {
                assert!(i + 1 < b.len());
                self.failed_after_blocks.fetch_add(i + 1, Ordering::SeqCst);
                return Err(Error::MissingBlock { cid: r });
            }
        }
        assert!(self.recorded.lock().unwrap().insert(g, r).is_none());
        Ok(())
    }
    fn at(&self, n: usize) {
        until(|| self.entered.load(Ordering::SeqCst) == n)
    }
    fn allow(&self, n: usize) {
        self.granted.store(n, Ordering::SeqCst)
    }
    fn check(&self, h: &SharedHead, cas: Arc<dyn Cas>, a: u8, i: u8, t: Attached) {
        let (current, g) = h.head();
        assert!(g >= t.generation);
        let committed =
            ObjectIndex::open(cas, self.recorded.lock().unwrap()[&t.generation]).unwrap();
        for v in [committed, current] {
            assert_eq!(v.slot_for(domain(a), obj(i)).unwrap(), Some(t.number));
            assert_eq!(v.identify(domain(a), t.number).unwrap(), Some(obj(i)));
        }
    }
}

#[test]
fn scheduled_publication_races() {
    let back = Arc::new(Back::default());
    let log = Arc::new(Control::default());
    let b = base(back.clone());
    let b = ObjectIndex::open(back.clone(), b.root()).unwrap();
    log.recorded.lock().unwrap().insert(10, b.root());
    let h = SharedHead::new(b.clone(), 10, {
        let c = log.clone();
        let s = back.clone();
        move |blocks: &[Bytes], g, r| c.commit(&*s, blocks, g, r)
    });
    let ack = |a: u8, i: u8| {
        let t = h.attach(domain(a), obj(i))?;
        log.check(&h, back.clone(), a, i, t);
        Ok::<_, Error>(t)
    };
    // Detached publish overlaps an actual pre-reserve read and 36 attachers
    // (12 distinct tickets). The detached winner consumes their first number.
    let winner = b.attach(domain(0), obj(10)).unwrap().0;
    thread::scope(|s| {
        back.hold.store(true, Ordering::SeqCst);
        let stale = thread::Builder::new()
            .name("slow-reader".into())
            .spawn_scoped(s, || ack(0, 10))
            .unwrap();
        until(|| back.parked.load(Ordering::SeqCst));
        let pubber = s.spawn(|| h.publish(10, winner.root()));
        log.at(1);
        let jobs: Vec<_> = (0..36)
            .map(|i| {
                let f = &ack;
                s.spawn(move || f(0, 10 + i % 12))
            })
            .collect();
        until(|| h.queue.lock().open.len() == 12);
        assert!(!jobs.iter().any(|j| j.is_finished()));
        assert_eq!(h.head().1, 10);
        assert_eq!(h.publish(10, winner.root()).unwrap(), None);
        log.allow(usize::MAX);
        assert_eq!(pubber.join().unwrap().unwrap(), Some(11));
        for j in jobs {
            j.join().unwrap().unwrap();
        }
        // All groups are idle, but the old reader is still active.
        {
            let q = h.queue.lock();
            assert!(!q.leader && !q.reserved.is_empty());
        }
        back.hold.store(false, Ordering::SeqCst);
        assert_eq!(stale.join().unwrap().unwrap().number.get(), 2);
    });

    // Keep one old reader alive across success + injected failure to test the
    // rollback maps without allowing idle cleanup to hide a stale counter.
    let first = log.entered.load(Ordering::SeqCst) + 1;
    log.allow(first - 1);
    log.fail.store(first + 1, Ordering::SeqCst);
    thread::scope(|s| {
        back.parked.store(false, Ordering::SeqCst);
        back.hold.store(true, Ordering::SeqCst);
        let stale = thread::Builder::new()
            .name("slow-reader".into())
            .spawn_scoped(s, || ack(2, 77))
            .unwrap();
        until(|| back.parked.load(Ordering::SeqCst));
        let solitary = s.spawn(|| ack(0, 30));
        log.at(first);
        let (old, g) = h.head();
        assert_eq!(h.publish(g, old.root()).unwrap(), None);
        let group: Vec<_> = (0..36u8)
            .map(|i| {
                let f = &ack;
                s.spawn(move || f(i % 3, 40 + i % 18))
            })
            .collect();
        // Each pair of equal requests now owns/joins one ticket; +1 reference
        // for each of open, reserved, and each of the two blocked clients.
        until(|| {
            let q = h.queue.lock();
            q.open.len() == 18 && q.open.iter().all(|t| Arc::strong_count(t) >= 4)
        });
        log.allow(first);
        log.at(first + 1);
        solitary.join().unwrap().unwrap();
        let (after, g2) = h.head();
        assert_eq!(g2, g + 1);
        assert_eq!(h.publish(g2, after.root()).unwrap(), None);
        let later: Vec<_> = (0..12u8)
            .map(|i| {
                let f = &ack;
                s.spawn(move || f(i % 3, 60 + i))
            })
            .collect();
        until(|| h.queue.lock().open.len() == 12);
        assert!(!group.iter().chain(&later).any(|j| j.is_finished()));
        assert_eq!(h.publish(g2, after.root()).unwrap(), None);
        log.allow(first + 1);
        let mut causes = 0;
        for j in group.into_iter().chain(later) {
            match j.join().unwrap() {
                Err(Error::MissingBlock { .. }) => causes += 1,
                Err(Error::Aborted) => (),
                other => panic!("unexpected result {other:?}"),
            }
        }
        assert_eq!(causes, 1);
        assert!(log.failed_after_blocks.load(Ordering::SeqCst) > 0);
        assert_eq!((h.head().0.root(), h.head().1), (after.root(), g2));
        {
            let q = h.queue.lock();
            assert_eq!(q.next, q.durable);
            assert!(q.open.is_empty() && !q.leader);
        }
        log.allow(usize::MAX);
        back.hold.store(false, Ordering::SeqCst);
        stale.join().unwrap().unwrap();
        let mut retries = Vec::new();
        for i in 0..18 {
            let f = &ack;
            retries.push(s.spawn(move || f(i % 3, 40 + i)));
        }
        for i in 0..12 {
            let f = &ack;
            retries.push(s.spawn(move || f(i % 3, 60 + i)));
        }
        for r in retries {
            r.join().unwrap().unwrap();
        }
    });
    // Force a fresh idle transition (the late reader may have taken a fast path).
    ack(2, 98).unwrap();
    let (last, _) = h.head();
    for a in 0..3 {
        let mut wanted: BTreeSet<_> = (0..=a).map(obj).collect();
        if a == 0 {
            wanted.extend((10..22).map(obj));
            wanted.insert(obj(30));
        }
        if a == 2 {
            wanted.extend([obj(77), obj(98)]);
        }
        for i in 0..18 {
            if i % 3 == a {
                wanted.insert(obj(40 + i));
            }
        }
        for i in 0..12 {
            if i % 3 == a {
                wanted.insert(obj(60 + i));
            }
        }
        let len = wanted.len() as u64;
        assert_eq!(last.cursor(domain(a)).unwrap(), len);
        for n in 1..=len {
            assert!(
                wanted.remove(
                    &last
                        .identify(domain(a), NonZeroU64::new(n).unwrap())
                        .unwrap()
                        .unwrap()
                )
            );
        }
        assert!(wanted.is_empty());
    }
    let q = h.queue.lock();
    assert!(q.reserved.is_empty() && q.next.is_empty() && q.durable.is_empty());
    println!(
        "36 overlapping duplicate attachers during publish; 18 failed tickets + 12 followers; {} partial blocks; 30 retried; all ACKs matched generation and live head",
        log.failed_after_blocks.load(Ordering::SeqCst)
    );
}

/// A reopened domain can have a bound number above its stored counter. The
/// scenario is also checked by `ArenaGroupCommit.Stored`.
fn reopened_vector() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../../prototypes/cas-provider-laws/vectors/arena-group-commit-reopened.json"
    ))
    .unwrap()
}

fn small(value: &serde_json::Value) -> u8 {
    u8::try_from(value.as_u64().unwrap()).unwrap()
}

/// Store the vector's domain: its counter and reciprocal bindings, over the
/// objects of `base`. Hashes are valid; only the rows disagree.
fn inconsistent(cas: Arc<dyn Cas>, v: &serde_json::Value) -> ObjectIndex {
    let a = domain(small(&v["arena"]));
    let number = |n: u64| crate::encode_number(NonZeroU64::new(n).unwrap());
    let b = base(cas.clone());
    let mut edits = vec![(
        crate::key(a, 0, &[]),
        number(v["counter"].as_u64().unwrap()),
    )];
    for row in v["bound"].as_array().unwrap() {
        let (n, id) = (row[0].as_u64().unwrap(), obj(small(&row[1])));
        let target = Value::Bytes(Bytes::copy_from_slice(id.0.as_bytes()));
        edits.push((crate::key(a, 1, &n.to_be_bytes()), target));
        edits.push((crate::key(a, 2, id.0.as_bytes()), number(n)));
    }
    edits.sort_by(|x, y| x.0.cmp(&y.0));
    // Replace the domain's rows from `base` with the vector's.
    let mut names = b.names.clone();
    for (key, _) in b.names.range(..).unwrap().map(Result::unwrap) {
        if key[..32] == a.0.as_bytes()[..] {
            names = names.remove(key).unwrap();
        }
    }
    let edits = edits
        .into_iter()
        .map(|(k, v)| covalence_cas_prolly::Edit::Insert(k, v));
    let names = names.apply(edits).unwrap();
    let fixture = ObjectIndex::snapshot(cas.clone(), b.objects.clone(), names, None).unwrap();
    ObjectIndex::open(cas, fixture.root()).unwrap()
}

fn is_behind<T>(result: &Result<T, Error>, a: DomainId, counter: u64, bound: u64) -> bool {
    matches!(result, Err(Error::InconsistentCounter { domain: x, counter: c, bound: b })
        if *x == a && *c == counter && b.get() == bound)
}

/// replayed from the Lean vector: a group must not
/// replace an acknowledged binding that sits above a damaged counter. With
/// `check_counters` off, the group's own check of every destination catches it.
fn batch_preserves_earlier_ack_on_inconsistent_cursor(check_counters: bool) {
    let v = reopened_vector();
    let cas = MemoryCas::default().into_dyn();
    let a = domain(small(&v["arena"]));
    let counter = v["counter"].as_u64().unwrap();
    let (old, three) = (
        obj(small(&v["existing"][0])),
        v["existing"][1].as_u64().unwrap(),
    );
    let group = v["group"].as_array().unwrap();
    let (fresh_x, fresh_y) = (obj(small(&group[0][0])), obj(small(&group[1][0])));
    let opened = inconsistent(cas.clone(), &v);
    // The sequential writer refuses the domain too.
    assert!(is_behind(&opened.attach(a, fresh_x), a, counter, three));
    let ctl = Arc::new(Control::default());
    let mut shared = SharedHead::new(opened, 1, {
        let (ctl, cas) = (ctl.clone(), cas.clone());
        move |b: &[Bytes], g, r| ctl.commit(&*cas, b, g, r)
    });
    shared.check_counters = check_counters;
    let before = shared.attach(a, old).unwrap();
    assert_eq!((before.number.get(), before.generation), (three, 1));
    let (x, y) = thread::scope(|s| {
        let leader = s.spawn(|| shared.attach(domain(0), obj(30)));
        ctl.at(1);
        let x = s.spawn(|| shared.attach(a, fresh_x));
        if check_counters {
            let x = x.join().unwrap();
            let y = shared.attach(a, fresh_y);
            ctl.allow(usize::MAX);
            leader.join().unwrap().unwrap();
            return (x, y);
        }
        until(|| shared.queue.lock().open.len() == 1);
        let y = s.spawn(|| shared.attach(a, fresh_y));
        until(|| shared.queue.lock().open.len() == 2);
        // Both queued with the numbers the model reserves.
        let numbers: Vec<_> = shared
            .queue
            .lock()
            .open
            .iter()
            .map(|t| t.number.get())
            .collect();
        assert_eq!(json!(numbers), json!([group[0][1], group[1][1]]));
        ctl.allow(usize::MAX);
        leader.join().unwrap().unwrap();
        (x.join().unwrap(), y.join().unwrap())
    });
    let (head, g) = shared.head();
    assert_eq!(g, 2, "only the domain-0 group publishes");
    assert!(!v["group_published"].as_bool().unwrap());
    let number_3 = head.identify(a, before.number).unwrap();
    assert_eq!(number_3, Some(obj(small(&v["group_number_3"]))));
    assert_eq!(number_3, Some(old));
    assert_eq!(head.slot_for(a, old).unwrap(), Some(before.number));
    assert_eq!(json!(head.cursor(a).unwrap()), v["group_counter"]);
    assert!(head.slot_for(a, fresh_x).unwrap().is_none());
    assert!(head.slot_for(a, fresh_y).unwrap().is_none());
    if check_counters {
        assert_eq!(v["counter_check_refused"], json!([true, true]));
        assert!(is_behind(&x, a, counter, three), "{x:?}");
        assert!(is_behind(&y, a, counter, three), "{y:?}");
    } else {
        // The leader of the failed group reports the occupied number.
        assert!(is_behind(&x, a, counter, three), "{x:?}");
        assert!(matches!(y, Err(Error::Aborted)), "{y:?}");
    }
}

#[test]
fn reopened_counter_behind_bound_number_is_refused() {
    batch_preserves_earlier_ack_on_inconsistent_cursor(true);
}

#[test]
fn group_checks_every_destination_against_the_published_head() {
    batch_preserves_earlier_ack_on_inconsistent_cursor(false);
}

/// A small deterministic generator, so a failing case can be replayed by seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One domain of a random reopened head: its counter and reciprocal bindings.
struct Rows {
    counter: u64,
    bound: BTreeMap<u64, u8>,
}

impl Rows {
    /// The lowest bound number above the counter, if the rows are inconsistent.
    fn behind(&self) -> Option<u64> {
        self.bound.range(self.counter + 1..).next().map(|(n, _)| *n)
    }
}

/// Write `rows` for domains 0..3 over objects 0..48 as one stored snapshot.
fn random_head(cas: Arc<dyn Cas>, rng: &mut Rng) -> (ObjectIndex, Vec<Rows>) {
    let mut index = ObjectIndex::empty(cas.clone()).unwrap();
    for i in 0..48 {
        index = index.put(obj(i), &Value::Null).unwrap();
    }
    let mut domains = Vec::new();
    let mut edits = Vec::new();
    for a in 0..3 {
        let counter = rng.below(6);
        let mut bound = BTreeMap::new();
        let mut used = BTreeSet::new();
        for n in 1..=9 {
            // Mostly dense below the counter, sometimes holes or rows above it.
            let keep = if n <= counter {
                rng.below(8) != 0
            } else {
                rng.below(5) == 0
            };
            let id = rng.below(24) as u8;
            if keep && used.insert(id) {
                bound.insert(n, id);
            }
        }
        let number = |n: u64| crate::encode_number(NonZeroU64::new(n).unwrap());
        // A zero counter has no row.
        if counter > 0 {
            edits.push((crate::key(domain(a), 0, &[]), number(counter)));
        }
        for (&n, &id) in &bound {
            let target = Value::Bytes(Bytes::copy_from_slice(obj(id).0.as_bytes()));
            edits.push((crate::key(domain(a), 1, &n.to_be_bytes()), target));
            edits.push((crate::key(domain(a), 2, obj(id).0.as_bytes()), number(n)));
        }
        domains.push(Rows { counter, bound });
    }
    edits.sort_by(|x, y| x.0.cmp(&y.0));
    let edits = edits
        .into_iter()
        .map(|(k, v)| covalence_cas_prolly::Edit::Insert(k, v));
    let names = index.names.apply(edits).unwrap();
    let stored = ObjectIndex::snapshot(cas.clone(), index.objects.clone(), names, None).unwrap();
    (ObjectIndex::open(cas, stored.root()).unwrap(), domains)
}

/// Random reopened heads, consistent or not, with eight concurrent writers.
///
/// - Never a rebound ACK: every number returned keeps its object in the head
///   recorded for its generation and in the final head, and bindings that
///   existed before keep their numbers.
/// - Dense or a clean error: new numbers in a domain are exactly the next
///   ones after its counter. With the counter check, a domain whose counter is
///   below a bound number numbers nothing and every new object fails with
///   `InconsistentCounter`. Without it, groups stop below the bound number.
fn reopened_heads_never_rebind(check_counters: bool, seed: u64, cases: u64) {
    let mut rng = Rng(seed);
    let mut tally = BTreeMap::<&str, usize>::new();
    for case in 0..cases {
        let cas = MemoryCas::default().into_dyn();
        let (opened, domains) = random_head(cas.clone(), &mut rng);
        let recorded = Arc::new(Mutex::new(BTreeMap::new()));
        let mut shared = SharedHead::new(opened.clone(), 0, {
            let (cas, recorded) = (cas.clone(), recorded.clone());
            move |blocks: &[Bytes], g: u64, root: Cid<Bdasl>| -> Result<(), Error> {
                for block in blocks {
                    cas.put(block.clone())?;
                }
                recorded.lock().unwrap().insert(g, root);
                Ok(())
            }
        });
        shared.check_counters = check_counters;
        let plans: Vec<Vec<(u8, u8)>> = (0..8)
            .map(|_| {
                (0..8)
                    .map(|_| (rng.below(3) as u8, rng.below(32) as u8))
                    .collect()
            })
            .collect();
        let results: Vec<Vec<_>> = thread::scope(|s| {
            let workers: Vec<_> = plans
                .iter()
                .map(|plan| {
                    let shared = &shared;
                    s.spawn(move || {
                        plan.iter()
                            .map(|&(a, i)| (a, i, shared.attach(domain(a), obj(i))))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        let (head, _) = shared.head();
        let recorded = recorded.lock().unwrap();
        let mut numbers = BTreeMap::new();
        for (a, i, result) in results.into_iter().flatten() {
            let rows = &domains[usize::from(a)];
            let before = rows.bound.iter().find(|(_, id)| **id == i).map(|(n, _)| *n);
            let context = format!("seed {seed} case {case} domain {a} object {i}: {result:?}");
            let attached = match result {
                Ok(attached) => attached,
                Err(Error::InconsistentCounter {
                    domain: failed,
                    counter,
                    bound,
                }) => {
                    // Only a new object needs a number. Without the counter
                    // check, the leader of a group that spans domains reports
                    // whichever domain failed.
                    let f = (0..3).find(|&f| domain(f) == failed).expect("known domain");
                    let rows = &domains[usize::from(f)];
                    assert!(before.is_none() && counter >= rows.counter, "{context}");
                    assert!(
                        !check_counters || (f, counter) == (a, rows.counter),
                        "{context}"
                    );
                    assert_eq!(rows.behind(), Some(bound.get()), "{context}");
                    *tally.entry("inconsistent-counter errors").or_default() += 1;
                    continue;
                }
                Err(Error::Aborted) if !check_counters => {
                    *tally.entry("aborted").or_default() += 1;
                    continue;
                }
                Err(other) => panic!("unexpected error, {context}: {other:?}"),
            };
            let n = attached.number.get();
            if let Some(before) = before {
                assert_eq!(n, before, "an existing binding kept its number, {context}");
                let above = rows.counter < n;
                *tally
                    .entry(if above {
                        "acks above counter"
                    } else {
                        "acks of existing"
                    })
                    .or_default() += 1;
            } else {
                *tally.entry("new numbers").or_default() += 1;
                assert!(n > rows.counter, "{context}");
                assert!(rows.behind().is_none_or(|bound| n < bound), "{context}");
            }
            assert_eq!(
                numbers.insert((a, n), i).unwrap_or(i),
                i,
                "one object per number, {context}"
            );
            let at = match recorded.get(&attached.generation) {
                Some(root) => ObjectIndex::open(cas.clone(), *root).unwrap(),
                None => opened.clone(),
            };
            for view in [&at, &head] {
                assert_eq!(
                    view.identify(domain(a), attached.number).unwrap(),
                    Some(obj(i)),
                    "{context}"
                );
                assert_eq!(
                    view.slot_for(domain(a), obj(i)).unwrap(),
                    Some(attached.number),
                    "{context}"
                );
            }
        }
        for (a, rows) in domains.iter().enumerate() {
            let a8 = a as u8;
            // Bindings from before still resolve, whatever happened since.
            for (&n, &id) in &rows.bound {
                let number = NonZeroU64::new(n).unwrap();
                assert_eq!(
                    head.identify(domain(a8), number).unwrap(),
                    Some(obj(id)),
                    "seed {seed} case {case}: number {n} in domain {a} was rebound"
                );
            }
            // New numbers extend the counter without a gap.
            let counter = head.cursor(domain(a8)).unwrap();
            let fresh: Vec<u64> = (rows.counter + 1..=counter).collect();
            let assigned: Vec<u64> = numbers
                .keys()
                .filter(|(b, n)| *b == a8 && !rows.bound.contains_key(n))
                .map(|(_, n)| *n)
                .collect();
            assert_eq!(
                assigned, fresh,
                "seed {seed} case {case}: domain {a} numbering"
            );
            if let Some(bound) = rows.behind() {
                *tally.entry("inconsistent domains").or_default() += 1;
                assert!(counter < bound, "seed {seed} case {case}: domain {a}");
                if check_counters {
                    assert_eq!(
                        counter, rows.counter,
                        "seed {seed} case {case}: domain {a} refused"
                    );
                }
            }
        }
    }
    println!("{cases} reopened heads, check_counters={check_counters}: {tally:?}");
}

#[test]
fn reopened_heads_never_rebind_with_counter_check() {
    reopened_heads_never_rebind(true, 0x9e37_79b9_7f4a_7c15, 48);
}

#[test]
fn reopened_heads_never_rebind_with_group_check_only() {
    reopened_heads_never_rebind(false, 0xd1b5_4a32_d192_ed03, 48);
}
