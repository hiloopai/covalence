//! Read ahead from a publisher's output report. Only Lake's first matching
//! miss triggers the batch, after seeds and maps have filled what they can.
//! The report suggests input hashes, never records, routing or file names.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

use covalence_kv_trait::Kv;
use covalence_lib_serde::serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, Visitor},
};

use super::{Pool, Reported, key_parts, note, serve, validate_key};
use crate::{
    error::{Error, IoResult, Result},
    storage,
};

const REPORT: &str = "COVALENCE_LAKE_PREFETCH_OUTPUTS";
const LIMIT: u64 = 32 * 1024 * 1024;
// One 2 MiB range per output, no per-file helpers or parallel parts.
pub(crate) const WORKERS: usize = 128;

/// Share the same range budget between snapshot and report prefetch.
pub(crate) fn bucket() -> Result<Arc<dyn Kv>> {
    Ok(Arc::new(
        storage::s3()?
            .concurrency(1)
            .part_size(2 * 1024 * 1024)
            .max_idle_connections(WORKERS),
    ))
}

// The report can hold hundreds of thousands of rows. Borrow package names
// and keep just the validated, fixed-width hashes, not the rows or keys.
type Hints<'a> = BTreeMap<&'a str, Vec<[u8; 16]>>;

struct Report<'a>(&'a str);
struct Outputs<'a>(&'a str);

impl<'de> Visitor<'de> for Report<'_> {
    type Value = Hints<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an outputs report")
    }

    fn visit_map<M: de::MapAccess<'de>>(
        self,
        mut map: M,
    ) -> std::result::Result<Self::Value, M::Error> {
        #[derive(Deserialize)]
        #[serde(
            crate = "covalence_lib_serde::serde",
            field_identifier,
            rename_all = "lowercase"
        )]
        enum Field {
            Outputs,
            #[serde(other)]
            Other,
        }
        let mut outputs = None;
        while let Some(field) = map.next_key::<Field>()? {
            if matches!(field, Field::Outputs) {
                if outputs.is_some() {
                    return Err(de::Error::duplicate_field("outputs"));
                }
                outputs = Some(map.next_value_seed(Outputs(self.0))?);
            } else {
                map.next_value::<de::IgnoredAny>()?;
            }
        }
        outputs.ok_or_else(|| de::Error::missing_field("outputs"))
    }

    // Preserve the sequence representation accepted by the derived decoder.
    fn visit_seq<S: de::SeqAccess<'de>>(
        self,
        mut seq: S,
    ) -> std::result::Result<Self::Value, S::Error> {
        seq.next_element_seed(Outputs(self.0))?
            .ok_or_else(|| de::Error::missing_field("outputs"))
    }
}

impl<'de> DeserializeSeed<'de> for Outputs<'_> {
    type Value = Hints<'de>;

    fn deserialize<D: Deserializer<'de>>(
        self,
        reader: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        reader.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Outputs<'_> {
    type Value = Hints<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an array of reported outputs")
    }

    fn visit_seq<S: de::SeqAccess<'de>>(
        self,
        mut rows: S,
    ) -> std::result::Result<Self::Value, S::Error> {
        let scope = self.0;
        let mut packages = Hints::new();
        let mut expected = String::new();
        while let Some(output) = rows.next_element::<Reported<'_>>()? {
            if !matches!(output.outcome, "created" | "held" | "conflict")
                || output.package.contains('/')
                || validate_key(scope, output.package, output.input).is_err()
            {
                continue;
            }
            expected.clear();
            expected.extend(key_parts(scope, output.package, output.input));
            if expected == output.key {
                let hash = output
                    .input
                    .as_bytes()
                    .try_into()
                    .expect("validated input hash");
                packages.entry(output.package).or_default().push(hash);
            }
        }
        Ok(packages)
    }
}

pub(super) struct Plan {
    scope: String,
    packages: BTreeMap<String, Vec<[u8; 16]>>,
    // At most one batch across all concurrent Lake lookups.
    placed: OnceLock<(String, BTreeSet<String>)>,
}

impl Plan {
    pub(super) fn configured(scope: &str) -> Option<Self> {
        let path = std::env::var_os(REPORT)?;
        match Self::load(scope, Path::new(&path)) {
            Ok(plan) => Some(plan),
            Err(error) => {
                eprintln!("Lake cache: ignoring {REPORT}: {error}");
                None
            }
        }
    }

    fn load(scope: &str, path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        fs::File::open(path)
            .operation("open outputs report")?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .operation("read outputs report")?;
        if bytes.len() as u64 > LIMIT {
            return Err(crate::error::invalid("outputs report exceeds 32 MiB"));
        }
        let mut reader = serde_json::Deserializer::from_slice(&bytes);
        let packages = reader
            .deserialize_struct("Report", &["outputs"], Report(scope))
            .and_then(|hints| reader.end().map(|()| hints))
            .map_err(|source| Error::Json {
                operation: "read outputs report".into(),
                source,
            })?;
        Ok(Self {
            scope: scope.into(),
            packages: packages
                .into_iter()
                .map(|(name, mut inputs)| {
                    inputs.sort_unstable();
                    inputs.dedup();
                    inputs.shrink_to_fit();
                    (name.to_owned(), inputs)
                })
                .collect(),
            placed: OnceLock::new(),
        })
    }

    pub(super) fn hit(
        &self,
        scope: &str,
        package: &str,
        input: &str,
        folder: &Path,
        artifacts: &Path,
        served: &Path,
    ) -> bool {
        let Some(inputs) = self.packages.get(package) else {
            return false;
        };
        let Ok(hash) = <&[u8; 16]>::try_from(input.as_bytes()) else {
            return false;
        };
        if scope != self.scope || inputs.binary_search(hash).is_err() {
            return false;
        }
        let (selected, placed) = self.placed.get_or_init(|| {
            let started = Instant::now();
            // A failed lookup stops new speculative work. Keep successes
            // even then: callers already waiting for them need not refetch.
            let placed = Mutex::new(BTreeSet::new());
            if let Err(error) = self.fill(package, inputs, folder, artifacts, served, &placed) {
                eprintln!("Lake cache: stopped output prefetch: {error}");
            }
            let placed = placed.into_inner().unwrap_or_else(|e| e.into_inner());
            println!(
                "Lake cache: prefetched {} outputs by input hash for {package} in {:.1} s",
                placed.len(),
                started.elapsed().as_secs_f64()
            );
            (package.to_owned(), placed)
        });
        package == selected
            && placed.contains(input)
            && folder.join(format!("{input}.json")).is_file()
    }

    fn fill(
        &self,
        package: &str,
        inputs: &[[u8; 16]],
        folder: &Path,
        artifacts: &Path,
        served: &Path,
        placed: &Mutex<BTreeSet<String>>,
    ) -> Result<()> {
        let kv = bucket()?;
        storage::parallel_with(WORKERS, inputs, |_, hash| {
            let input = str::from_utf8(hash).expect("validated input hash");
            let path = folder.join(format!("{input}.json"));
            if !path.try_exists().operation("check output")?
                && serve(
                    Pool::Prefetch(&kv),
                    &self.scope,
                    package,
                    input,
                    &path,
                    artifacts,
                )?
            {
                note(served, package, input)?;
                placed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(input.to_owned());
            }
            Ok(())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::encode;
    use crate::outputs::key;
    use covalence_kv_memory::MemoryKv;
    use serde_json::json;

    #[test]
    fn only_complete_inputs_for_the_current_scope_are_hints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outputs.json");
        let row = |scope: &str, package: &str, input: &str, outcome: &str| {
            json!({
                "input": input, "package": package, "outcome": outcome,
                "key": format!("lake/{scope}/out/{package}/{input}.json"),
            })
        };
        let input = "0123456789abcdef";
        let other = "0000000000000000";
        let mut forged = row("scope", "demo", input, "created");
        forged["input"] = json!(other);
        fs::write(
            &path,
            encode(&json!({"outputs": [
                row("scope", "demo", input, "conflict"), row("scope", "demo", input, "held"),
                row("scope", "demo", other, "incomplete"), row("scope", "demo", other, "unknown"),
                row("old", "demo", other, "created"), row("scope", "demo", "../bad", "created"),
                row("scope", "a/b", input, "held"), forged
            ]}))
            .unwrap(),
        )
        .unwrap();
        let plan = Plan::load("scope", &path).unwrap();
        assert_eq!(
            plan.packages,
            BTreeMap::from([("demo".to_owned(), vec![*b"0123456789abcdef"])])
        );
        fs::write(&path, "{").unwrap();
        assert!(Plan::load("scope", &path).is_err());
    }

    #[test]
    fn prefetch_accepts_escaped_keys_but_checks_the_whole_report() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outputs.json");
        let row = r#"{"package":"demo","input":"0123456789abcdef","key":"lake\/scope\/out\/demo\/0123456789abcdef.json","outcome":"held"}"#;
        fs::write(&path, format!(r#"{{"outputs":[{row},{row}]}}"#)).unwrap();
        let plan = Plan::load("scope", &path).unwrap();
        assert_eq!(plan.packages["demo"], vec![*b"0123456789abcdef"]);
        for bad in [
            "{}".to_owned(),
            format!(r#"{{"outputs":[{row}],"outputs":[]}}"#),
            format!(r#"[[{row}],[]]"#),
            format!(r#"{{"outputs":[{row},{{}}]}}"#),
            format!(r#"{{"outputs":[{row}]}}!"#),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(Plan::load("scope", &path).is_err());
        }
    }

    #[test]
    fn hints_keep_exact_hashes_in_package_order_in_both_report_forms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outputs.json");
        let row = |package: &str, input: &str| {
            json!({
                "package": package, "input": input, "outcome": "held",
                "key": format!("lake/scope/out/{package}/{input}.json"),
            })
        };
        let low = "0000000000000001";
        let high = "ffffffffffffffff";
        let rows = json!([
            row("demo", high),
            row("other", high),
            row("demo", low),
            row("demo", high),
            row("demo", "FFFFFFFFFFFFFFFF"),
            row("demo", "00000000000000010")
        ]);
        for report in [json!({"extra": [{}], "outputs": rows}), json!([rows])] {
            fs::write(&path, encode(&report).unwrap()).unwrap();
            let plan = Plan::load("scope", &path).unwrap();
            assert_eq!(
                plan.packages["demo"],
                [*b"0000000000000001", *b"ffffffffffffffff"]
            );
            assert_eq!(plan.packages["other"], [*b"ffffffffffffffff"]);
            for miss in [
                "00000000000000010",
                "000000000000000",
                "FFFFFFFFFFFFFFFF",
                "0000000000000002",
            ] {
                assert!(!plan.hit("scope", "demo", miss, dir.path(), dir.path(), dir.path()));
            }
            assert!(plan.placed.get().is_none());
        }
    }

    #[test]
    fn prefetch_leaves_archives_and_full_ranges_for_demand_and_never_replaces_a_record() {
        let kv = MemoryKv::default().into_dyn();
        let input = "0123456789abcdef";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outputs.json");
        let read = |bytes: Vec<u8>| {
            kv.put(
                key("scope", "demo", input).unwrap().as_bytes(),
                bytes.into(),
            )
            .unwrap();
            serve(
                Pool::Prefetch(&kv),
                "scope",
                "demo",
                input,
                &path,
                dir.path(),
            )
            .unwrap()
        };
        let archive = "0123456789abcdef.ltar";
        assert!(!read(
            encode(&json!({"record": {"data": archive}, "artifacts": { (archive): "invalid" }}))
                .unwrap()
        ));
        let record = json!({"data": [], "log": ["original"]});
        let entry = encode(&json!({"record": record, "artifacts": {}})).unwrap();
        let mut large = entry.clone();
        large.resize(64 * 1024, b' ');
        large.push(b'x');
        assert!(!read(large));
        assert!(!path.exists());
        fs::write(&path, b"concurrent writer").unwrap();
        assert!(!read(entry.clone()));
        assert_eq!(fs::read(&path).unwrap(), b"concurrent writer");
        fs::remove_file(&path).unwrap();
        assert!(read(entry));
        assert_eq!(fs::read(&path).unwrap(), encode(&record).unwrap());
    }
}
