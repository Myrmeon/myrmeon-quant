//! Non-executable observations. Field keys bind their type before first delivery.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_FIELDS: usize = 64;
pub const MAX_BYTES: usize = 65536;

pub fn kind(key: &str) -> Option<&str> {
    let (ty, name) = key.strip_prefix("custom.")?.split_once('.')?;
    if name.is_empty()
        || name.len() > 48
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    matches!(
        ty,
        "decimal" | "integer" | "boolean" | "timestamp_ns" | "string" | "decimal_array" | "json"
    )
    .then_some(ty)
}

fn error(detail: &str) -> EconError {
    EconError::InvalidInput(format!("CUSTOM: {detail}"))
}

pub fn schema(fields: &[String]) -> Result<String> {
    let mut names = BTreeSet::new();
    if fields.is_empty() || fields.len() > MAX_FIELDS {
        return Err(error("expected 1..64 fields"));
    }
    for key in fields {
        if kind(key).is_none() || !names.insert(key.rsplit('.').next().unwrap()) {
            return Err(error(&format!("unknown or repeated field {key}")));
        }
    }
    let mut sorted = fields.to_vec();
    sorted.sort();
    Ok(format!(
        "custom/1/{}",
        Digest::of_json(&Json::array(sorted.into_iter().map(Json::str).collect())).hex()
    ))
}

pub fn check_binding(b: &SourceBinding) -> Result<()> {
    if b.venue.as_str() != "custom"
        || b.required_depth != 0
        || b.freshness_ns < 0
        || b.schema_version != schema(&b.required_fields)?
    {
        return Err(error("invalid read-only schema, depth, freshness or venue"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fields {
    raw: Json,
    scalars: BTreeMap<String, i128>,
}

impl Fields {
    pub fn parse(raw: &Json) -> Result<Self> {
        let Json::Object(rows) = raw else {
            return Err(error("expected a field object"));
        };
        if rows.len() > MAX_FIELDS || raw.canonical_string().len() > MAX_BYTES {
            return Err(error("payload capacity exceeded"));
        }
        schema(&rows.keys().cloned().collect::<Vec<_>>())?;
        let mut scalars = BTreeMap::new();
        for (key, value) in rows {
            let invalid = || error(&format!("invalid value at {key}"));
            let n = match (kind(key), value) {
                (Some("decimal"), Json::Str(v)) => {
                    Cash::parse(v).map_err(|_| invalid())?.raw() as i128
                }
                (Some("integer"), Json::Int(v)) => i128::from(*v) * 100_000_000,
                (Some("boolean"), Json::Bool(v)) => {
                    if *v {
                        100_000_000
                    } else {
                        0
                    }
                }
                (Some("timestamp_ns"), Json::Int(v)) if *v >= 0 => continue,
                (Some("string"), Json::Str(s)) if s.len() <= 4096 => continue,
                (Some("decimal_array"), Json::Array(a)) if a.len() <= 1024 => {
                    for v in a {
                        Cash::parse(v.as_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
                    }
                    continue;
                }
                (Some("json"), _) => continue,
                _ => return Err(invalid()),
            };
            scalars.insert(key.clone(), n);
        }
        Ok(Self {
            raw: raw.clone(),
            scalars,
        })
    }
    pub fn json(&self) -> &Json {
        &self.raw
    }
    pub fn scalar(&self, key: &str) -> Option<i128> {
        self.scalars.get(key).copied()
    }
    pub fn matches(&self, b: &SourceBinding) -> bool {
        matches!(&self.raw,Json::Object(m) if m.len()==b.required_fields.len() && b.required_fields.iter().all(|k|m.contains_key(k)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn custom_exact_types_and_limits() {
        let values = Json::parse(r#"{"custom.decimal.d":"-0.00000001","custom.integer.i":-2,"custom.boolean.b":false,"custom.json.meta":{"v":1},"custom.string.s":"ok","custom.timestamp_ns.t":42,"custom.decimal_array.a":["1.2"]}"#).unwrap();
        let fields = Fields::parse(&values).unwrap();
        assert_eq!(fields.scalar("custom.decimal.d"), Some(-1));
        assert_eq!(fields.scalar("custom.boolean.b"), Some(0));
        assert_eq!(fields.scalar("custom.integer.i"), Some(-200000000));
        assert_eq!(fields.scalar("custom.timestamp_ns.t"), None);
        assert_eq!(fields.json(), &values);
        for bad in [
            r#"{"custom.decimal.d":"1.000000001"}"#,
            r#"{"custom.integer.i":"3"}"#,
            r#"{"custom.boolean.b":1}"#,
            r#"{"custom.decimal.a":"0","custom.integer.a":0}"#,
            r#"{"custom.string.a":null}"#,
            r#"{"custom.decimal_array.a":[1]}"#,
            r#"{"best_bid":1}"#,
        ] {
            assert!(Fields::parse(&Json::parse(bad).unwrap()).is_err(), "{bad}");
        }
        assert!(
            Fields::parse(&Json::object().set("custom.string.x", Json::str("a".repeat(4097))))
                .is_err()
        );
    }
}
