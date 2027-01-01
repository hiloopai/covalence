use std::collections::{BTreeMap, BTreeSet};

use covalence_lib_dasl::Value;

use super::{Error, Part, encode_key};

/// A document with literal top-level names and potentially nested values.
pub type Document = BTreeMap<String, Value>;

fn lookup<'a>(doc: &'a Document, path: &str) -> &'a Value {
    let mut names = path.split('.');
    let mut value = doc.get(names.next().unwrap());
    for name in names {
        value = match value {
            Some(Value::Map(map)) => map.get(name),
            _ => None,
        };
    }
    value.unwrap_or(&Value::Null)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Integer(i) => *i != 0,
        Value::Bytes(bytes) => !bytes.is_empty(),
        Value::String(s) => !s.is_empty(),
        Value::List(items) => !items.is_empty(),
        Value::Map(map) => !map.is_empty(),
        Value::Link(_) => true,
    }
}

fn part(value: &Value) -> Result<Part<'_>, Error> {
    match value {
        Value::Null => Ok(Part::Null),
        Value::Bool(b) => Ok((*b).into()),
        Value::Integer(i) => Ok(Part::Integer(*i)),
        Value::String(s) => Ok(Part::Text(s)),
        _ => Err(Error::Invalid {
            message: "expected null, boolean, integer or text",
        }),
    }
}

/// A composite index with conjunctive predicates and optional list expansion.
#[derive(Default, Clone, Debug)]
pub struct ViewIndex<'a> {
    /// Ordered paths to encode, including repeated paths.
    pub fields: &'a [&'a str],
    /// Literal top-level keys that must exist, even if null.
    pub present: &'a [&'a str],
    /// Paths that must exist and be non-null.
    pub non_null: &'a [&'a str],
    /// Paths that must be missing or null.
    pub null: &'a [&'a str],
    /// Paths whose values must be true under Python truth testing.
    pub truthy: &'a [&'a str],
    /// An indexed path to expand once per list element.
    pub each: Option<&'a str>,
}

impl ViewIndex<'_> {
    /// Reject expansion of a path outside the index.
    pub fn validate(&self) -> Result<(), Error> {
        if self.each.is_some_and(|path| !self.fields.contains(&path)) {
            return Err(Error::Invalid {
                message: "each must be in fields",
            });
        }
        Ok(())
    }

    /// Check all predicates, treating failed dotted traversal as null.
    pub fn admits(&self, doc: &Document) -> bool {
        self.present.iter().all(|&k| doc.contains_key(k))
            && self.non_null.iter().all(|k| lookup(doc, k) != &Value::Null)
            && self.null.iter().all(|k| lookup(doc, k) == &Value::Null)
            && self.truthy.iter().all(|k| truthy(lookup(doc, k)))
    }

    /// Encode one query key, requiring an explicit part for every field.
    pub fn encode(&self, key: &[Part<'_>]) -> Result<Vec<u8>, Error> {
        self.validate()?;
        if key.len() != self.fields.len() {
            return Err(Error::Invalid {
                message: "wrong index key length",
            });
        }
        Ok(encode_key(key.iter().copied()))
    }

    /// Emit encoded keys in list order, preserving duplicates.
    pub fn values(&self, doc: &Document) -> Result<Vec<Vec<u8>>, Error> {
        self.validate()?;
        if !self.admits(doc) {
            return Ok(vec![]);
        }
        let items = match self.each {
            None => &[Value::Null][..],
            Some(path) => match lookup(doc, path) {
                Value::List(items) => items.as_slice(),
                _ => {
                    return Err(Error::Invalid {
                        message: "each requires a list",
                    });
                }
            },
        };
        items
            .iter()
            .map(|item| {
                let mut key = Vec::new();
                for &path in self.fields {
                    let value = if Some(path) == self.each {
                        item
                    } else {
                        lookup(doc, path)
                    };
                    part(value)?.append_to(&mut key);
                }
                Ok(key)
            })
            .collect()
    }
}

/// A projection contract for a nonempty set of topics.
///
/// Call [`Self::validate`] when declaring a view. Projection and indexing
/// are separate so a stored document can be checked directly.
#[derive(Default, Debug)]
pub struct ViewDefinition<'a> {
    /// Stable application identifier.
    pub id: &'a str,
    /// Input topics in declaration order.
    pub topics: &'a [&'a str],
    /// Secondary indexes by name.
    pub indexes: BTreeMap<&'a str, ViewIndex<'a>>,
    /// Required non-null top-level fields before projection.
    pub present: Option<&'a [&'a str]>,
    /// Top-level fields to retain, or all fields if empty or absent.
    pub select: Option<&'a [&'a str]>,
    /// Optional text configuration included in the checkpoint identity.
    pub text: Option<Value>,
    /// Version of the application reducer.
    pub reducer: i64,
}

fn strings(fields: &[&str]) -> Value {
    Value::List(fields.iter().map(|&s| Value::String(s.into())).collect())
}

impl ViewDefinition<'_> {
    /// Check topics, expansion paths and coverage of index and predicate roots.
    pub fn validate(&self) -> Result<(), Error> {
        if self.topics.is_empty() {
            return Err(Error::Invalid {
                message: "topics must be nonempty",
            });
        }
        for index in self.indexes.values() {
            index.validate()?;
            if let Some(select) = self.select.filter(|fields| !fields.is_empty()) {
                for &path in [
                    index.fields,
                    index.present,
                    index.non_null,
                    index.null,
                    index.truthy,
                ]
                .into_iter()
                .flatten()
                {
                    if !select.contains(&path.split('.').next().unwrap()) {
                        return Err(Error::Invalid {
                            message: "select omits an indexed or predicate root",
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Return the checkpoint name, excluding index predicates and expansion.
    pub fn name(&self) -> Result<String, Error> {
        self.validate()?;
        let indexes = self
            .indexes
            .iter()
            .map(|(&name, index)| (name.into(), strings(index.fields)))
            .collect();
        let mut contract = Document::from([
            ("id".into(), Value::String(self.id.into())),
            ("topics".into(), strings(self.topics)),
            ("indexes".into(), Value::Map(indexes)),
            ("present".into(), self.present.map_or(Value::Null, strings)),
            ("select".into(), self.select.map_or(Value::Null, strings)),
            ("reducer".into(), Value::Integer(self.reducer)),
        ]);
        if let Some(text) = &self.text {
            contract.insert("text".into(), text.clone());
        }
        let cid = Value::Map(contract).cid()?;
        Ok(format!(
            "{}@{}",
            self.id,
            data_encoding::HEXLOWER.encode(&cid.digest()[..6])
        ))
    }

    /// Filter on literal fields before selecting the retained document.
    pub fn project(&self, doc: Option<&Document>) -> Option<Document> {
        let doc = doc?;
        if self
            .present
            .unwrap_or_default()
            .iter()
            .any(|&k| matches!(doc.get(k), None | Some(Value::Null)))
        {
            return None;
        }
        let Some(select) = self.select.filter(|fields| !fields.is_empty()) else {
            return Some(doc.clone());
        };
        Some(
            select
                .iter()
                .filter_map(|&k| doc.get(k).map(|v| (k.into(), v.clone())))
                .collect(),
        )
    }

    /// Return the unique index names and encoded keys for a projected document.
    pub fn entries(&self, doc: Option<&Document>) -> Result<BTreeSet<(String, Vec<u8>)>, Error> {
        self.validate()?;
        let mut entries = BTreeSet::new();
        if let Some(doc) = doc {
            for (&name, index) in &self.indexes {
                entries.extend(index.values(doc)?.into_iter().map(|key| (name.into(), key)));
            }
        }
        Ok(entries)
    }

    /// Check whether the named index emits this exact key for the document.
    pub fn verify_entry(&self, index: &str, value: &[u8], doc: &Document) -> Result<bool, Error> {
        self.validate()?;
        let Some(index) = self.indexes.get(index) else {
            return Ok(false);
        };
        Ok(index.values(doc)?.iter().any(|key| key == value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Value::{Bool, Integer, List, Map, Null, String as Text};

    #[test]
    fn literal_membership_and_dotted_predicates() {
        let index = ViewIndex {
            fields: &["missing", "meta.rank", "meta.title"],
            present: &["meta.title"],
            non_null: &["meta.rank"],
            null: &["scalar.x", "absent"],
            truthy: &["meta.title"],
            ..Default::default()
        };
        let mut doc = Document::from([
            (
                "meta".into(),
                Map(Document::from([
                    ("rank".into(), Integer(-1)),
                    ("title".into(), Text("é".into())),
                ])),
            ),
            ("scalar".into(), Integer(1)),
        ]);
        assert!(!index.admits(&doc));
        doc.insert("meta.title".into(), Null);
        assert!(index.admits(&doc));
        assert_eq!(
            index.values(&doc).unwrap(),
            [data_encoding::HEXLOWER
                .decode(b"00027fffffffffffffff03c3a90000")
                .unwrap()]
        );
        for (key, value) in [
            ("meta", Null),
            ("meta", Map(Document::from([("title".into(), Bool(true))]))),
            (
                "meta",
                Map(Document::from([
                    ("rank".into(), Integer(0)),
                    ("title".into(), List(vec![])),
                ])),
            ),
            ("scalar", Map(Document::from([("x".into(), Bool(false))]))),
        ] {
            let mut rejected = doc.clone();
            rejected.insert(key.into(), value);
            assert!(index.values(&rejected).unwrap().is_empty());
        }
    }

    fn cards() -> ViewDefinition<'static> {
        let tags = ViewIndex {
            fields: &["tags", "meta.rank", "tags"],
            each: Some("tags"),
            ..Default::default()
        };
        ViewDefinition {
            id: "cards",
            topics: &["post"],
            indexes: BTreeMap::from([("tags", tags)]),
            ..Default::default()
        }
    }

    #[test]
    fn projection_expands_repeated_fields_and_deduplicates_only_postings() {
        let view = ViewDefinition {
            present: Some(&["ok"]),
            select: Some(&["meta", "tags", "optional"]),
            ..cards()
        };
        let mut doc = Document::from([(
            "tags".into(),
            List(vec![Text("a".into()), Null, Text("a".into())]),
        )]);
        assert_eq!(view.project(None), None);
        assert_eq!(view.project(Some(&doc)), None);
        doc.insert("ok".into(), Null);
        assert_eq!(view.project(Some(&doc)), None);
        doc.insert("ok".into(), Bool(false));
        let projected = view.project(Some(&doc)).unwrap();
        assert_eq!(projected.len(), 1);
        let index = &view.indexes["tags"];
        let a = b"\x03a\0\0\0\x03a\0\0".to_vec();
        let nulls = vec![0; 3];
        assert!(index.encode(&[Part::Text("a"); 2]).is_err());
        assert_eq!(
            index
                .encode(&[Part::Text("a"), Part::Null, Part::Text("a")])
                .unwrap(),
            a
        );
        assert!(index.values(&Document::new()).is_err());
        assert_eq!(
            index.values(&projected).unwrap(),
            [a.clone(), nulls.clone(), a.clone()]
        );
        assert!(view.entries(None).unwrap().is_empty());
        assert_eq!(
            view.entries(Some(&projected)).unwrap(),
            BTreeSet::from([("tags".into(), a.clone()), ("tags".into(), nulls)])
        );
        assert!(view.verify_entry("tags", &a, &projected).unwrap());
        assert!(!view.verify_entry("unknown", &a, &projected).unwrap());
        assert!(!view.verify_entry("tags", &a[1..], &projected).unwrap());
    }

    #[test]
    fn checkpoint_fields_and_validation() {
        let mut view = cards();
        assert_eq!(view.name().unwrap(), "cards@74bd703bcf33");
        view.text = Some(strings(&["body"]));
        assert_eq!(view.name().unwrap(), "cards@968639e82cd5");
        let tags = view.indexes.get_mut("tags").unwrap();
        tags.each = None;
        tags.truthy = &["enabled.x"];
        assert_eq!(view.name().unwrap(), "cards@968639e82cd5");
        view.select = Some(&["tags", "meta"]);
        assert!(view.validate().is_err());
        view.select = Some(&["tags", "meta", "enabled"]);
        view.validate().unwrap();
        view.indexes.get_mut("tags").unwrap().each = Some("missing");
        assert!(view.validate().is_err());
        assert!(ViewDefinition::default().validate().is_err());
    }
}
