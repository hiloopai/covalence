//! Read a Lake trace's input and optional outputs without building its log or dependency tree.

use std::{fmt, fs, path::Path};

use covalence_lib_serde::serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;

use crate::error::Error;

/// Old stubs and malformed traces name no input. File errors still fail the scan.
pub(crate) fn input(path: &Path) -> crate::error::Result<Option<String>> {
    Ok(input_bytes(&read(path)?))
}

/// Extract the input from an already read trace, validating through EOF.
pub(crate) fn input_bytes(bytes: &[u8]) -> Option<String> {
    decode(bytes, None)
}

/// Read the input and its output descriptor together for build recording.
/// Missing outputs, like explicit nulls, supply no artifact or archive.
pub(crate) fn record(path: &Path) -> crate::error::Result<Option<(String, Value)>> {
    let mut outputs = Value::Null;
    Ok(decode(&read(path)?, Some(&mut outputs)).map(|input| (input, outputs)))
}

fn read(path: &Path) -> crate::error::Result<Vec<u8>> {
    fs::read(path).map_err(|source| Error::Io {
        operation: format!("read {}", path.display()),
        source,
    })
}

fn decode(bytes: &[u8], outputs: Option<&mut Value>) -> Option<String> {
    let mut json = serde_json::Deserializer::from_slice(bytes);
    let input = Position::Root(outputs).deserialize(&mut json).ok()?;
    json.end().ok()?;
    input
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", field_identifier)]
enum Field {
    #[serde(rename = "depHash")]
    Input,
    #[serde(rename = "outputs")]
    Outputs,
    #[serde(other)]
    Other,
}

// Select fields only at the root. Walk everything else with deserialize_any,
// not IgnoredAny: skipping values would bypass serde_json's UTF-8, escape,
// number range and recursion checks.
enum Position<'a> {
    Root(Option<&'a mut Value>),
    Input,
    Other,
}

impl<'de> DeserializeSeed<'de> for Position<'_> {
    type Value = Option<String>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Position<'_> {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(mut self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut input = None;
        while let Some(field) = map.next_key::<Field>()? {
            // As in serde_json::Value, the last occurrence of each key wins.
            match (&mut self, field) {
                (Self::Root(_), Field::Input) => input = map.next_value_seed(Self::Input)?,
                (Self::Root(Some(outputs)), Field::Outputs) => **outputs = map.next_value()?,
                _ => {
                    map.next_value_seed(Self::Other)?;
                }
            }
        }
        Ok(input)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
        while seq.next_element_seed(Self::Other)?.is_some() {}
        Ok(None)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(matches!(self, Self::Input).then(|| value.to_owned()))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(bytes: &[u8]) {
        let expected = serde_json::from_slice::<Value>(bytes)
            .ok()
            .and_then(|trace| {
                let input = trace["depHash"].as_str()?;
                Some((input.to_owned(), trace["outputs"].clone()))
            });
        let mut outputs = Value::Null;
        let record = decode(bytes, Some(&mut outputs)).map(|input| (input, outputs));
        assert_eq!(record, expected, "{}", String::from_utf8_lossy(bytes));
        assert_eq!(
            decode(bytes, None),
            expected.map(|(input, _)| input),
            "{}",
            String::from_utf8_lossy(bytes)
        );
    }

    #[test]
    fn recording_keeps_only_the_last_root_outputs() {
        for trace in [
            r#"{"outputs":"a","depHash":"h","log":[{"outputs":"b"}]}"#,
            r#"{"depHash":"h","outputs":{},"outpu\u0074s":"\u0061"}"#,
            r#"{"outputs":"a","depHash":"h","outputs":{"o":["x",2],"m":true,"l":null}}"#,
            r#"{"outputs":{"depHash":"nested"},"depHash":"h","outputs":null}"#,
            r#"{"depHash":"h","outputs":[1e999],"outputs":"a"}"#,
            r#"{"depHash":"h","outputs":"a","inputs":["\ud800"]}"#,
            r#"{"depHash":"h","outputs":"a"}{}"#,
        ] {
            check(trace.as_bytes());
        }
    }

    #[test]
    fn only_the_last_root_input_counts() {
        for trace in [
            "",
            "{}",
            "null",
            r#"[{"depHash":"nested"}]"#,
            r#"{"depHash":"first","depHash":{"depHash":"nested"}}"#,
            r#"{"depHash":null,"dep\u0048ash":"\u0061bc","log":[{"depHash":"nested"}]} "#,
            r#"{"inputs":[true,false,null,-2,1.5e4,0],"depHash":"not hex"}"#,
            r#"{"depHash":"first","depHash":"last"}"#,
            r#"{"depHash":"ok"}{}"#,
        ] {
            check(trace.as_bytes());
        }
    }

    #[test]
    fn invalid_unrelated_fields_still_disqualify_the_trace() {
        for value in ["1e999", r#""\ud800""#, r#""\q""#, "[1,]", "{", "true false"] {
            check(format!(r#"{{"depHash":"ok","log":{value}}}"#).as_bytes());
        }
        check(b"{\"depHash\":\"ok\",\"log\":\"\xff\"}");
        check(b"{\"depHash\":\"ok\",\"\xff\":null}");
        for depth in [126, 127] {
            let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
            check(format!(r#"{{"depHash":"ok","inputs":{nested}}}"#).as_bytes());
        }
    }
}
