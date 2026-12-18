use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    num::NonZeroU64,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{
    Commit, DomainId, ObjectId, ObjectIndex,
    assembly::{
        AssemblyClaim, AssemblyError, AssemblyProfile, AssemblyRule, Cardinality, ChildProfileRule,
        ChildrenVerified, MembershipMode, ObservationLaw, RoleSpec, encode_assembly,
    },
};
use covalence_cas_qr::{
    Alias, Assembly, ClaimSource, DEFAULT_BODY_LIMIT, Ecc, HttpCas, HttpError, Object, Observation,
    Origin, ParentEvidence, Registry, RenderError, ResolveError, Selector, Step, Symbol, Tag,
    TagError, resolve, resolve_text,
};
use covalence_cas_trait::{Cas, Error as StoreError, Get, GetExt, Put};
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn, O256};
use covalence_lib_dasl::Value;

type Block = Cid<Bdasl>;

const LIVE_DIGEST: &str = "4zwedy336vjq62dwpeinzxbnh3hnuowa4sdochopgvr243jotkba";
const LIVE_CID: &str = "bafkr4ihgnra6g67vkmhwq5tzcdonylj6z3ndvqheq3qr3tzvmoxg2lu2qi";

fn id(n: u8) -> O256 {
    O256::from_array([n; 32])
}

fn raw(bytes: &[u8]) -> Block {
    Block::of(Codec::Raw, HashFn::Blake3, bytes)
}

fn drisl(bytes: &[u8]) -> Block {
    Block::of(Codec::Drisl, HashFn::Blake3, bytes)
}

fn cid_with_bytes(cas: &dyn Cas, codec: Codec, bytes: &[u8]) -> Block {
    cas.put(bytes.to_vec().into()).unwrap();
    Block::of(codec, HashFn::Blake3, bytes)
}

fn write_value(cas: &dyn Cas, value: &Value) -> Block {
    cid_with_bytes(cas, Codec::Drisl, &value.encode().unwrap())
}

fn variants() -> Vec<Tag> {
    let mut object = Tag::block(drisl(b"commit"));
    object.object = Some(Object {
        id: ObjectId(id(7)),
        alias: None,
    });
    let mut assembly = Tag::block(drisl(b"assembly"));
    assembly.assembly = Some(Assembly {
        profile: "vc.cov.board.assembly.v1".into(),
        path: vec![Step {
            role: "items".into(),
            selector: Selector::Position(0),
        }],
    });
    let mut observation = assembly.clone();
    observation.observation = Some(Observation {
        law: "vc.cov.observe.items.v1".into(),
        peer: Some(drisl(b"peer")),
    });
    let mut combined = observation.clone();
    combined.root = object.root;
    combined.object = Some(Object {
        id: ObjectId(id(7)),
        alias: Some(Alias {
            domain: DomainId(id(9)),
            slot: NonZeroU64::new(42),
        }),
    });
    let mut snapshot = combined.clone();
    snapshot.snapshot = true;
    snapshot.origin = "https://cas.example:8443".parse().unwrap();
    snapshot.observation.as_mut().unwrap().peer = None;
    snapshot.assembly.as_mut().unwrap().path[0].selector = Selector::Key(vec![0, 255]);
    let mut member = assembly.clone();
    member.assembly.as_mut().unwrap().path[0].selector = Selector::Member(raw(b"member"));
    let mut law_only = observation.clone();
    law_only.assembly = None;
    vec![
        Tag::block(raw(b"block")),
        object,
        assembly,
        observation,
        combined,
        snapshot,
        member,
        law_only,
    ]
}

#[test]
fn round_trip_all_tag_variants_and_render() {
    for tag in variants() {
        let canonical = tag.encode().unwrap();
        assert_eq!(Tag::decode(&canonical).unwrap(), tag);
        assert_eq!(
            Tag::decode(&canonical).unwrap().encode().unwrap(),
            canonical
        );
        let symbol = Symbol::new(&tag, Ecc::M, 13).unwrap();
        let budget = symbol.budget();
        assert_eq!(budget.payload_bytes, canonical.len());
        assert_eq!(budget.modules, 17 + i32::from(budget.version) * 4);
        assert_eq!(
            (budget.byte_capacity, budget.alphanumeric_capacity),
            (331, 483)
        );
        assert!(symbol.dark(0, 0));
        assert!(!symbol.dark(1, 1));
        assert!(symbol.dark(3, 3));
        assert!(!symbol.dark(-1, 0));
        assert!(
            symbol
                .svg()
                .contains(&format!("viewBox=\"0 0 {0} {0}\"", budget.modules + 8))
        );
        let width = (budget.modules + 8) as usize;
        let ascii = symbol.terminal(true);
        assert_eq!(ascii.lines().count(), width);
        assert!(ascii.lines().all(|line| line.len() == width * 2));
        let unicode = symbol.terminal(false);
        assert_eq!(unicode.lines().count(), width.div_ceil(2));
        assert!(unicode.lines().all(|line| line.chars().count() == width));
    }
}

#[test]
fn strict_tag_rejections() {
    let tags = variants();
    let encoded = tags[0].encode().unwrap();
    let (raw, _) = encoded.split_once(';').unwrap();
    let assembly = tags[2].encode().unwrap();
    let combined = tags[4].encode().unwrap();
    let (prefix, parameters) = combined.split_once(';').unwrap();
    let mut fields: Vec<_> = parameters.split(';').collect();
    fields.swap(2, 3);
    let reordered = format!("{prefix};{}", fields.join(";"));
    let mut invalid = vec![
        raw.to_uppercase(),
        format!("{raw}="),
        format!("{raw};"),
        format!("{raw}\n"),
        format!("{raw}\0"),
        format!("{raw};x=unknown"),
        format!("{raw};h=cas.autoresearch.inc"),
        format!("{raw};h=https://example.com"),
        format!("{raw};h=example.com/path"),
        format!("{raw};h=example.com:443"),
        format!("{raw};h=user@example.com"),
        format!("{raw};h=EXAMPLE.COM"),
        format!("{raw};h=example.com?x"),
        format!("{raw};h=example.com#x"),
        format!("{raw};a={}", "a".repeat(52)),
        format!("{raw};l=observation"),
        format!("{assembly};p=another"),
        assembly.replace(":i0", ":i00"),
        assembly.replace(":i0", ":k0F"),
        assembly.replace(":i0", ":k1"),
        format!("{combined};{}", fields[0]),
        reordered,
        format!("{prefix};o={}", "a".repeat(51)),
        format!("cq1:r{}b", "a".repeat(51)), // Nonzero padding bits.
        format!("cq1:r{}0", "a".repeat(51)),
        format!("cq1:x{}", "a".repeat(52)),
    ];
    invalid.push(format!("{raw};h=example.com;h=example.org"));
    for text in invalid {
        assert!(Tag::decode(&text).is_err(), "accepted {text:?}");
    }
    for origin in [
        "http://example.com",
        "ftp://example.com",
        "https://example.com/",
        "https://example.com/../",
        "https://example.com:443",
        "https://user:pass@example.com",
    ] {
        assert!(origin.parse::<Origin>().is_err(), "accepted {origin}");
    }
    assert!(matches!(
        Tag::decode(&"a".repeat(2954)),
        Err(TagError::TagTooLong)
    ));
    let sha = Tag::block(Block::of(Codec::Raw, HashFn::Sha256, b"sha"));
    assert!(matches!(sha.encode(), Err(TagError::UnsupportedCid)));
}

#[test]
fn exact_qr_capacity_and_ecc_budget() {
    let tag = Tag::block(LIVE_CID.parse().unwrap());
    for (ecc, byte, alpha) in [
        (Ecc::L, 2953, 4296),
        (Ecc::M, 2331, 3391),
        (Ecc::Q, 1663, 2420),
        (Ecc::H, 1273, 1852),
    ] {
        let budget = Symbol::new(&tag, ecc, 40).unwrap().budget();
        assert_eq!(
            (budget.byte_capacity, budget.alphanumeric_capacity),
            (byte, alpha)
        );
        assert_eq!(budget.ecc, ecc);
        assert!(matches!(
            Symbol::new(&tag, ecc, budget.version - 1),
            Err(RenderError::Budget { .. })
        ));
    }
    let budget = Symbol::new(&tag, Ecc::M, 12).unwrap().budget();
    assert_eq!(
        (budget.payload_bytes, budget.version, budget.modules),
        (87, 6, 41)
    );
    assert!(matches!(
        Symbol::new(&tag, Ecc::L, 41),
        Err(RenderError::Version)
    ));
    for version in 1..=40 {
        let _ = Symbol::new(&tag, Ecc::H, version);
    }
}

#[derive(Clone)]
enum Override {
    Body(Vec<u8>),
    Chunked(Vec<u8>),
    Truncated,
    Missing,
    Redirect,
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    headers: Vec<String>,
}

#[derive(Default)]
struct ServerState {
    overrides: BTreeMap<String, Override>,
    requests: Vec<Request>,
}

struct Server {
    address: std::net::SocketAddr,
    state: Arc<Mutex<ServerState>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn new(backing: Arc<dyn Cas>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(ServerState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (state, stop) = (state.clone(), stop.clone());
            thread::spawn(move || {
                for socket in listener.incoming() {
                    let mut socket = socket.unwrap();
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    socket
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reader = BufReader::new(&mut socket);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let mut fields = line.split_whitespace();
                    let method = fields.next().unwrap().to_owned();
                    let path = fields.next().unwrap().to_owned();
                    assert_eq!(fields.next(), Some("HTTP/1.1"));
                    let mut headers = Vec::new();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line.trim().is_empty() {
                            break;
                        }
                        headers.push(line.split_once(':').unwrap().0.to_ascii_lowercase());
                    }
                    let head = method == "HEAD";
                    let body = {
                        let mut state = state.lock().unwrap();
                        let body = state.overrides.get(&path).cloned();
                        state.requests.push(Request {
                            method,
                            path: path.clone(),
                            headers,
                        });
                        body
                    };
                    let body = body.unwrap_or_else(|| {
                        let digest = path
                            .strip_prefix("/blake3/")
                            .unwrap()
                            .strip_suffix("/bytes")
                            .unwrap();
                        let tag = Tag::decode(&format!("cq1:r{digest}")).unwrap();
                        backing
                            .get(&tag.root.into())
                            .unwrap()
                            .map_or(Override::Missing, |b| Override::Body(b.to_vec()))
                    });
                    match body {
                        Override::Missing => write!(socket, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap(),
                        Override::Redirect => write!(socket, "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nLocation: /other\r\nConnection: close\r\n\r\n").unwrap(),
                        Override::Body(bytes) => {
                            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
                            if !head { socket.write_all(&bytes).unwrap(); }
                        }
                        Override::Truncated => write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nshort").unwrap(),
                        Override::Chunked(bytes) => {
                            write!(socket, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
                            if !head {
                                write!(socket, "{:x}\r\n", bytes.len()).unwrap();
                                socket.write_all(&bytes).unwrap();
                                write!(socket, "\r\n0\r\n\r\n").unwrap();
                            }
                        }
                    }
                }
            })
        };
        Self {
            address,
            state,
            stop,
            thread: Some(thread),
        }
    }

    fn client(&self, limit: u64) -> HttpCas {
        HttpCas::loopback(self.address.port(), limit)
    }

    fn set(&self, cid: Block, response: Override) {
        self.state
            .lock()
            .unwrap()
            .overrides
            .insert(path(cid), response);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        let outcome = self.thread.take().unwrap().join();
        if !thread::panicking() {
            outcome.unwrap();
        }
    }
}

fn path(cid: Block) -> String {
    Tag::block(cid)
        .root_url()
        .unwrap()
        .strip_prefix("https://public-cas.autoresearch.inc")
        .unwrap()
        .into()
}

fn backend(error: &StoreError) -> &HttpError {
    match error {
        StoreError::Backend { source } => source.downcast_ref::<HttpError>().unwrap(),
        other => panic!("expected typed HTTP backend error, got {other}"),
    }
}

#[test]
fn batch_reserves_declared_length_before_reading_and_rejects_short_body() {
    let server = Server::new(MemoryCas::default().into_dyn());
    let cid = raw(b"short");
    server.set(cid, Override::Truncated);
    let cas = server.client(6);
    let keys = [cid.into()];
    assert!(matches!(
        cas.get_facts_unchecked(&keys, 5),
        Err(StoreError::ByteLimit)
    ));
    assert!(matches!(
        backend(&cas.get_facts_unchecked(&keys, 6).unwrap_err()),
        HttpError::Body { .. } | HttpError::Length
    ));
}

#[test]
fn http_contract_and_bounds() {
    let memory = MemoryCas::default().into_dyn();
    let bytes = b"block";
    let cid = cid_with_bytes(&*memory, Codec::Raw, bytes);
    let key = cid.into();
    let server = Server::new(memory);
    let cas = server.client(bytes.len() as u64);
    assert_eq!(cas.size(&key).unwrap(), Some(5));
    assert!(cas.has(&key).unwrap());
    assert_eq!(cas.get_fact(&key).unwrap().unwrap().bytes().as_ref(), bytes);
    let sha = Block::of(Codec::Raw, HashFn::Sha256, bytes).into();
    assert!(matches!(
        backend(&cas.get(&sha).unwrap_err()),
        HttpError::UnsupportedHash
    ));
    let short = Cid::new(Format::BLAKE3, &[0; 31]).unwrap();
    assert!(matches!(
        backend(&cas.get(&short).unwrap_err()),
        HttpError::InvalidDigest
    ));
    assert!(matches!(
        backend(&cas.put("write".into()).unwrap_err()),
        HttpError::ReadOnly
    ));
    server.set(cid, Override::Body(b"blocK".to_vec()));
    assert!(matches!(
        backend(&cas.get_fact(&key).unwrap_err()),
        HttpError::DigestMismatch { .. }
    ));
    server.set(cid, Override::Body(b"blocks".to_vec()));
    assert!(matches!(
        backend(&cas.size(&key).unwrap_err()),
        HttpError::TooLarge { limit: 5 }
    ));
    assert!(matches!(
        backend(&cas.get(&key).unwrap_err()),
        HttpError::TooLarge { limit: 5 }
    ));
    server.set(cid, Override::Chunked(bytes.to_vec()));
    assert_eq!(cas.get(&key).unwrap().unwrap().as_ref(), bytes);
    server.set(cid, Override::Chunked(b"blocks".to_vec()));
    assert!(matches!(
        backend(&cas.get(&key).unwrap_err()),
        HttpError::TooLarge { limit: 5 }
    ));
    server.set(cid, Override::Missing);
    assert!(!cas.has(&key).unwrap());
    assert!(cas.get(&key).unwrap().is_none());
    server.set(cid, Override::Redirect);
    assert!(matches!(
        backend(&cas.get(&key).unwrap_err()),
        HttpError::Status { .. }
    ));
    let state = server.state.lock().unwrap();
    assert_eq!(
        state
            .requests
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        [
            "HEAD", "HEAD", "GET", "GET", "HEAD", "GET", "GET", "GET", "HEAD", "GET", "GET"
        ]
    );
    for req in &state.requests {
        assert_eq!(req.path, path(cid));
        assert!(
            req.headers
                .iter()
                .all(|header| matches!(header.as_str(), "host" | "accept" | "connection")),
            "{req:?}"
        );
    }
}

const ROOT_PROFILE: AssemblyProfile<'static> = AssemblyProfile {
    profile_id: "vc.cov.board.assembly.v1",
    identity_metadata_keys: &["kind"],
    roles: &[RoleSpec {
        name: "parts",
        allowed_child_profiles: &[ChildProfileRule::Assembly(&PART_PROFILE)],
        cardinality: Cardinality { min: 1, max: 1 },
        membership: MembershipMode::Ordered,
    }],
};
const PART_PROFILE: AssemblyProfile<'static> = AssemblyProfile {
    profile_id: "vc.cov.board.part.v1",
    identity_metadata_keys: &[],
    roles: &[RoleSpec {
        name: "items",
        allowed_child_profiles: &[ChildProfileRule::Raw],
        cardinality: Cardinality { min: 1, max: 1 },
        membership: MembershipMode::Ordered,
    }],
};

fn parts<'a>(layout: &'a ChildrenVerified<'_>) -> Option<&'a Value> {
    let Value::Map(fields) = layout.assembly().value() else {
        return None;
    };
    fields.get("parts")
}

#[test]
fn full_http_graph_and_rejections() {
    let backing = MemoryCas::default().into_dyn();
    let leaf = cid_with_bytes(&*backing, Codec::Raw, b"leaf");
    let part = encode_assembly(
        &PART_PROFILE,
        BTreeMap::from([("items".into(), Value::List(vec![Value::Link(leaf)]))]),
    )
    .unwrap();
    let part_cid = write_value(&*backing, &part);
    let make_root = |kind: &str, member| {
        encode_assembly(
            &ROOT_PROFILE,
            BTreeMap::from([
                ("kind".into(), Value::String(kind.into())),
                ("parts".into(), Value::List(vec![Value::Link(member)])),
            ]),
        )
        .unwrap()
    };
    let root = make_root("primary", part_cid);
    let root_cid = write_value(&*backing, &root);
    let same = write_value(&*backing, &make_root("peer", part_cid));
    let different_leaf = cid_with_bytes(&*backing, Codec::Raw, b"different");
    let different_part = write_value(
        &*backing,
        &encode_assembly(
            &PART_PROFILE,
            BTreeMap::from([(
                "items".into(),
                Value::List(vec![Value::Link(different_leaf)]),
            )]),
        )
        .unwrap(),
    );
    let different = write_value(&*backing, &make_root("peer", different_part));
    let wrong_profile = write_value(&*backing, &make_root("wrong child", leaf));

    let object = ObjectId(id(4));
    let domain = DomainId(id(5));
    let index = ObjectIndex::empty(backing.clone())
        .unwrap()
        .put(object, &root)
        .unwrap();
    let (index, slot) = index.attach(domain, object).unwrap();
    let commit = Commit {
        state: index.root(),
        parents: vec![],
        metadata: Value::Null,
    }
    .store(&*backing)
    .unwrap();
    assert_ne!(commit, root_cid);
    let mut tag = Tag::block(commit);
    tag.object = Some(Object {
        id: object,
        alias: Some(Alias {
            domain,
            slot: Some(slot),
        }),
    });
    tag.assembly = Some(Assembly {
        profile: ROOT_PROFILE.profile_id.into(),
        path: ["parts", "items"]
            .map(|role| Step {
                role: role.into(),
                selector: Selector::Position(0),
            })
            .into(),
    });
    tag.observation = Some(Observation {
        law: "vc.cov.observe.parts.v1".into(),
        peer: Some(same),
    });
    let profile = &ROOT_PROFILE;
    let law = ObservationLaw {
        observation: "vc.cov.observe.parts.v1",
        evaluate: |left, right| parts(left) == parts(right),
    };
    let registry = Registry {
        profiles: &[profile, &PART_PROFILE],
        laws: &[&law],
    };
    let rule = AssemblyRule {
        profile,
        rule_id: "board",
        rule_version: "v1",
        child_rules: &[],
        evaluate: |input| input.claim.conclusion == Value::Bool(true) && input.evidence.len() == 1,
    };
    let claim = AssemblyClaim {
        assembly_root: root_cid,
        profile_version: profile.profile_id.into(),
        rule_id: rule.rule_id.into(),
        rule_version: rule.rule_version.into(),
        context_cut: commit,
        conclusion: Value::Bool(true),
        evidence: vec![leaf],
        child_claims: vec![],
    };
    let expected_claim_cid = write_value(&*backing, &claim.to_value());
    let server = Server::new(backing.clone());
    let cas = server.client(DEFAULT_BODY_LIMIT);
    let run = || {
        resolve_text(
            &tag.encode().unwrap(),
            &cas,
            &registry,
            Some(ParentEvidence {
                rule: &rule,
                context: commit,
                claim: ClaimSource::Block(expected_claim_cid),
                child_claims: &[],
            }),
        )
    };
    let report = run().unwrap();
    assert_eq!(report, run().unwrap());
    assert_eq!(
        report,
        resolve(
            &tag,
            &*backing,
            &registry,
            Some(ParentEvidence {
                rule: &rule,
                context: commit,
                claim: ClaimSource::Block(expected_claim_cid),
                child_claims: &[]
            })
        )
        .unwrap()
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["codec"], "drisl");
    assert_eq!(json["url"], Tag::block(root_cid).root_url().unwrap());
    assert_eq!(json["object"]["snapshot"], index.root().to_string());
    assert_eq!(json["object"]["slot"], slot.get());
    assert_eq!(
        json["assembly"]["children"],
        serde_json::json!([part_cid.to_string(), leaf.to_string()])
    );
    assert_eq!(
        json["assembly"]["parent_claim"],
        expected_claim_cid.to_string()
    );
    assert_eq!(json["observation"]["equivalent_peer"], same.to_string());
    assert_eq!(report.to_string(), run().unwrap().to_string());

    let mut law_only = Tag::block(root_cid);
    law_only.observation = tag.observation.clone();
    let inferred = resolve(&law_only, &cas, &registry, None).unwrap();
    assert_eq!(inferred.observation, report.observation);
    assert_eq!(inferred.assembly.unwrap().profile, ROOT_PROFILE.profile_id);

    let mut snapshot = tag.clone();
    snapshot.root = index.root();
    snapshot.snapshot = true;
    snapshot
        .object
        .as_mut()
        .unwrap()
        .alias
        .as_mut()
        .unwrap()
        .slot = None;
    assert_eq!(
        resolve(&snapshot, &cas, &registry, None).unwrap().object,
        report.object
    );
    let mut bad_object = tag.clone();
    bad_object.object.as_mut().unwrap().id = ObjectId(id(99));
    assert!(matches!(
        resolve(&bad_object, &cas, &registry, None),
        Err(ResolveError::Binding)
    ));
    let mut bad_alias = tag.clone();
    bad_alias
        .object
        .as_mut()
        .unwrap()
        .alias
        .as_mut()
        .unwrap()
        .slot = NonZeroU64::new(99);
    assert!(matches!(
        resolve(&bad_alias, &cas, &registry, None),
        Err(ResolveError::Binding)
    ));

    let mut other = tag.clone();
    other.observation.as_mut().unwrap().peer = Some(different);
    assert!(matches!(resolve(&other, &cas, &registry, None),
        Err(ResolveError::Assembly { source }) if matches!(*source, AssemblyError::ObservationRejected)));
    other.observation.as_mut().unwrap().peer = None;
    assert!(
        resolve(&other, &cas, &registry, None)
            .unwrap()
            .observation
            .unwrap()
            .equivalent_peer
            .is_none()
    );

    let mut bad_assembly = Tag::block(wrong_profile);
    bad_assembly.assembly = tag.assembly.clone();
    assert!(matches!(resolve(&bad_assembly, &cas, &registry, None),
        Err(ResolveError::Assembly { source }) if matches!(*source, AssemblyError::ChildProfile { .. })));

    let mut rejected = claim.clone();
    rejected.conclusion = Value::Bool(false);
    assert!(matches!(resolve(&tag, &cas, &registry,
        Some(ParentEvidence { rule: &rule, context: commit, claim: ClaimSource::Inline(&rejected), child_claims: &[] })),
        Err(ResolveError::Assembly { source }) if matches!(*source, AssemblyError::RuleRejected)));

    let malformed = cid_with_bytes(&*backing, Codec::Drisl, &[0x18, 0x00]);
    assert!(
        matches!(resolve(&Tag::block(malformed), &cas, &registry, None),
        Err(ResolveError::Store { source }) if matches!(*source, StoreError::InvalidDrisl { .. }))
    );
    assert!(matches!(
        resolve(&Tag::block(raw(b"absent")), &cas, &registry, None),
        Err(ResolveError::Missing { .. })
    ));
    server.set(expected_claim_cid, Override::Missing);
    assert!(run().is_err());
    server.set(
        expected_claim_cid,
        Override::Body(claim.to_value().encode().unwrap()),
    );
    server.set(part_cid, Override::Body(b"tampered".to_vec()));
    assert!(
        matches!(run(), Err(ResolveError::Assembly { source }) if matches!(&*source,
        AssemblyError::Index { source: covalence_cas_object_index::Error::Store { source } }
        if matches!(backend(source), HttpError::DigestMismatch { .. })))
    );
    server.set(part_cid, Override::Missing);
    assert!(run().is_err());
}

#[test]
fn cli_process_interfaces() {
    let binary = env!("CARGO_BIN_EXE_cas-qr");
    let encode = Command::new(binary)
        .args(["encode", LIVE_CID])
        .output()
        .unwrap();
    assert!(encode.status.success());
    let tag = str::from_utf8(&encode.stdout).unwrap().trim();
    assert_eq!(
        tag,
        format!("cq1:r{LIVE_DIGEST};h=public-cas.autoresearch.inc")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&encode.stderr).unwrap()["version"],
        6
    );
    let decode = Command::new(binary).args(["decode", tag]).output().unwrap();
    assert!(decode.status.success());
    let metadata: serde_json::Value = serde_json::from_slice(&decode.stdout).unwrap();
    assert_eq!(metadata["root"], LIVE_CID);
    assert_eq!(metadata["origin"], "https://public-cas.autoresearch.inc");

    let legacy = Command::new(binary)
        .args([
            "encode",
            LIVE_CID,
            "--origin",
            "https://cas.autoresearch.inc",
        ])
        .output()
        .unwrap();
    assert!(legacy.status.success());
    let legacy = str::from_utf8(&legacy.stdout).unwrap().trim();
    assert_eq!(legacy, format!("cq1:r{LIVE_DIGEST}"));
    let legacy = Tag::decode(legacy).unwrap();
    assert_eq!(legacy.origin.to_string(), "https://cas.autoresearch.inc");
    let render = Command::new(binary)
        .args(["render", tag, "--format", "svg"])
        .output()
        .unwrap();
    assert!(render.status.success());
    assert!(render.stdout.starts_with(b"<svg "));
    let limited = Command::new(binary)
        .args(["render", tag, "--max-version", "1"])
        .output()
        .unwrap();
    assert!(!limited.status.success());
    assert!(limited.stdout.is_empty());
}

#[test]
#[ignore = "requires the public CAS HTTPS endpoint"]
fn public_http_smoke() {
    let tag = Tag::block(LIVE_CID.parse().unwrap());
    let cas = HttpCas::default();
    assert_eq!(cas.size(&tag.root.into()).unwrap(), Some(32));
    let report = resolve(&tag, &cas, &Registry::default(), None).unwrap();
    assert_eq!(report.bytes, 32);
    assert_eq!(report.blake3, LIVE_DIGEST);
    assert_eq!(report.cid, LIVE_CID);
    let again = resolve(&tag, &cas, &Registry::default(), None).unwrap();
    assert_eq!(
        serde_json::to_string(&report).unwrap(),
        serde_json::to_string(&again).unwrap()
    );
    println!("{report}");
}
