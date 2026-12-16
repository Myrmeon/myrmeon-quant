//! Strategy callbacks choose named values once per decision, never orders or receipts.
//! State flows through normal STATE/SET_STATE registers and native checkpoints.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

pub type Inputs = BTreeMap<String, i128>;
pub type Outputs = BTreeMap<String, Option<i128>>;
pub type External = fn(&Spec, &Inputs, i64, Digest) -> Result<Outputs>;
pub struct Definition {
    pub name: &'static str,
    pub version: i64,
    pub source: &'static [u8],
    pub inputs: &'static [&'static str],
    pub outputs: &'static [&'static str],
    pub on_event: fn(&Inputs, i64) -> Result<Outputs>,
}

pub mod inventory_target;
static REGISTRY: &[Definition] = &[inventory_target::DEFINITION];

pub fn catalog() -> Json {
    let list = |x: &[&str]| Json::array(x.iter().map(|v| Json::str(*v)).collect());
    Json::array(
        REGISTRY
            .iter()
            .map(|d| {
                Json::object()
                    .set("name", Json::str(d.name))
                    .set("version", Json::int(d.version))
                    .set("source_sha256", Json::str(Digest::of(d.source).hex()))
                    .set("inputs", list(d.inputs))
                    .set("outputs", list(d.outputs))
            })
            .collect(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub name: String,
    pub version: i64,
    pub digest: Digest,
    pub inputs: BTreeMap<String, Operand>,
    pub outputs: BTreeSet<String>,
    index: Option<usize>,
    pub rust_process: bool,
    pub events: bool,
}
fn invalid() -> EconError {
    EconError::Unsupported("invalid custom strategy name, version, digest, inputs or outputs")
}
fn valid_key(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
impl Spec {
    pub fn external(&self) -> bool {
        self.index.is_none()
    }
    pub(super) fn parse(v: &Json) -> Result<Self> {
        v.config_fields(
            "CUSTOM_STRATEGY",
            &[
                "kind",
                "name",
                "version",
                "source_sha256",
                "language",
                "inputs",
                "outputs",
                "events",
            ],
        )?;
        let name = v.str_field("name")?;
        let version = v.int_field("version")?;
        let digest = Digest::parse_hex(v.str_field("source_sha256")?)?;
        let args = v
            .get("inputs")
            .and_then(Json::as_object)
            .ok_or_else(invalid)?;
        let raw = v
            .get("outputs")
            .and_then(Json::as_array)
            .ok_or_else(invalid)?;
        if !valid_key(name)
            || version < 1
            || digest == Digest::ZERO
            || args.len() > 64
            || raw.is_empty()
            || raw.len() > 32
        {
            return Err(invalid());
        }
        let mut inputs = BTreeMap::new();
        for (key, operand) in args {
            if !valid_key(key) || uses_output(operand) {
                return Err(invalid());
            }
            inputs.insert(key.clone(), Operand::from_json(operand)?);
        }
        let mut outputs = BTreeSet::new();
        for key in raw {
            let key = key.as_str().ok_or_else(invalid)?;
            if !valid_key(key) || !outputs.insert(key.to_owned()) {
                return Err(invalid());
            }
        }
        let index = match v.str_field("language")? {
            "PYTHON" | "RUST_PROCESS" => None,
            "RUST" => {
                let mut entries = REGISTRY
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| d.name == name && d.version == version);
                let (i, d) = entries.next().ok_or_else(invalid)?;
                if entries.next().is_some()
                    || digest != Digest::of(d.source)
                    || d.inputs.len() != inputs.len()
                    || d.inputs.iter().any(|k| !inputs.contains_key(*k))
                    || d.outputs.len() != outputs.len()
                    || d.outputs.iter().any(|k| !outputs.contains(*k))
                {
                    return Err(invalid());
                }
                Some(i)
            }
            _ => return Err(invalid()),
        };
        let events = match v.get("events") {
            None => false,
            Some(Json::Bool(true)) if index.is_none() => true,
            _ => return Err(invalid()),
        };
        Ok(Self {
            events,
            name: name.into(),
            version,
            digest,
            inputs,
            outputs,
            index,
            rust_process: v.str_field("language")? == "RUST_PROCESS",
        })
    }
    pub(super) fn json(&self) -> Json {
        let base = Json::object();
        (if self.events { base.set("events", Json::Bool(true)) } else { base })
            .set("kind", Json::str("CUSTOM_STRATEGY"))
            .set("name", Json::str(&self.name))
            .set("version", Json::int(self.version))
            .set(
                "language",
                Json::str(if self.rust_process {
                    "RUST_PROCESS"
                } else if self.external() {
                    "PYTHON"
                } else {
                    "RUST"
                }),
            )
            .set("source_sha256", Json::str(self.digest.hex()))
            .set(
                "inputs",
                Json::Object(
                    self.inputs
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_json()))
                        .collect(),
                ),
            )
            .set(
                "outputs",
                Json::array(self.outputs.iter().map(Json::str).collect()),
            )
    }
    pub(super) fn invoke(
        &self,
        resolve: impl Fn(&Operand) -> Result<Option<i128>>,
        time: i64,
        trigger: &TriggerKey,
        host: Option<External>,
    ) -> Result<Outputs> {
        let mut args = Inputs::new();
        for (key, value) in &self.inputs {
            let Some(v) = resolve(value)? else {
                return Ok(Outputs::new());
            };
            args.insert(key.clone(), v);
        }
        let result = match self.index {
            Some(i) => std::panic::catch_unwind(|| (REGISTRY[i].on_event)(&args, time))
                .map_err(|_| EconError::Unsupported("custom Rust strategy panicked"))??,
            None => host.ok_or(EconError::Unsupported(
                "External strategy requires an explicit callback driver",
            ))?(self, &args, time, trigger.digest())?,
        };
        if !result.keys().eq(self.outputs.iter()) {
            return Err(invalid());
        }
        Ok(result)
    }
}
fn uses_output(value: &Json) -> bool {
    match value {
        Json::Object(items) => {
            value.get("kind").and_then(Json::as_str) == Some("STRATEGY_OUTPUT")
                || items.values().any(uses_output)
        }
        Json::Array(items) => items.iter().any(uses_output),
        _ => false,
    }
}
impl Program {
    pub fn custom(&self) -> Option<&Spec> {
        self.rules.first().and_then(|r| match &r.action {
            RuleAction::Custom(spec) => Some(spec),
            _ => None,
        })
    }
    pub fn requires_external_strategy(&self) -> bool {
        self.custom().is_some_and(Spec::external)
    }
}
