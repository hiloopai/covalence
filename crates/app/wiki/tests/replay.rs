use covalence_app_wiki::{Catalogue, Error, Kind};
use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{Commit, DomainId, Limits, ObjectId, ObjectIndex};
use covalence_cas_trait::{Cas, GetExt, map};
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_dasl::Value;
use covalence_lib_error::BoxError;
use serde_json::Value as Json;

const LIMITS: Limits = Limits {
    blocks: 100,
    rows: 100,
    bytes: 100_000,
};

fn object(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}
fn id(n: u8) -> Value {
    Value::Bytes(vec![n; 32].into())
}
fn txt(s: &str) -> Value {
    Value::String(s.into())
}
fn read(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Value, BoxError> {
    Ok(Value::from_fact(
        &cas.get_fact(&cid.into())?.ok_or("missing block")?,
    )?)
}
fn commit(
    cas: &dyn Cas,
    s: &ObjectIndex,
    parents: Vec<Cid<Bdasl>>,
) -> Result<Cid<Bdasl>, BoxError> {
    Ok(Commit {
        state: s.root(),
        parents,
        metadata: Value::Null,
    }
    .store(cas)?)
}
fn field<'a>(v: &'a Value, k: &str) -> &'a Value {
    let Value::Map(m) = v else { panic!("map") };
    &m[k]
}

#[test]
fn lean_membership_and_external_index_admission() -> Result<(), BoxError> {
    let expected: Json = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/wiki-catalogue.json"
    ))?;
    let ids = |key: &str| {
        Value::List(
            expected[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| id(n.as_u64().unwrap() as u8))
                .collect(),
        )
    };
    let cas = MemoryCas::default().into_dyn();
    let pdf = Value::Link(cas.put("fixed bytes".into())?.try_into()?);
    let paper = |title| {
        map([
            ("kind", txt("paper")),
            ("title", txt(title)),
            ("doi", txt("10.5555/test")),
            ("pdf", pdf.clone()),
            ("note", id(4)),
        ])
    };
    let article = map([("kind", txt("article")), ("title", txt("Twin"))]);
    let a = ObjectIndex::empty(cas.clone())?
        .put(object(1), &paper("Twin"))?
        .put(object(3), &article)?
        .put(object(2), &article)?
        .put(object(4), &map([("kind", txt("note"))]))?;
    let a_root = commit(&*cas, &a, vec![])?;
    let b = a.put(object(1), &paper("Moved"))?;
    let b_root = commit(&*cas, &b, vec![a_root])?;
    let a_index = Catalogue::scan(cas.clone(), a_root, LIMITS)?;
    let b_index = Catalogue::scan(cas.clone(), b_root, LIMITS)?;
    let first = a_index.store(&*cas, Kind::Name)?;
    // A different state/commit with only an alias edit is the same extraction source.
    let (aliased, _) = a.attach(DomainId(O256::from_array([7; 32])), object(1))?;
    let with_alias = commit(&*cas, &aliased, vec![a_root])?;
    assert_ne!(with_alias, a_root);
    let other_pin = Catalogue::scan(cas.clone(), with_alias, LIMITS)?;
    for kind in [Kind::Name, Kind::Doi, Kind::Relation] {
        other_pin.verify(&*cas, kind, a_index.store(&*cas, kind)?)?;
    }
    let second = b_index.store(&*cas, Kind::Name)?;
    assert_eq!(
        field(&read(&*cas, first)?, "rows"),
        &map([("Twin", ids("before"))])
    );
    let name = read(&*cas, second)?;
    assert_eq!(
        field(&name, "rows"),
        &map([("Twin", ids("oldAfter")), ("Moved", ids("newAfter"))])
    );
    assert_eq!(
        field(&read(&*cas, b_index.store(&*cas, Kind::Doi)?)?, "rows"),
        &map([(expected["doi"].as_str().unwrap(), id(1))])
    );
    assert_eq!(
        field(&read(&*cas, b_index.store(&*cas, Kind::Relation)?)?, "rows"),
        &Value::List(vec![Value::List(vec![
            id(1),
            id(expected["target"].as_u64().unwrap() as u8)
        ])])
    );
    for s in [&a, &b] {
        assert_eq!(field(&s.get(object(1))?.unwrap(), "pdf"), &pdf);
    }
    b_index.verify(&*cas, Kind::Name, second)?;
    assert!(matches!(
        b_index.verify(&*cas, Kind::Name, first),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        b_index.verify(&*cas, Kind::Doi, second),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        b_index.verify(&MemoryCas::default(), Kind::Name, second),
        Err(Error::Mismatch)
    ));
    let Value::Map(block) = name else {
        unreachable!()
    };
    for (key, replacement) in [
        ("source", None),
        ("extractor", None),
        ("extractor", Some(txt("unknown"))),
        ("rows", Some(Value::Null)),
    ] {
        let mut edited = block.clone();
        if let Some(v) = replacement {
            edited.insert(key.into(), v);
        } else {
            edited.remove(key);
        }
        let forged = Value::Map(edited);
        cas.put(forged.encode()?.into())?;
        assert!(matches!(
            b_index.verify(&*cas, Kind::Name, forged.cid()?),
            Err(Error::Mismatch)
        ));
    }
    let dangling = b.put(object(4), &article)?;
    assert!(matches!(
        Catalogue::scan(cas.clone(), commit(&*cas, &dangling, vec![])?, LIMITS),
        Err(Error::Invalid { .. })
    ));
    Ok(())
}
