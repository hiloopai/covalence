//! Wire identities, and the records that decoding refuses.

use covalence_app_tasks::{
    Attachments, ContentRef, Error, HarnessRef, ImageRef, Item, ItemRef, Link, Record, RootRef,
    SchemaRef, SpecRef, TaskId,
    event::Event,
    sandbox::{Environment, Hostname, Policy, SandboxRoot, Startup, Workspace},
    task::{Harness, ResolvedTask, TaskRoot, TaskSpec},
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Put, PutDrisl};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;

fn vectors() -> Vec<(String, String, Value)> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(include_str!("vectors.json")).unwrap();
    rows.into_iter()
        .map(|row| {
            let text = |key: &str| row[key].as_str().unwrap().to_owned();
            let value = Value::from_json(&row["value"].to_string()).unwrap();
            (text("record"), text("cid"), value)
        })
        .collect()
}

fn first(record: &str) -> Value {
    vectors().into_iter().find(|v| v.0 == record).unwrap().2
}

fn check<R: Record + PartialEq + std::fmt::Debug>(cid: &str, value: Value) {
    let record = R::from_value(value.clone()).unwrap();
    assert_eq!(record.to_value().unwrap(), value);
    let link = record.link().unwrap();
    assert_eq!(link.into().to_string(), cid, "{}", R::NAME);
    let bytes = record.encode().unwrap();
    assert_eq!(R::decode(link, bytes.into()).unwrap(), record);
    assert!(R::decode(link, b"\xa0".as_slice().into()).is_err());
}

fn decodes(record: &str, value: Value) -> bool {
    match record {
        "environment" => Environment::from_value(value).is_ok(),
        "event" => Event::<TaskId>::from_value(value).is_ok(),
        "harness" => Harness::from_value(value).is_ok(),
        "item" => Item::from_value(value).is_ok(),
        "policy" => Policy::from_value(value).is_ok(),
        "sandbox" => SandboxRoot::from_value(value).is_ok(),
        "spec" => TaskSpec::from_value(value).is_ok(),
        "startup" => Startup::from_value(value).is_ok(),
        "task" => TaskRoot::from_value(value).is_ok(),
        _ => panic!("unknown record {record}"),
    }
}

#[test]
fn vectors_keep_their_identities() {
    for (record, cid, value) in vectors() {
        match record.as_str() {
            "environment" => check::<Environment>(&cid, value),
            "event" => {
                check::<Event<TaskId>>(&cid, value.clone());
                check::<Event<RootRef>>(&cid, value);
            }
            "harness" => check::<Harness>(&cid, value),
            "item" => check::<Item>(&cid, value),
            "policy" => check::<Policy>(&cid, value),
            "sandbox" => check::<SandboxRoot>(&cid, value),
            "spec" => check::<TaskSpec>(&cid, value),
            "startup" => check::<Startup>(&cid, value),
            "task" => check::<TaskRoot>(&cid, value),
            _ => panic!("unknown record {record}"),
        }
    }
}

fn with(value: &Value, key: &str, field: Option<Value>) -> Value {
    let Value::Map(mut fields) = value.clone() else {
        panic!("expected a map")
    };
    match field {
        Some(field) => fields.insert(key.into(), field),
        None => fields.remove(key),
    };
    Value::Map(fields)
}

#[test]
fn decoding_needs_every_field_and_no_others() {
    let optional = [
        ("sandbox", "task"),
        ("startup", "setup"),
        ("event", "expiresAt"),
    ];
    for (record, _, value) in vectors() {
        let Value::Map(fields) = &value else {
            panic!("expected a map")
        };
        for key in fields.keys() {
            let expected = optional.contains(&(record.as_str(), key));
            assert_eq!(
                decodes(&record, with(&value, key, None)),
                expected,
                "{record}.{key}"
            );
            assert!(
                !decodes(&record, with(&value, key, Some(Value::Null))),
                "{record}.{key}"
            );
        }
        assert!(!decodes(&record, with(&value, "extra", Some(Value::Null))));
    }
}

#[test]
fn a_record_never_decodes_as_another_kind() {
    let kinds = [
        "environment",
        "event",
        "harness",
        "item",
        "policy",
        "sandbox",
        "spec",
        "startup",
        "task",
    ];
    for (record, _, value) in vectors() {
        for kind in kinds {
            assert_eq!(
                decodes(kind, value.clone()),
                kind == record,
                "{record} as {kind}"
            );
        }
    }
}

#[test]
fn links_check_the_hash_and_codec() {
    let cid = |codec, hash| Cid::<Bdasl>::of(codec, hash, b"x");
    let raw = cid(Codec::Raw, HashFn::Blake3);
    let drisl = cid(Codec::Drisl, HashFn::Blake3);
    assert!(SpecRef::new(drisl).is_ok());
    assert!(SpecRef::new(raw).is_err());
    assert!(ContentRef::new(drisl).is_ok());
    assert!(ContentRef::new(raw).is_ok());
    for codec in [Codec::Raw, Codec::Drisl] {
        assert!(SpecRef::new(cid(codec, HashFn::Sha256)).is_err());
        assert!(ContentRef::new(cid(codec, HashFn::Sha256)).is_err());
    }
    assert_eq!(drisl.to_string().parse::<SpecRef>().unwrap().link(), drisl);
    assert!(drisl.to_string().to_uppercase().parse::<SpecRef>().is_err());
}

#[test]
fn attachments_are_sorted_and_stay_in_the_workspace() {
    let item = ItemRef::new(first("item").cid().unwrap()).unwrap();
    let named =
        |names: &[&str]| Attachments::new(names.iter().map(|name| (name.parse().unwrap(), item)));
    assert_eq!(
        named(&["b", "a/c", "a/b"]).unwrap(),
        named(&["a/b", "b", "a/c"]).unwrap()
    );
    // "a-b" sorts between "a" and "a/b".
    for names in [&["a", "a"][..], &["a", "a/b"], &["a/b/c", "a-b", "a"]] {
        assert!(named(names).is_err(), "{names:?}");
    }
    let startup = first("startup");
    let Value::Map(fields) = &startup else {
        panic!("expected a map")
    };
    let Value::List(mut inputs) = fields["inputs"].clone() else {
        panic!("expected a list")
    };
    inputs.reverse();
    assert!(!decodes(
        "startup",
        with(&startup, "inputs", Some(Value::List(inputs)))
    ));
}

#[test]
fn startup_and_policy_values_are_checked() {
    for host in ["localhost", "a-b.example.com", "1.example.com"] {
        assert!(host.parse::<Hostname>().is_ok(), "{host}");
    }
    for host in [
        "",
        "A.com",
        "*.a.com",
        "a.com.",
        "a.com:443",
        "-a.com",
        "a..com",
        "127.0.0.1",
    ] {
        assert!(host.parse::<Hostname>().is_err(), "{host}");
    }
    let policy = first("policy");
    for bad in [0, -1, i64::from(u32::MAX) + 1] {
        assert!(!decodes(
            "policy",
            with(&policy, "cpu-millis", Some(Value::Integer(bad)))
        ));
    }
    let hosts = ["b.com", "a.com"]
        .map(|host| Value::String(host.into()))
        .to_vec();
    assert!(!decodes(
        "policy",
        with(&policy, "https-hosts", Some(Value::List(hosts)))
    ));
}

struct Fixture {
    store: MemoryCas,
}

impl Fixture {
    fn put<R: Record>(&self, record: &R) -> R::Ref {
        self.store
            .put_bdasl(record.encode().unwrap().into())
            .unwrap()
            .try_into()
            .unwrap()
    }

    fn block(&self, text: &str) -> Link {
        let bytes = Value::String(text.into()).encode().unwrap();
        self.store.put_bdasl(bytes.into()).unwrap()
    }

    fn raw(&self, bytes: &'static [u8]) -> ContentRef {
        let cid: Cid = self.store.put(bytes.into()).unwrap();
        ContentRef::new(cid.cast().unwrap()).unwrap()
    }

    fn item(&self) -> ItemRef {
        self.put(&Item {
            schema: SchemaRef::new(self.block("schema")).unwrap(),
            data: self.raw(b"data"),
        })
    }

    fn spec(&self, input: &str, attachment: &str) -> TaskSpec {
        let attach = |name: &str| Attachments::new([(name.parse().unwrap(), self.item())]).unwrap();
        let startup = self.put(&Startup {
            cwd: "/work".parse().unwrap(),
            setup: None,
            inputs: attach(input),
        });
        let environment = self.put(&Environment {
            image: ImageRef::new(self.block("image")).unwrap(),
            startup,
            policy: self.put(&Policy::from_value(first("policy")).unwrap()),
        });
        let content = ContentRef::new(self.block("package")).unwrap();
        TaskSpec {
            environment,
            harness: self.put(&Harness {
                package: content,
                config: content,
            }),
            attachments: attach(attachment),
        }
    }
}

#[test]
fn resolving_a_task_checks_every_linked_record() {
    let fixture = Fixture {
        store: MemoryCas::default(),
    };
    let load = |spec: &TaskSpec| {
        let root = TaskRoot::new(fixture.put(spec));
        ResolvedTask::load(&fixture.store, fixture.put(&root))
    };
    let spec = fixture.spec("repo", "notes.md");
    let task = load(&spec).unwrap();
    assert_eq!(task.spec, spec);
    assert_eq!(task.sandbox.nonce, task.root.nonce);
    assert_eq!(task.sandbox.environment, spec.environment);
    let workspace = Workspace::load(&fixture.store, spec.environment).unwrap();
    assert_eq!(task.workspace, workspace);

    // A stored record of another kind.
    let swapped = TaskSpec {
        harness: HarnessRef::new(spec.environment.link()).unwrap(),
        ..spec.clone()
    };
    assert!(matches!(load(&swapped), Err(Error::Schema { .. })));

    let absent = Value::String("absent".into()).cid().unwrap();
    let missing = TaskSpec {
        harness: HarnessRef::new(absent).unwrap(),
        ..spec.clone()
    };
    assert!(matches!(load(&missing), Err(Error::Missing { link, .. }) if link == absent));

    let image = fixture.put(&Environment {
        image: ImageRef::new(absent).unwrap(),
        ..workspace.environment
    });
    let missing = TaskSpec {
        environment: image,
        ..spec
    };
    assert!(matches!(
        load(&missing),
        Err(Error::Missing { field: "image", .. })
    ));

    assert!(load(&fixture.spec("repo", "repo/notes.md")).is_err());
}

#[test]
fn stored_deadlines_require_chronos_canonical_utc_form() {
    let event = first("event");
    for invalid in ["2027-02-29T00:00:00Z", "2027-01-01T00:00:00+00:00"] {
        assert!(!decodes(
            "event",
            with(&event, "expiresAt", Some(Value::String(invalid.into())))
        ));
    }
}
