//! Checking a pinned request and replaying a stored verdict.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use covalence_cas_object_index::{Commit, ObjectId, ObjectIndex};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put};
use covalence_lib_cid::{Bdasl, Cid, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::Error;
use crate::kernel::{Database, Limits, Role};
use crate::records::{
    Checker, Dependencies, Proof, Request, Resolution, Text, Theory, Verdict, get_text, get_value,
    put_value,
};

/// What a check concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The kernel ran on complete, checked inputs; the verdict is stored.
    Decided {
        /// The stored verdict's CID.
        cid: Cid<Bdasl>,
        /// The verdict.
        verdict: Box<Verdict>,
        /// The dependency manifest the verdict links to.
        dependencies: Box<Dependencies>,
    },
    /// Some blocks the check needed were unavailable. The kernel did not
    /// run and nothing was stored.
    Missing {
        /// The unavailable blocks, in the order the check needed them.
        blocks: Vec<Cid<Bdasl>>,
    },
}

/// Reads through a store, recording what was found, absent or corrupt.
struct Recorder {
    inner: Arc<dyn Cas>,
    log: Mutex<Log>,
}

#[derive(Default)]
struct Log {
    read: BTreeSet<Cid<Bdasl>>,
    missing: Vec<Cid<Bdasl>>,
    corrupt: Vec<Cid<Bdasl>>,
}

impl Recorder {
    fn note(&self, key: &Cid, bytes: Option<&Bytes>) {
        let Ok(cid) = Cid::<Bdasl>::try_from(*key) else {
            return;
        };
        let mut log = self.log.lock().expect("recorder lock");
        match bytes {
            None if !log.missing.contains(&cid) => log.missing.push(cid),
            None => {}
            Some(bytes) if Fact::new(cid, bytes.clone()).is_ok() => {
                log.read.insert(cid);
            }
            Some(_) => log.corrupt.push(cid),
        }
    }
}

impl Get for Recorder {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        let bytes = self.inner.get_unchecked(key)?;
        self.note(key, bytes.as_ref());
        Ok(bytes)
    }
}

impl AsyncGet for Recorder {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            let bytes = self.inner.aget_unchecked(key).await?;
            self.note(key, bytes.as_ref());
            Ok(bytes)
        })
    }
}

impl Put for Recorder {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for Recorder {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        self.inner.aput(bytes)
    }
}

impl Cas for Recorder {}

struct Resolved {
    state: Cid<Bdasl>,
    proof: Proof,
    resolutions: Vec<Resolution>,
}

/// Resolve the proof object and the objects it names in the commit's state.
fn resolve(cas: Arc<dyn Cas>, request: &Request) -> Result<Resolved, Error> {
    let commit = Commit::open(&*cas, request.commit)?;
    let index = ObjectIndex::open(cas.clone(), commit.state)?;
    let bind = |id: ObjectId| -> Result<(Cid<Bdasl>, Value), Error> {
        let record = index.content_cid(id)?.ok_or(Error::Mismatch {
            what: "an object the proof needs is not bound at the commit",
        })?;
        let value = get_value(&*cas, record)?.ok_or(Error::Missing {
            blocks: vec![record],
        })?;
        Ok((record, value))
    };
    let (record, value) = bind(request.object)?;
    let proof = Proof::decode(value)?;
    let mut resolutions = vec![Resolution {
        object: request.object,
        record,
        text: proof.text,
    }];
    let (record, value) = bind(proof.syntax)?;
    resolutions.push(Resolution {
        object: proof.syntax,
        record,
        text: Text::decode(value, true)?.text,
    });
    for &id in &proof.imports {
        let (record, value) = bind(id)?;
        resolutions.push(Resolution {
            object: id,
            record,
            text: Text::decode(value, false)?.text,
        });
    }
    Ok(Resolved {
        state: commit.state,
        proof,
        resolutions,
    })
}

/// Decide a stored [`Request`] against the blocks in `cas`.
///
/// The check reads, in this order: the checker manifest, the theory and its
/// axioms, the pinned grammar, library and proof texts, then the commit
/// header, its state descriptor, the object-map nodes and the object records
/// it resolves. Every read is checked against its CID. Then:
///
/// - If any block was unavailable, the result is [`Outcome::Missing`] with
///   every unavailable block found, whether or not the proof is valid.
/// - A block whose bytes do not match its CID fails with [`Error::Corrupt`].
/// - A manifest this crate does not implement fails with
///   [`Error::Unsupported`].
/// - A pin that disagrees with the manifest, the theory or what the commit
///   binds fails with [`Error::Mismatch`].
/// - Otherwise the kernel reads the grammar, the axioms, the libraries and
///   the proof text with the default [`Limits`], which are part of the
///   kernel's identity. The verdict is accepted iff every proof checks and
///   the proof text proves the target. Its statement is the target's
///   [`Frame::statement`](crate::kernel::Frame::statement), so any
///   hypothesis the target keeps is part of what was accepted. The dependency manifest lists every
///   block read, and both records are stored in `cas`.
///
/// The live head is never consulted: the same request on the same blocks
/// yields the same verdict CID.
pub fn check(cas: Arc<dyn Cas>, request: Cid<Bdasl>) -> Result<Outcome, Error> {
    check_on(cas.clone(), &*cas, request)
}

pub(crate) fn check_on(
    inputs: Arc<dyn Cas>,
    records: &dyn Cas,
    request: Cid<Bdasl>,
) -> Result<Outcome, Error> {
    let Some(value) = get_value(records, request)? else {
        return Ok(Outcome::Missing {
            blocks: vec![request],
        });
    };
    let pins = Request::decode(value)?;
    let recorder = Arc::new(Recorder {
        inner: inputs,
        log: Mutex::default(),
    });
    let reader: Arc<dyn Cas> = recorder.clone();
    let checker = get_value(&*reader, pins.checker)?
        .map(Checker::decode)
        .transpose()?;
    let theory = get_value(&*reader, pins.theory)?
        .map(Theory::decode)
        .transpose()?;
    let syntax = get_text(&*reader, pins.syntax)?;
    let axioms = match &theory {
        Some(theory) => get_text(&*reader, theory.axioms)?,
        None => None,
    };
    let imports = pins
        .imports
        .iter()
        .map(|&cid| get_text(&*reader, cid))
        .collect::<Result<Vec<_>, _>>()?;
    let proof = get_text(&*reader, pins.proof)?;
    let resolved = resolve(reader.clone(), &pins);
    let log = std::mem::take(&mut *recorder.log.lock().expect("recorder lock"));
    if let Some(&cid) = log.corrupt.first() {
        return Err(Error::Corrupt { cid });
    }
    if !log.missing.is_empty() {
        return Ok(Outcome::Missing {
            blocks: log.missing,
        });
    }
    let resolved = resolved?;
    let (Some(checker), Some(theory), Some(syntax), Some(axioms), Some(proof)) =
        (checker, theory, syntax, axioms, proof)
    else {
        unreachable!("every read was present");
    };
    let imports: Vec<Bytes> = imports.into_iter().map(|t| t.expect("present")).collect();

    if !checker.runnable() {
        return Err(Error::Unsupported { code: checker.code });
    }
    let mismatch = |what| Err(Error::Mismatch { what });
    if checker.theory != pins.theory {
        return mismatch("the checker manifest names another theory");
    }
    if theory.syntax != pins.syntax {
        return mismatch("the pinned grammar is not the theory's");
    }
    if resolved.proof.text != pins.proof || resolved.proof.target != pins.target {
        return mismatch("the commit binds another proof text or target");
    }
    if resolved.resolutions[1].text != pins.syntax {
        return mismatch("the commit binds another grammar");
    }
    if resolved.resolutions[2..]
        .iter()
        .map(|r| r.text)
        .ne(pins.imports.iter().copied())
    {
        return mismatch("the commit binds other imports");
    }

    let mut texts = vec![(Role::Syntax, syntax), (Role::Theory, axioms)];
    texts.extend(imports.into_iter().map(|t| (Role::Library, t)));
    texts.push((Role::Library, proof));
    let sources: Vec<(Role, &[u8])> = texts.iter().map(|(r, t)| (*r, t.as_ref())).collect();
    let (statement, reason) = match Database::load(&sources, Limits::default()) {
        Ok(db) => match db.assertion(&pins.target) {
            Some(a) if a.proved && a.source == sources.len() - 1 => {
                (Some(a.frame.statement()), None)
            }
            _ => (
                None,
                Some(format!("the proof text does not prove {}", pins.target)),
            ),
        },
        Err(rejection) => (None, Some(rejection.to_string())),
    };
    let mut kernel_inputs = vec![pins.syntax, theory.axioms];
    kernel_inputs.extend(&pins.imports);
    kernel_inputs.push(pins.proof);
    let dependencies = Dependencies {
        commit: pins.commit,
        state: resolved.state,
        resolved: resolved.resolutions,
        sources: kernel_inputs,
        blocks: log.read.into_iter().collect(),
    };
    let verdict = Verdict {
        request,
        checker: pins.checker,
        dependencies: dependencies.store(records)?,
        accepted: statement.is_some(),
        target: pins.target,
        statement,
        reason,
    };
    let cid = put_value(records, &verdict.value())?;
    Ok(Outcome::Decided {
        cid,
        verdict: Box::new(verdict),
        dependencies: Box::new(dependencies),
    })
}

/// The result of re-checking a stored verdict's request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replay {
    /// The verdict replayed.
    pub original: Cid<Bdasl>,
    /// The new check's outcome.
    pub outcome: Outcome,
}

impl Replay {
    /// Whether the replay stored the very same verdict, and so the same dependencies.
    pub fn reproduced(&self) -> bool {
        matches!(&self.outcome, Outcome::Decided { cid, .. } if *cid == self.original)
    }
}

/// Re-run the request of a stored verdict on the blocks in `cas`.
///
/// Fails with [`Error::Missing`] if the verdict record itself is absent. A
/// missing input yields a [`Replay`] whose outcome is [`Outcome::Missing`].
pub fn replay(cas: Arc<dyn Cas>, verdict: Cid<Bdasl>) -> Result<Replay, Error> {
    replay_on(cas.clone(), &*cas, verdict)
}

pub(crate) fn replay_on(
    inputs: Arc<dyn Cas>,
    records: &dyn Cas,
    verdict: Cid<Bdasl>,
) -> Result<Replay, Error> {
    let old = Verdict::load(records, verdict)?;
    Ok(Replay {
        original: verdict,
        outcome: check_on(inputs, records, old.request)?,
    })
}

/// A request pinning what the commit currently binds for `object`.
///
/// A client uses this to pin the texts of a version it has inspected. It
/// reads the commit through `cas` and does not check any proof.
pub fn pin(
    cas: Arc<dyn Cas>,
    commit: Cid<Bdasl>,
    object: ObjectId,
    checker: Cid<Bdasl>,
) -> Result<Request, Error> {
    let manifest = Checker::load(&*cas, checker)?;
    let probe = Request {
        commit,
        object,
        target: String::new(),
        proof: manifest.theory,
        syntax: manifest.theory,
        imports: Vec::new(),
        theory: manifest.theory,
        checker,
    };
    let resolved = resolve(cas, &probe)?;
    Ok(Request {
        target: resolved.proof.target,
        proof: resolved.resolutions[0].text,
        syntax: resolved.resolutions[1].text,
        imports: resolved.resolutions[2..].iter().map(|r| r.text).collect(),
        ..probe
    })
}
