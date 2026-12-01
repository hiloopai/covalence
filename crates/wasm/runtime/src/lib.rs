//! Component host for Covalence's checked kernel operations.

#![deny(missing_docs)]

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs, io,
    path::Path,
    process::{Command, ExitStatus},
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;

use covalence_kernel::{KernelSession, Receipt};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_error::snafu::{self, ResultExt};
use wasmtime::{
    Config, Engine, Store, StoreContextMut, StoreLimits, StoreLimitsBuilder,
    component::{Component, ComponentType, Lift, Linker, Lower},
};

/// Proof component execution, replay, and export errors.
#[derive(Debug, snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// A component could not compile, link, or execute.
    #[snafu(display("component operation failed: {source}"))]
    Runtime {
        /// The Wasmtime error.
        source: wasmtime::Error,
    },
    /// A certificate or dependency failed kernel validation.
    #[snafu(display("kernel rejected the component proof: {source}"))]
    Kernel {
        /// The kernel error.
        source: covalence_kernel::Error,
    },
    /// A result did not identify a valid content address.
    #[snafu(display("invalid component result CID: {source}"))]
    Cid {
        /// The CID error.
        source: covalence_lib_cid::Error,
    },
    /// Export or index data could not be encoded or decoded.
    #[snafu(display("invalid proof export data: {source}"))]
    Data {
        /// The data encoding error.
        source: covalence_lib_dasl::Error,
    },
    /// A proof component artifact could not be read or written.
    #[snafu(display("could not prepare the proof component: {source}"))]
    Io {
        /// The I/O error.
        source: io::Error,
    },
    /// The guest rejected execution or returned an invalid result.
    #[snafu(display("guest rejected the proof: {message}"))]
    Guest {
        /// The failure message.
        message: String,
    },
    /// Replayed evidence differs from the expected evidence.
    #[snafu(display("component proved a different judgment than expected"))]
    JudgmentMismatch,
    /// Export found a cycle in the certificate dependencies.
    #[snafu(display("proof export contains a cyclic dependency at {cid}"))]
    DependencyCycle {
        /// The repeated dependency.
        cid: Cid,
    },
    /// The proof component build exited unsuccessfully.
    #[snafu(display("proof component build failed ({status}): {message}"))]
    Build {
        /// The build process exit status.
        status: ExitStatus,
        /// The build process standard error.
        message: String,
    },
}

/// The exact executable component bytes, independent of its proof certificate.
pub fn component_cid(bytes: &[u8]) -> Cid {
    Blake3::of(bytes).into()
}

struct Host {
    session: KernelSession,
    limits: StoreLimits,
}

/// Execute a guest against this session, then check its returned certificate.
///
/// Strings are an intentionally temporary JSON/CID ABI. Unknown imports trap:
/// this host grants the checked kernel operations needed by proof components.
pub fn run_component(
    session: &mut KernelSession,
    bytes: &[u8],
    args: &str,
    expected: Option<&Value>,
) -> Result<Receipt, Error> {
    run_component_with_limits(session, bytes, args, expected, ComponentLimits::default())
}

/// Explicit fuel/memory profile for untrusted components.
#[derive(Clone, Copy, Debug)]
pub struct ComponentLimits {
    /// Maximum guest instruction fuel.
    pub fuel: u64,
    /// Maximum size of each guest linear memory; at most four are permitted.
    pub max_memory_bytes: usize,
    /// Maximum number of returned proof CIDs.
    pub max_results: usize,
    /// Per canonical ABI transfer budget, including repeated string slices.
    pub max_transfer_bytes: usize,
}
impl Default for ComponentLimits {
    fn default() -> Self {
        Self {
            fuel: 10_000_000,
            max_memory_bytes: 64 * 1024 * 1024,
            max_results: 256,
            max_transfer_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Execute the compatible single-proof export with explicit budgets.
pub fn run_component_with_limits(
    session: &mut KernelSession,
    bytes: &[u8],
    args: &str,
    expected: Option<&Value>,
    limits: ComponentLimits,
) -> Result<Receipt, Error> {
    if limits.max_results == 0 {
        return Err(Error::Guest {
            message: "single proof exceeds the result count limit".into(),
        });
    }
    let results = execute(session, bytes, args, false, limits)?;
    let proof = parse_proof_cid(&results[0].proof)?;
    let receipt = session.replay(&proof).context(KernelSnafu)?;
    snafu::ensure!(
        expected.is_none_or(|value| value == &receipt.judgment),
        JudgmentMismatchSnafu
    );
    Ok(receipt)
}

/// Temporary component wire record. Names and CID strings have no authority.
#[derive(Clone, Debug, ComponentType, Lift, Lower)]
#[component(record)]
pub struct NamedProof {
    /// Label supplied by the component.
    pub name: String,
    /// Text address of the certificate to replay.
    pub proof: String,
}

/// All returned certificates have been replayed. The index addresses ordinary
/// data and explicitly distinguishes proof addresses from judgment addresses.
#[derive(Clone, Debug)]
pub struct CheckedProofs {
    /// Checked receipts keyed by the component labels.
    pub entries: BTreeMap<String, Receipt>,
    /// Address of the index that associates labels with proof and judgment CIDs.
    pub index: Cid,
}

fn parse_proof_cid(proof: &str) -> Result<Cid, Error> {
    snafu::ensure!(
        proof.len() <= 256,
        GuestSnafu {
            message: "proof CID exceeds its text limit",
        }
    );
    proof.parse().context(CidSnafu)
}

/// Authenticate an entire named result set before exposing any results/index.
pub fn check_named_proofs(
    session: &mut KernelSession,
    results: Vec<NamedProof>,
    max_results: usize,
) -> Result<CheckedProofs, Error> {
    if results.is_empty() || results.len() > max_results {
        return Err(Error::Guest {
            message: "named proof result count exceeds its profile or is empty".into(),
        });
    }
    let mut names = BTreeSet::new();
    for entry in &results {
        if entry.name.is_empty()
            || entry.name.len() > 128
            || !entry
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            || !names.insert(entry.name.clone())
        {
            return Err(Error::Guest {
                message: "invalid or duplicate theorem name".into(),
            });
        }
    }
    let mut entries = BTreeMap::new();
    let mut addresses = BTreeMap::new();
    for entry in results {
        let proof = parse_proof_cid(&entry.proof)?;
        let receipt = session.replay(&proof).context(KernelSnafu)?;
        let judgment = session
            .intern(receipt.judgment.clone())
            .context(KernelSnafu)?;
        addresses.insert(
            entry.name.clone(),
            Value::Map(BTreeMap::from([
                (
                    "proof".into(),
                    Value::Link(proof.try_into().context(CidSnafu)?),
                ),
                (
                    "judgment".into(),
                    Value::Link(judgment.try_into().context(CidSnafu)?),
                ),
            ])),
        );
        entries.insert(entry.name, receipt);
    }
    let index = session
        .intern(Value::Map(BTreeMap::from([
            ("$type".into(), Value::String("vc.cov.proofs#index".into())),
            ("entries".into(), Value::Map(addresses)),
        ])))
        .context(KernelSnafu)?;
    Ok(CheckedProofs { entries, index })
}

/// Execute the standard multi-theorem entrypoint and replay every result.
/// Uses 100 million fuel for HOL examples and one billion for the `lists`
/// induction and `totalized` proof libraries. The compatible single-proof
/// default is ten million. These execution budgets establish no logical premise.
pub fn run_component_many(
    session: &mut KernelSession,
    bytes: &[u8],
    args: &str,
) -> Result<CheckedProofs, Error> {
    run_component_many_with_limits(
        session,
        bytes,
        args,
        ComponentLimits {
            fuel: if matches!(args, "lists" | "totalized") {
                1_000_000_000
            } else {
                100_000_000
            },
            ..ComponentLimits::default()
        },
    )
}
/// Execute a multi-proof export with explicit guest limits.
pub fn run_component_many_with_limits(
    session: &mut KernelSession,
    bytes: &[u8],
    args: &str,
    limits: ComponentLimits,
) -> Result<CheckedProofs, Error> {
    let results = execute(session, bytes, args, true, limits)?;
    check_named_proofs(session, results, limits.max_results)
}

/// Read an untrusted index, replay each proof and check its claimed judgment
/// address. Neither a stored index nor its labels can populate the theorem cache.
pub fn replay_named_index(
    session: &mut KernelSession,
    index: &Cid,
) -> Result<CheckedProofs, Error> {
    let bytes = session.block(index).context(KernelSnafu)?;
    let value = Value::decode(&bytes).context(DataSnafu)?;
    let malformed = || Error::Guest {
        message: "malformed named proof index".into(),
    };
    let Value::Map(map) = value else {
        return Err(malformed());
    };
    if map.len() != 2 || map.get("$type") != Some(&Value::String("vc.cov.proofs#index".into())) {
        return Err(malformed());
    }
    let Some(Value::Map(entries)) = map.get("entries") else {
        return Err(malformed());
    };
    let mut results = Vec::new();
    let mut judgments = BTreeMap::new();
    for (name, value) in entries {
        let Value::Map(entry) = value else {
            return Err(malformed());
        };
        let (Some(Value::Link(proof)), Some(Value::Link(judgment))) =
            (entry.get("proof"), entry.get("judgment"))
        else {
            return Err(malformed());
        };
        if entry.len() != 2 {
            return Err(malformed());
        }
        results.push(NamedProof {
            name: name.clone(),
            proof: proof.to_string(),
        });
        judgments.insert(name.clone(), Cid::from(*judgment));
    }
    let checked = check_named_proofs(session, results, ComponentLimits::default().max_results)?;
    for (name, receipt) in &checked.entries {
        let actual: Cid = receipt.judgment.cid().context(DataSnafu)?.into();
        snafu::ensure!(judgments.get(name) == Some(&actual), JudgmentMismatchSnafu);
    }
    snafu::ensure!(checked.index == *index, JudgmentMismatchSnafu);
    Ok(checked)
}

/// Export all checked entries and their dependencies in stable name order.
pub fn named_certificate_bundle(
    session: &mut KernelSession,
    index: &Cid,
) -> Result<serde_json::Value, Error> {
    let checked = replay_named_index(session, index)?;
    let mut collector = BundleCollector::new(session);
    for receipt in checked.entries.values() {
        // Conservative rules may construct declarations while replaying their
        // premise. Include the complete law's usable syntax dependencies too.
        collector.collect_links(&receipt.judgment, 0, 0)?;
        collector.collect(receipt.proof, 0)?;
    }
    collector.collect(*index, 0)?;
    Ok(serde_json::json!({"index":index.to_string(), "blocks":collector.blocks}))
}

fn execute(
    session: &mut KernelSession,
    bytes: &[u8],
    args: &str,
    many: bool,
    limits: ComponentLimits,
) -> Result<Vec<NamedProof>, Error> {
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).context(RuntimeSnafu)?;
    let component = Component::new(&engine, bytes).context(RuntimeSnafu)?;
    let mut linker = Linker::<Host>::new(&engine);
    let mut kernel = linker
        .instance("covalence:kernel/host@0.1.0")
        .context(RuntimeSnafu)?;
    kernel
        .func_wrap(
            "intern",
            |mut ctx: StoreContextMut<'_, Host>, (json,): (String,)| {
                Ok((ctx
                    .data_mut()
                    .session
                    .intern_json(&json)
                    .map(|cid| cid.to_string())
                    .map_err(|e| e.to_string()),))
            },
        )
        .context(RuntimeSnafu)?;
    kernel
        .func_wrap(
            "infer",
            |mut ctx: StoreContextMut<'_, Host>, (json,): (String,)| {
                Ok((ctx
                    .data_mut()
                    .session
                    .submit_json(&json)
                    .map(|receipt| receipt.proof.to_string())
                    .map_err(|e| e.to_string()),))
            },
        )
        .context(RuntimeSnafu)?;
    kernel
        .func_wrap(
            "define",
            |mut ctx: StoreContextMut<'_, Host>, (json,): (String,)| {
                Ok((ctx
                    .data_mut()
                    .session
                    .define_json(&json)
                    .map(|cid| cid.to_string())
                    .map_err(|e| e.to_string()),))
            },
        )
        .context(RuntimeSnafu)?;
    linker
        .define_unknown_imports_as_traps(&component)
        .context(RuntimeSnafu)?;

    // Linker data is owned and 'static. Return the same session even on a trap.
    let placeholder = KernelSession::with_limits(Arc::clone(session.cas()), session.limits());
    let mut store = Store::new(
        &engine,
        Host {
            session: std::mem::replace(session, placeholder),
            // Uploads need host-enforced bounds, independent of guest declarations.
            limits: StoreLimitsBuilder::new()
                .memory_size(limits.max_memory_bytes)
                .instances(16)
                .memories(4)
                .tables(4)
                .table_elements(10_000)
                .trap_on_grow_failure(true)
                .build(),
        },
    );
    store.limiter(|host| &mut host.limits);
    store.set_hostcall_fuel(limits.max_transfer_bytes);
    let result = (|| {
        store.set_fuel(limits.fuel).context(RuntimeSnafu)?;
        let instance = linker
            .instantiate(&mut store, &component)
            .context(RuntimeSnafu)?;
        let proof_interface = component
            .get_export_index(None, "covalence:kernel/proof@0.1.0")
            .ok_or_else(|| Error::Guest {
                message: "component has no Covalence proof interface".into(),
            })?;
        let function_name = if many { "run-many" } else { "run" };
        let run_export = component
            .get_export_index(Some(&proof_interface), function_name)
            .ok_or_else(|| Error::Guest {
                message: format!("component proof interface has no {function_name} function"),
            })?;
        if many {
            let run = instance
                .get_typed_func::<(String,), (Result<Vec<NamedProof>, String>,)>(
                    &mut store,
                    &run_export,
                )
                .context(RuntimeSnafu)?;
            let (proofs,) = run
                .call(&mut store, (args.to_owned(),))
                .context(RuntimeSnafu)?;
            // Wasmtime 49 meters list storage and each string's encoded bytes
            // during owned canonical lifting, before allocating/copying them.
            // The explicit hostcall transfer budget bounds repeated overlapping
            // guest strings independently of WASM execution fuel. Owned lifting
            // also precedes automatic post-return,
            // which may free every returned pointer in a Rust-authored guest.
            proofs.map_err(|message| Error::Guest { message })
        } else {
            let run = instance
                .get_typed_func::<(String,), (Result<String, String>,)>(&mut store, &run_export)
                .context(RuntimeSnafu)?;
            let (proof,) = run
                .call(&mut store, (args.to_owned(),))
                .context(RuntimeSnafu)?;
            proof
                .map(|proof| {
                    vec![NamedProof {
                        name: "proof".into(),
                        proof,
                    }]
                })
                .map_err(|message| Error::Guest { message })
        }
    })();
    *session = store.into_data().session;
    result
}

/// A generated component and the receipt obtained by replaying it.
pub struct Export {
    /// Content address of the component bytes.
    pub component: Cid,
    /// Executable WebAssembly component bytes.
    pub bytes: Vec<u8>,
    /// Receipt from executing the component in a fresh session.
    pub receipt: Receipt,
    /// Export metadata including the checked judgment and dependency addresses.
    pub manifest: Value,
}

/// Export is bounded independently of certificate replay and guest execution.
/// Per-block authentication/decode bounds come from the session; total encoded
/// reads may occupy at most 64 MiB, including optional operator lookups and
/// excluding JSON overhead. Repeated operator names are probed only once.
const MAX_BUNDLE_BYTES: usize = 64 * 1024 * 1024;

struct BundleCollector<'a> {
    session: &'a KernelSession,
    seen: HashSet<Cid>,
    active: HashSet<Cid>,
    operators: HashSet<Cid>,
    nodes: usize,
    bytes: usize,
    blocks: Vec<serde_json::Value>,
}

impl<'a> BundleCollector<'a> {
    fn new(session: &'a KernelSession) -> Self {
        Self {
            session,
            seen: HashSet::new(),
            active: HashSet::new(),
            operators: HashSet::new(),
            nodes: 0,
            bytes: 0,
            blocks: Vec::new(),
        }
    }

    fn limit() -> Error {
        Error::Kernel {
            source: covalence_kernel::Error::Limit,
        }
    }

    fn account_bytes(&mut self, bytes: usize) -> Result<(), Error> {
        self.bytes = self.bytes.checked_add(bytes).ok_or_else(Self::limit)?;
        if self.bytes > MAX_BUNDLE_BYTES {
            return Err(Self::limit());
        }
        Ok(())
    }

    fn collect(&mut self, cid: Cid, depth: usize) -> Result<(), Error> {
        if self.active.contains(&cid) {
            return Err(Error::DependencyCycle { cid });
        }
        if self.seen.contains(&cid) {
            return Ok(());
        }
        let limits = self.session.limits();
        if depth >= limits.max_proof_depth || self.seen.len() >= limits.max_proof_nodes {
            return Err(Self::limit());
        }
        let bytes = self.session.block(&cid).context(KernelSnafu)?;
        self.account_bytes(bytes.len())?;
        let value = Value::decode(&bytes).context(DataSnafu)?;
        self.seen.insert(cid);
        self.active.insert(cid);
        self.collect_links(&value, depth, 0)?;
        self.active.remove(&cid);
        let json = value.to_json().context(DataSnafu)?;
        let is_proof = matches!(&value, Value::Map(map) if matches!(map.get("$type"), Some(Value::String(tag)) if tag.starts_with("vc.cov.proof#")));
        self.blocks
            .push(serde_json::json!({"cid":cid.to_string(), "json":json, "proof":is_proof}));
        Ok(())
    }

    fn collect_links(
        &mut self,
        value: &Value,
        block_depth: usize,
        syntax_depth: usize,
    ) -> Result<(), Error> {
        let limits = self.session.limits();
        if syntax_depth >= limits.decode.max_depth || self.nodes >= limits.decode.max_nodes {
            return Err(Self::limit());
        }
        self.nodes += 1;
        match value {
            Value::Link(cid) => self.collect((*cid).into(), block_depth + 1)?,
            Value::List(values) => {
                for value in values {
                    self.collect_links(value, block_depth, syntax_depth + 1)?;
                }
            }
            Value::Map(fields) => {
                // Naming opaque nominal types never requires CAS contents.
                if fields.get("$type") == Some(&Value::String("vc.cov.ty#const".into())) {
                    return Ok(());
                }
                let opaque_operator =
                    fields.get("$type") == Some(&Value::String("vc.cov.ty#app".into()));
                if opaque_operator {
                    self.collect_available_typedef(fields.get("op"), block_depth)?;
                }
                for (key, value) in fields {
                    // Metadata is authenticated inline but is not a proof
                    // dependency. The optional operator is handled above.
                    if key != "meta" && !(opaque_operator && key == "op") {
                        self.collect_links(value, block_depth, syntax_depth + 1)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn collect_available_typedef(
        &mut self,
        operator: Option<&Value>,
        block_depth: usize,
    ) -> Result<(), Error> {
        let Some(Value::Link(cid)) = operator else {
            return Ok(());
        };
        let cid = Cid::from(*cid);
        if self.active.contains(&cid) {
            return Err(Error::DependencyCycle { cid });
        }
        if self.seen.contains(&cid) || !self.operators.insert(cid) {
            return Ok(());
        }
        if self.operators.len() > self.session.limits().max_proof_nodes {
            return Err(Self::limit());
        }
        // This optional lookup is not a type-validity check. Missing, corrupt
        // or unrelated data cannot invalidate an opaque operator name. Only
        // authenticated canonical typedef descriptors become dependencies;
        // required links within such descriptors must then authenticate.
        let Ok(bytes) = self.session.block(&cid) else {
            return Ok(());
        };
        self.account_bytes(bytes.len())?;
        let Ok(Value::Map(fields)) = Value::decode(&bytes) else {
            return Ok(());
        };
        if fields.get("$type") == Some(&Value::String("vc.cov.def#typedef".into())) {
            self.collect(cid, block_depth + 1)?;
        }
        Ok(())
    }
}

/// Collect a checked certificate in dependency order for an untrusted generator.
pub fn certificate_bundle(
    session: &mut KernelSession,
    proof: &Cid,
) -> Result<serde_json::Value, Error> {
    let receipt = session.replay(proof).context(KernelSnafu)?;
    let mut collector = BundleCollector::new(session);
    collector.collect_links(&receipt.judgment, 0, 0)?;
    collector.collect(*proof, 0)?;
    Ok(serde_json::json!({"root": proof.to_string(), "blocks": collector.blocks}))
}

/// Export checked dependencies as a fixed guest template and rerun it fresh.
/// Generated Rust, WIT, lockfile and manifest remain under `output_dir`.
pub fn build_export(
    session: &mut KernelSession,
    proof: &Cid,
    output_dir: &Path,
) -> Result<Export, Error> {
    let receipt = session.replay(proof).context(KernelSnafu)?;
    let bundle = certificate_bundle(session, proof)?;
    let blocks = bundle["blocks"].as_array().expect("certificate blocks");
    fs::create_dir_all(output_dir).context(IoSnafu)?;
    let bundle_path = output_dir.join("bundle.json");
    fs::write(&bundle_path, bundle.to_string()).context(IoSnafu)?;
    let artifact = output_dir.join("proof.wasm");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../scripts/proofs/build.py");
    let output = Command::new("python3")
        .arg(script)
        .arg("--bundle")
        .arg(&bundle_path)
        .arg("--output")
        .arg(&artifact)
        .output()
        .context(IoSnafu)?;
    snafu::ensure!(
        output.status.success(),
        BuildSnafu {
            status: output.status,
            message: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    );
    let bytes = fs::read(&artifact).context(IoSnafu)?;
    let component = component_cid(&bytes);
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    let replayed = run_component(&mut fresh, &bytes, "", Some(&receipt.judgment))?;
    snafu::ensure!(replayed.proof == receipt.proof, JudgmentMismatchSnafu);
    let manifest_json = serde_json::json!({
        "component": {"$link": component.to_string()},
        "proof": {"$link": proof.to_string()},
        "judgment": serde_json::from_str::<serde_json::Value>(&receipt.judgment.to_json().context(DataSnafu)?).expect("Value JSON"),
        "dependencies": blocks.iter().map(|block| serde_json::json!({"$link":block["cid"]})).collect::<Vec<_>>(),
        "checker": "methane-prototype-v0",
        "abi": "covalence:kernel/proof@0.1.0",
    });
    let manifest = Value::from_json(&manifest_json.to_string()).context(DataSnafu)?;
    fs::write(
        output_dir.join("manifest.json"),
        manifest.to_json().context(DataSnafu)?,
    )
    .context(IoSnafu)?;
    Ok(Export {
        component,
        bytes,
        receipt: replayed,
        manifest,
    })
}

#[cfg(test)]
mod bundle_limits {
    use super::*;
    use covalence_kernel::KernelLimits;

    fn new_session(limits: KernelLimits) -> KernelSession {
        KernelSession::with_limits(Arc::new(MemoryCas::default()), limits)
    }

    #[test]
    fn active_dependencies_reject_cycles_before_completed_node_deduplication() {
        let mut session = new_session(KernelLimits::default());
        let cid = session.intern(Value::Integer(1)).unwrap();
        let mut collector = BundleCollector::new(&session);
        // A real cycle in authenticated hash-addressed data would require a
        // fixed point/collision. Exercise the active-path guard directly.
        collector.seen.insert(cid);
        collector.active.insert(cid);
        assert!(matches!(
            collector.collect(cid, 0),
            Err(Error::DependencyCycle { cid: actual }) if actual == cid
        ));
        assert_eq!(session.checked_len(), 0);
    }

    #[test]
    fn export_caps_aggregate_bytes_blocks_depth_and_shared_syntax_work() {
        let mut session = new_session(KernelLimits::default());
        let cid = session.intern(Value::Integer(1)).unwrap();
        let limit = |result| {
            assert!(matches!(
                result,
                Err(Error::Kernel {
                    source: covalence_kernel::Error::Limit
                })
            ));
        };
        let mut collector = BundleCollector::new(&session);
        collector.bytes = MAX_BUNDLE_BYTES;
        limit(collector.collect(cid, 0));
        let mut collector = BundleCollector::new(&session);
        limit(collector.collect(cid, session.limits().max_proof_depth));

        let limited = new_session(KernelLimits {
            max_proof_nodes: 0,
            ..KernelLimits::default()
        });
        limit(BundleCollector::new(&limited).collect(cid, 0));

        let limited = new_session(KernelLimits {
            decode: covalence_kernel::DecodeLimits {
                max_nodes: 1,
                ..covalence_kernel::DecodeLimits::default()
            },
            ..KernelLimits::default()
        });
        let mut collector = BundleCollector::new(&limited);
        collector.collect_links(&Value::Integer(1), 0, 0).unwrap();
        limit(collector.collect_links(&Value::Integer(2), 0, 0));
        assert!(collector.blocks.is_empty());
        assert_eq!(limited.checked_len(), 0);

        let limited = new_session(KernelLimits {
            decode: covalence_kernel::DecodeLimits {
                max_depth: 1,
                ..covalence_kernel::DecodeLimits::default()
            },
            ..KernelLimits::default()
        });
        limit(BundleCollector::new(&limited).collect_links(
            &Value::List(vec![Value::Integer(1)]),
            0,
            0,
        ));
    }

    #[test]
    fn optional_operator_probes_are_deduplicated_and_count_toward_read_budget() {
        let mut session = new_session(KernelLimits::default());
        let cid = session.intern(Value::Integer(42)).unwrap();
        let link = Value::Link(cid.try_into().unwrap());
        let mut collector = BundleCollector::new(&session);
        collector.collect_available_typedef(Some(&link), 0).unwrap();
        let bytes = collector.bytes;
        assert!(bytes > 0);
        collector.collect_available_typedef(Some(&link), 0).unwrap();
        assert_eq!(collector.bytes, bytes);
        assert_eq!(collector.operators.len(), 1);
        assert!(collector.blocks.is_empty());

        let mut collector = BundleCollector::new(&session);
        collector.bytes = MAX_BUNDLE_BYTES;
        assert!(matches!(
            collector.collect_available_typedef(Some(&link), 0),
            Err(Error::Kernel {
                source: covalence_kernel::Error::Limit
            })
        ));
        assert_eq!(session.checked_len(), 0);
    }
}
