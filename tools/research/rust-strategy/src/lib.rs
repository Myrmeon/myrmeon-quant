//! Local strategy protocol. No engine dependency or account transport.
use std::{
    collections::BTreeMap,
    io::{self, BufRead, Read, Write},
};

pub type Outputs = BTreeMap<String, Option<String>>;
pub type Error = Box<dyn std::error::Error>;

// An explicit JSON null is a decision. A missing event belongs to v1 only.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    schema: String,
    pub name: String,
    pub version: u64,
    pub source_sha256: String,
    pub id: String,
    pub time_ns: String,
    pub inputs: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "present")]
    event: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present")]
    state: Option<String>,
}

impl Step {
    /// A single report. On decisions (including legacy v1) this returns None.
    pub fn event(&self) -> Option<&serde_json::Value> {
        self.event.as_ref().filter(|v| !v.is_null())
    }

    /// Exact fixed-point value, scaled by 10^8.
    pub fn raw(&self, key: &str) -> Result<i128, Error> {
        let text = self.inputs.get(key).ok_or("missing input")?;
        let unsigned = text.strip_prefix('-').unwrap_or(text);
        let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
        if whole.is_empty()
            || fraction.len() > 8
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err("invalid decimal".into());
        }
        Ok(format!(
            "{}{}{:0<8}",
            if text.starts_with('-') { "-" } else { "" },
            whole,
            fraction
        )
        .parse()?)
    }

    /// For contracts using the with_economic_events registers.
    pub fn changed(&self, key: &str) -> Result<bool, Error> {
        Ok(self.raw("previous_initialized")? != 0
            && self.raw(key)? != self.raw(&format!("previous_{key}"))?)
    }
}

pub fn intent(code: u16, amount: &str, price: &str) -> Outputs {
    [
        ("intent".into(), Some(code.to_string())),
        ("amount".into(), Some(amount.into())),
        ("price".into(), Some(price.into())),
    ]
    .into()
}

pub fn serve(
    name: &str,
    version: u64,
    mut decide: impl FnMut(&Step) -> Result<Outputs, Error>,
) -> Result<(), Error> {
    serve_stateful(name, version, |step, state| {
        if state.is_some() {
            return Err("use serve_stateful for events".into());
        }
        decide(step)
    })
}

/// v2 hands the callback its last committed UTF-8 state, initially empty.
/// For a report, update the state and return empty outputs. On v1 state is None.
pub fn serve_stateful(
    name: &str,
    version: u64,
    mut decide: impl FnMut(&Step, Option<&mut String>) -> Result<Outputs, Error>,
) -> Result<(), Error> {
    let mut reader = io::stdin().lock();
    let mut writer = io::stdout().lock();
    let mut digest = None;
    let mut protocol = None;
    loop {
        let mut line = Vec::new();
        if reader.by_ref().take(16385).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.len() > 16384 || line.last() != Some(&b'\n') {
            return Err("invalid frame".into());
        }
        let mut step: Step = serde_json::from_slice(&line)?;
        match (step.schema.as_str(), &step.event, &step.state) {
            ("myrmeon-strategy-step/1", None, None) => (),
            ("myrmeon-strategy-step/2", Some(event), Some(state))
                if state.len() <= 4096
                    && (event.is_null()
                        || event
                            .get("kind")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.is_empty())) =>
            {
                ()
            }
            _ => return Err("invalid callback protocol".into()),
        }
        if protocol.get_or_insert_with(|| step.schema.clone()) != &step.schema
            || step.name != name
            || step.version != version
            || [&step.id, &step.source_sha256]
                .iter()
                .any(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
            || digest.get_or_insert_with(|| step.source_sha256.clone()) != &step.source_sha256
        {
            return Err("unexpected strategy identity".into());
        }
        step.time_ns.parse::<i64>()?;
        let mut state = step.state.take();
        let outputs = decide(&step, state.as_mut())?;
        if step.event().is_some() && !outputs.is_empty() {
            return Err("order events cannot issue outputs".into());
        }
        let mut message = serde_json::json!({"id":step.id,"outputs":outputs});
        if let Some(state) = state {
            if state.len() > 4096 {
                return Err("strategy state too large".into());
            }
            message["state"] = state.into();
        }
        let reply = serde_json::to_vec(&message)?;
        if reply.len() >= 16384 {
            return Err("response too large".into());
        }
        writer.write_all(&reply)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
}
