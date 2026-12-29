//! Read a Lake trace's input without building its log, outputs or dependency tree.

use std::{fmt, fs, path::Path};

use covalence_lib_serde::serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, MapAccess, SeqAccess, Visitor},
};

use crate::error::Error;

/// Old stubs and malformed traces name no input. File errors still fail the scan.
pub(crate) fn input(path: &Path) -> crate::error::Result<Option<String>> {
    let bytes = fs::read(path).map_err(|source| Error::Io {
        operation: format!("read {}", path.display()),
        source,
    })?;
    Ok(decode(&bytes))
}

fn decode(bytes: &[u8]) -> Option<String> {
    let mut json = serde_json::Deserializer::from_slice(bytes);
    let input = Position::Root.deserialize(&mut json).ok()?;
    json.end().ok()?;
    input
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", field_identifier)]
enum Field {
    #[serde(rename = "depHash")]
    Input,
    #[serde(other)]
    Other,
}

// Only a string directly under the root's depHash is retained. Walk everything
// else with deserialize_any, not IgnoredAny: skipping values would bypass
// serde_json's UTF-8, escape, number range and recursion checks.
enum Position {
    Root,
    Input,
    Other,
}

impl<'de> DeserializeSeed<'de> for Position {
    type Value = Option<String>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Position {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut input = None;
        while let Some(field) = map.next_key::<Field>()? {
            if matches!(self, Self::Root) && matches!(field, Field::Input) {
                // Like serde_json::Value, the last occurrence wins, even a non-string.
                input = map.next_value_seed(Self::Input)?;
            } else {
                map.next_value_seed(Self::Other)?;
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
        let expected = serde_json::from_slice::<serde_json::Value>(bytes)
            .ok()
            .and_then(|trace| trace["depHash"].as_str().map(str::to_owned));
        assert_eq!(
            decode(bytes),
            expected,
            "{}",
            String::from_utf8_lossy(bytes)
        );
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
