//! The DRISL records a check reads and writes, and the dataset objects it resolves.

use std::collections::BTreeMap;

use covalence_cas_object_index::ObjectId;
use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::Error;

/// The kernel implementation this crate runs, as a checker manifest names it.
pub const KERNEL: &str = "covalence-app-prover/metamath-subset/1";
/// The request format this crate's checker accepts.
pub const ABI: &str = "vc.cov.prover.request.v1";
/// The proof language the kernel implements.
pub const SEMANTICS: &str = "metamath-subset/1";
/// The verdict format this crate's checker writes.
pub const SCHEMA: &str = "vc.cov.prover.verdict.v1";

const THEORY: &str = "vc.cov.prover.theory.v1";
const CHECKER: &str = "vc.cov.prover.checker.v1";
const DEPENDENCIES: &str = "vc.cov.prover.dependencies.v1";
const UPGRADE: &str = "vc.cov.prover.upgrade.v1";
const CERTIFICATE: &str = "vc.cov.prover.certificate.v1";

/// Store a DASL value as a DRISL/BLAKE3 block.
pub(crate) fn put_value(cas: &dyn Cas, value: &Value) -> Result<Cid<Bdasl>, Error> {
    let bytes = value.encode()?;
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    if !cas.put(bytes.into())?.same_multihash(&cid.into()) {
        return Err(Error::Invalid {
            reason: "the store keyed a block under another hash",
        });
    }
    Ok(cid)
}

/// Store Metamath source text, or any other bytes, as a raw BLAKE3 block.
pub fn put_text(cas: &dyn Cas, text: &[u8]) -> Result<Cid<Bdasl>, Error> {
    let cid = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, text);
    if !cas
        .put(Bytes::copy_from_slice(text))?
        .same_multihash(&cid.into())
    {
        return Err(Error::Invalid {
            reason: "the store keyed a block under another hash",
        });
    }
    Ok(cid)
}

/// The checked value of a DRISL block, or `None` if the store lacks it.
pub(crate) fn get_value(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Option<Value>, Error> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(Error::Invalid {
            reason: "expected a DRISL/BLAKE3 link",
        });
    }
    let Some(fact) = cas.get_fact(&cid.into()).map_err(|e| corrupt(e, cid))? else {
        return Ok(None);
    };
    Ok(Some(Value::from_fact(&fact)?))
}

/// The checked bytes of a raw block, or `None` if the store lacks it.
pub(crate) fn get_text(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Option<Bytes>, Error> {
    if cid.format() != Format::BLAKE3 {
        return Err(Error::Invalid {
            reason: "expected a raw BLAKE3 link",
        });
    }
    Ok(cas
        .get_fact(&cid.into())
        .map_err(|e| corrupt(e, cid))?
        .map(|fact| fact.bytes().clone()))
}

fn corrupt(error: covalence_cas_trait::Error, cid: Cid<Bdasl>) -> Error {
    match error {
        covalence_cas_trait::Error::Mismatch | covalence_cas_trait::Error::Check { .. } => {
            Error::Corrupt { cid }
        }
        source => Error::Store { source },
    }
}

/// A strict reader of one record's fields.
pub(crate) struct Fields(pub(crate) BTreeMap<String, Value>);

impl Fields {
    /// Check the `$type` and that the record has exactly `names` besides it.
    pub(crate) fn open(value: Value, profile: &str, names: &[&str]) -> Result<Self, Error> {
        let invalid = Error::Invalid {
            reason: "record does not match its profile",
        };
        let Value::Map(mut map) = value else {
            return Err(invalid);
        };
        if map.remove("$type") != Some(Value::String(profile.into()))
            || map.len() != names.len()
            || names.iter().any(|n| !map.contains_key(*n))
        {
            return Err(invalid);
        }
        Ok(Self(map))
    }

    /// Check that a nested map, which has no `$type`, has exactly `names`.
    pub(crate) fn nested(value: Value, names: &[&str]) -> Result<Self, Error> {
        match value {
            Value::Map(map)
                if map.len() == names.len() && names.iter().all(|n| map.contains_key(*n)) =>
            {
                Ok(Self(map))
            }
            _ => Err(Error::Invalid {
                reason: "record does not match its profile",
            }),
        }
    }

    fn take(&mut self, name: &str) -> Value {
        self.0.remove(name).expect("checked when opened")
    }

    pub(crate) fn link(&mut self, name: &str, format: Format) -> Result<Cid<Bdasl>, Error> {
        link(self.take(name), format)
    }

    pub(crate) fn links(&mut self, name: &str, format: Format) -> Result<Vec<Cid<Bdasl>>, Error> {
        list(self.take(name))?
            .into_iter()
            .map(|v| link(v, format))
            .collect()
    }

    pub(crate) fn string(&mut self, name: &str) -> Result<String, Error> {
        match self.take(name) {
            Value::String(s) => Ok(s),
            _ => Err(Error::Invalid {
                reason: "expected a string field",
            }),
        }
    }

    pub(crate) fn value(&mut self, name: &str) -> Value {
        self.take(name)
    }
}

fn list(value: Value) -> Result<Vec<Value>, Error> {
    match value {
        Value::List(items) => Ok(items),
        _ => Err(Error::Invalid {
            reason: "expected a list field",
        }),
    }
}

pub(crate) fn link(value: Value, format: Format) -> Result<Cid<Bdasl>, Error> {
    match value {
        Value::Link(cid) if cid.format() == format => Ok(cid),
        _ => Err(Error::Invalid {
            reason: "expected a link of another format",
        }),
    }
}

pub(crate) fn object_id(value: &Value) -> Result<ObjectId, Error> {
    match value {
        Value::Bytes(bytes) => Ok(ObjectId(O256::from_array(
            bytes.as_ref().try_into().map_err(|_| Error::Invalid {
                reason: "an object ID has 32 bytes",
            })?,
        ))),
        _ => Err(Error::Invalid {
            reason: "expected an object ID",
        }),
    }
}

pub(crate) fn id_value(id: ObjectId) -> Value {
    Value::Bytes(Bytes::copy_from_slice(id.0.as_bytes()))
}

fn record<const N: usize>(profile: &str, fields: [(&str, Value); N]) -> Value {
    let mut map: BTreeMap<String, Value> =
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    map.insert("$type".into(), Value::String(profile.into()));
    Value::Map(map)
}

fn links(cids: &[Cid<Bdasl>]) -> Value {
    Value::List(cids.iter().copied().map(Value::Link).collect())
}

/// A logic: its grammar and its axioms, both raw Metamath text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theory {
    /// A name for readers; it does not affect checking.
    pub name: String,
    /// Grammar text, read with [`Role::Syntax`](crate::kernel::Role::Syntax).
    pub syntax: Cid<Bdasl>,
    /// Axiom text, read with [`Role::Theory`](crate::kernel::Role::Theory).
    pub axioms: Cid<Bdasl>,
}

impl Theory {
    /// Store the theory record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        put_value(
            cas,
            &record(
                THEORY,
                [
                    ("name", Value::String(self.name.clone())),
                    ("syntax", Value::Link(self.syntax)),
                    ("axioms", Value::Link(self.axioms)),
                ],
            ),
        )
    }

    pub(crate) fn decode(value: Value) -> Result<Self, Error> {
        let mut f = Fields::open(value, THEORY, &["name", "syntax", "axioms"])?;
        Ok(Self {
            name: f.string("name")?,
            syntax: f.link("syntax", Format::BLAKE3)?,
            axioms: f.link("axioms", Format::BLAKE3)?,
        })
    }

    /// Read a stored theory record.
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        Self::decode(get_value(cas, cid)?.ok_or(Error::Missing { blocks: vec![cid] })?)
    }
}

/// A checker manifest: the identities of one implementation epoch.
///
/// The fields follow the self-edit contract's `Manifest`: implementation
/// code, request format, theory, execution semantics, verdict schema and an
/// optional state snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checker {
    /// The kernel implementation, such as [`KERNEL`].
    pub code: String,
    /// The request format, such as [`ABI`].
    pub abi: String,
    /// The [`Theory`] record.
    pub theory: Cid<Bdasl>,
    /// The proof language, such as [`SEMANTICS`].
    pub semantics: String,
    /// The verdict format, such as [`SCHEMA`].
    pub schema: String,
    /// An optional state snapshot carried with the epoch.
    pub state: Option<Cid<Bdasl>>,
}

impl Checker {
    /// The manifest this crate can run for `theory`.
    pub fn current(theory: Cid<Bdasl>) -> Self {
        Self {
            code: KERNEL.into(),
            abi: ABI.into(),
            theory,
            semantics: SEMANTICS.into(),
            schema: SCHEMA.into(),
            state: None,
        }
    }

    /// Store the manifest record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        put_value(
            cas,
            &record(
                CHECKER,
                [
                    ("code", Value::String(self.code.clone())),
                    ("abi", Value::String(self.abi.clone())),
                    ("theory", Value::Link(self.theory)),
                    ("semantics", Value::String(self.semantics.clone())),
                    ("schema", Value::String(self.schema.clone())),
                    ("state", self.state.map_or(Value::Null, Value::Link)),
                ],
            ),
        )
    }

    pub(crate) fn decode(value: Value) -> Result<Self, Error> {
        let mut f = Fields::open(
            value,
            CHECKER,
            &["code", "abi", "theory", "semantics", "schema", "state"],
        )?;
        Ok(Self {
            code: f.string("code")?,
            abi: f.string("abi")?,
            theory: f.link("theory", Format::DRISL_BLAKE3)?,
            semantics: f.string("semantics")?,
            schema: f.string("schema")?,
            state: match f.value("state") {
                Value::Null => None,
                other => Some(link(other, Format::DRISL_BLAKE3)?),
            },
        })
    }

    /// Read a stored manifest.
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        Self::decode(get_value(cas, cid)?.ok_or(Error::Missing { blocks: vec![cid] })?)
    }

    /// Whether this crate implements the manifest's code, format, semantics and schema.
    pub fn runnable(&self) -> bool {
        self.code == KERNEL
            && self.abi == ABI
            && self.semantics == SEMANTICS
            && self.schema == SCHEMA
    }
}

/// What a client asks the checker to decide.
///
/// The request pins one commit and the exact text CIDs the client expects
/// the commit to bind, plus the theory and checker manifest to use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The generalized commit whose state is read.
    pub commit: Cid<Bdasl>,
    /// The proof object resolved in that state.
    pub object: ObjectId,
    /// The label of the theorem the proof text must prove.
    pub target: String,
    /// The proof text.
    pub proof: Cid<Bdasl>,
    /// The grammar text; it must be the theory's.
    pub syntax: Cid<Bdasl>,
    /// The imported library texts, in the proof object's order.
    pub imports: Vec<Cid<Bdasl>>,
    /// The [`Theory`] record.
    pub theory: Cid<Bdasl>,
    /// The [`Checker`] manifest.
    pub checker: Cid<Bdasl>,
}

impl Request {
    /// Store the request record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        put_value(
            cas,
            &record(
                ABI,
                [
                    ("commit", Value::Link(self.commit)),
                    ("object", id_value(self.object)),
                    ("target", Value::String(self.target.clone())),
                    ("proof", Value::Link(self.proof)),
                    ("syntax", Value::Link(self.syntax)),
                    ("imports", links(&self.imports)),
                    ("theory", Value::Link(self.theory)),
                    ("checker", Value::Link(self.checker)),
                ],
            ),
        )
    }

    pub(crate) fn decode(value: Value) -> Result<Self, Error> {
        let mut f = Fields::open(
            value,
            ABI,
            &[
                "commit", "object", "target", "proof", "syntax", "imports", "theory", "checker",
            ],
        )?;
        Ok(Self {
            commit: f.link("commit", Format::DRISL_BLAKE3)?,
            object: object_id(&f.value("object"))?,
            target: f.string("target")?,
            proof: f.link("proof", Format::BLAKE3)?,
            syntax: f.link("syntax", Format::BLAKE3)?,
            imports: f.links("imports", Format::BLAKE3)?,
            theory: f.link("theory", Format::DRISL_BLAKE3)?,
            checker: f.link("checker", Format::DRISL_BLAKE3)?,
        })
    }

    /// Read a stored request.
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        Self::decode(get_value(cas, cid)?.ok_or(Error::Missing { blocks: vec![cid] })?)
    }
}

/// A dataset object holding Metamath text: `{kind, text}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    /// `true` for grammar (`kind: "mm-syntax"`), `false` for a library (`"mm-library"`).
    pub syntax: bool,
    /// The raw text block.
    pub text: Cid<Bdasl>,
}

impl Text {
    /// The object's value.
    pub fn value(&self) -> Value {
        let kind = if self.syntax {
            "mm-syntax"
        } else {
            "mm-library"
        };
        let mut map = BTreeMap::new();
        map.insert("kind".to_owned(), Value::String(kind.into()));
        map.insert("text".to_owned(), Value::Link(self.text));
        Value::Map(map)
    }

    pub(crate) fn decode(value: Value, syntax: bool) -> Result<Self, Error> {
        let kind = if syntax { "mm-syntax" } else { "mm-library" };
        let invalid = Error::Invalid {
            reason: "not a text object of the expected kind",
        };
        let Value::Map(mut map) = value else {
            return Err(invalid);
        };
        if map.len() != 2 || map.remove("kind") != Some(Value::String(kind.into())) {
            return Err(invalid);
        }
        Ok(Self {
            syntax,
            text: link(map.remove("text").ok_or(invalid)?, Format::BLAKE3)?,
        })
    }
}

/// A dataset proof object: `{kind: "mm-proof", text, target, syntax, imports}`.
///
/// `syntax` and `imports` are object IDs: mutable links that a check
/// resolves in the state of its pinned commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof {
    /// The raw proof text.
    pub text: Cid<Bdasl>,
    /// The label of the theorem the text proves.
    pub target: String,
    /// The grammar object.
    pub syntax: ObjectId,
    /// The library objects, in database order.
    pub imports: Vec<ObjectId>,
}

impl Proof {
    /// The object's value.
    pub fn value(&self) -> Value {
        let mut map = BTreeMap::new();
        map.insert("kind".to_owned(), Value::String("mm-proof".into()));
        map.insert("text".to_owned(), Value::Link(self.text));
        map.insert("target".to_owned(), Value::String(self.target.clone()));
        map.insert("syntax".to_owned(), id_value(self.syntax));
        map.insert(
            "imports".to_owned(),
            Value::List(self.imports.iter().copied().map(id_value).collect()),
        );
        Value::Map(map)
    }

    pub(crate) fn decode(value: Value) -> Result<Self, Error> {
        let invalid = Error::Invalid {
            reason: "not a proof object",
        };
        let Value::Map(mut map) = value else {
            return Err(invalid);
        };
        if map.len() != 5 || map.remove("kind") != Some(Value::String("mm-proof".into())) {
            return Err(invalid);
        }
        let mut f = Fields(map);
        if ["text", "target", "syntax", "imports"]
            .iter()
            .any(|n| !f.0.contains_key(*n))
        {
            return Err(invalid);
        }
        Ok(Self {
            text: f.link("text", Format::BLAKE3)?,
            target: f.string("target")?,
            syntax: object_id(&f.value("syntax"))?,
            imports: list(f.value("imports"))?
                .iter()
                .map(object_id)
                .collect::<Result<_, _>>()?,
        })
    }
}

/// One mutable link resolved in the pinned state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolution {
    /// The object ID.
    pub object: ObjectId,
    /// The content record the state binds to it.
    pub record: Cid<Bdasl>,
    /// The text block that record names.
    pub text: Cid<Bdasl>,
}

/// The exact dependencies a check used, saved beside its verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependencies {
    /// The pinned commit.
    pub commit: Cid<Bdasl>,
    /// Its state descriptor.
    pub state: Cid<Bdasl>,
    /// The proof, grammar and library objects, in that order, as resolved.
    pub resolved: Vec<Resolution>,
    /// The texts the kernel read, in database order: grammar, axioms,
    /// libraries, proof.
    pub sources: Vec<Cid<Bdasl>>,
    /// Every block the check read, sorted: headers, map nodes, records and texts.
    pub blocks: Vec<Cid<Bdasl>>,
}

impl Dependencies {
    /// Store the manifest.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        let resolved = self
            .resolved
            .iter()
            .map(|r| {
                Value::Map(BTreeMap::from([
                    ("object".to_owned(), id_value(r.object)),
                    ("record".to_owned(), Value::Link(r.record)),
                    ("text".to_owned(), Value::Link(r.text)),
                ]))
            })
            .collect();
        put_value(
            cas,
            &record(
                DEPENDENCIES,
                [
                    ("commit", Value::Link(self.commit)),
                    ("state", Value::Link(self.state)),
                    ("resolved", Value::List(resolved)),
                    ("sources", links(&self.sources)),
                    ("blocks", links(&self.blocks)),
                ],
            ),
        )
    }

    /// Read a stored manifest.
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        let value = get_value(cas, cid)?.ok_or(Error::Missing { blocks: vec![cid] })?;
        let mut f = Fields::open(
            value,
            DEPENDENCIES,
            &["commit", "state", "resolved", "sources", "blocks"],
        )?;
        let blocks = list(f.value("blocks"))?
            .into_iter()
            .map(|v| match v {
                Value::Link(cid) => Ok(cid),
                _ => Err(Error::Invalid {
                    reason: "expected a block link",
                }),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            commit: f.link("commit", Format::DRISL_BLAKE3)?,
            state: f.link("state", Format::DRISL_BLAKE3)?,
            resolved: list(f.value("resolved"))?
                .into_iter()
                .map(|v| {
                    let Value::Map(map) = v else {
                        return Err(Error::Invalid {
                            reason: "expected a resolution",
                        });
                    };
                    let mut r = Fields(map);
                    if r.0.len() != 3 {
                        return Err(Error::Invalid {
                            reason: "expected a resolution",
                        });
                    }
                    Ok(Resolution {
                        object: object_id(&r.0.remove("object").unwrap_or(Value::Null))?,
                        record: link(
                            r.0.remove("record").unwrap_or(Value::Null),
                            Format::DRISL_BLAKE3,
                        )?,
                        text: link(r.0.remove("text").unwrap_or(Value::Null), Format::BLAKE3)?,
                    })
                })
                .collect::<Result<_, _>>()?,
            sources: f.links("sources", Format::BLAKE3)?,
            blocks,
        })
    }
}

/// A kernel decision on complete, checked inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// The request decided.
    pub request: Cid<Bdasl>,
    /// The checker manifest used.
    pub checker: Cid<Bdasl>,
    /// The saved [`Dependencies`].
    pub dependencies: Cid<Bdasl>,
    /// `true` if the kernel accepted the proof of the target.
    pub accepted: bool,
    /// The target label.
    pub target: String,
    /// The target's statement when accepted, such as `|- ( ph -> ph )`, with
    /// any hypotheses it keeps (see [`Frame::statement`](crate::kernel::Frame::statement)).
    pub statement: Option<String>,
    /// The kernel's reason when rejected.
    pub reason: Option<String>,
}

impl Verdict {
    pub(crate) fn value(&self) -> Value {
        let text = |s: &Option<String>| s.clone().map_or(Value::Null, Value::String);
        record(
            SCHEMA,
            [
                ("request", Value::Link(self.request)),
                ("checker", Value::Link(self.checker)),
                ("dependencies", Value::Link(self.dependencies)),
                (
                    "result",
                    Value::String(
                        if self.accepted {
                            "accepted"
                        } else {
                            "rejected"
                        }
                        .into(),
                    ),
                ),
                ("target", Value::String(self.target.clone())),
                ("statement", text(&self.statement)),
                ("reason", text(&self.reason)),
            ],
        )
    }

    /// Read a stored verdict.
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        let value = get_value(cas, cid)?.ok_or(Error::Missing { blocks: vec![cid] })?;
        let mut f = Fields::open(
            value,
            SCHEMA,
            &[
                "request",
                "checker",
                "dependencies",
                "result",
                "target",
                "statement",
                "reason",
            ],
        )?;
        let text = |v: Value| match v {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s)),
            _ => Err(Error::Invalid {
                reason: "expected a string or null",
            }),
        };
        let verdict = Self {
            request: f.link("request", Format::DRISL_BLAKE3)?,
            checker: f.link("checker", Format::DRISL_BLAKE3)?,
            dependencies: f.link("dependencies", Format::DRISL_BLAKE3)?,
            accepted: match f.string("result")?.as_str() {
                "accepted" => true,
                "rejected" => false,
                _ => {
                    return Err(Error::Invalid {
                        reason: "unknown verdict result",
                    });
                }
            },
            target: f.string("target")?,
            statement: text(f.value("statement"))?,
            reason: text(f.value("reason"))?,
        };
        if verdict.accepted != verdict.statement.is_some()
            || verdict.accepted == verdict.reason.is_some()
        {
            return Err(Error::Invalid {
                reason: "a verdict has a statement iff accepted and a reason iff rejected",
            });
        }
        Ok(verdict)
    }
}

/// The claim that one checker epoch may replace another: `{before, after}`.
///
/// Its CID binds both complete manifests, so a certificate for one upgrade
/// cannot stand for another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Upgrade {
    /// The current manifest.
    pub before: Cid<Bdasl>,
    /// The candidate manifest.
    pub after: Cid<Bdasl>,
}

impl Upgrade {
    pub(crate) fn value(&self) -> Value {
        record(
            UPGRADE,
            [
                ("before", Value::Link(self.before)),
                ("after", Value::Link(self.after)),
            ],
        )
    }

    /// The CID of the claim, computed without storing it.
    pub fn cid(&self) -> Result<Cid<Bdasl>, Error> {
        Ok(self.value().cid()?)
    }

    /// Store the claim.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        put_value(cas, &self.value())
    }
}

/// Evidence for an [`Upgrade`]: proofs, checked by the current kernel, of
/// every axiom the candidate theory adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Certificate {
    /// The [`Upgrade`] claim the certificate is for.
    pub upgrade: Cid<Bdasl>,
    /// Library text proving each added axiom under its own label.
    pub proofs: Cid<Bdasl>,
}

impl Certificate {
    /// Store the certificate record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        put_value(
            cas,
            &record(
                CERTIFICATE,
                [
                    ("upgrade", Value::Link(self.upgrade)),
                    ("proofs", Value::Link(self.proofs)),
                ],
            ),
        )
    }

    pub(crate) fn decode(value: Value) -> Result<Self, Error> {
        let mut f = Fields::open(value, CERTIFICATE, &["upgrade", "proofs"])?;
        Ok(Self {
            upgrade: f.link("upgrade", Format::DRISL_BLAKE3)?,
            proofs: f.link("proofs", Format::BLAKE3)?,
        })
    }
}
