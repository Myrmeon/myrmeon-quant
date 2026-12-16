//! Statically linked, versioned scalar functions for the component plan.
//! Code is reviewed at build time. No dynamic library, source path or executable
//! is accepted from a program. These functions are trusted native code, not a sandbox.
use super::*;
pub const MAX_INPUTS: usize = 16;

pub struct Definition {
    pub name: &'static str,
    pub version: u32,
    pub parameters: &'static [&'static str],
    pub source: &'static [u8],
    pub evaluate: fn(&[i128]) -> Option<i128>,
}

pub mod relative_change;
static REGISTRY: &[Definition] = &[relative_change::DEFINITION];

impl Definition {
    fn digest(&self) -> Digest {
        Digest::of(self.source)
    }

    fn descriptor(&self) -> Json {
        Json::object()
            .set("name", Json::str(self.name))
            .set("version", Json::int(i64::from(self.version)))
            .set("source_sha256", Json::str(self.digest().hex()))
            .set(
                "parameters",
                Json::array(self.parameters.iter().map(|s| Json::str(*s)).collect()),
            )
    }
}

pub fn catalog() -> Json {
    Json::object()
        .set("schema", Json::str("myrmeon-rust-functions/1"))
        .set("strategies", super::custom::catalog())
        .set(
            "functions",
            Json::array(REGISTRY.iter().map(Definition::descriptor).collect()),
        )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    index: usize,
    inputs: Vec<Operand>,
}

impl Call {
    pub(super) fn parse(value: &Json) -> Result<Self> {
        value.config_fields(
            "RUST_CALL",
            &["kind", "name", "version", "source_sha256", "inputs"],
        )?;
        let name = value.str_field("name")?;
        let version = value.int_field("version")?;
        let mut matches = REGISTRY
            .iter()
            .enumerate()
            .filter(|(_, d)| d.name == name && i64::from(d.version) == version);
        let (index, d) = matches.next().ok_or(EconError::Unsupported(
            "unregistered Rust function or version",
        ))?;
        if matches.next().is_some() || value.str_field("source_sha256")? != d.digest().hex() {
            return Err(EconError::Unsupported("ambiguous or changed Rust function"));
        }
        let raw = value
            .get("inputs")
            .and_then(Json::as_array)
            .ok_or(EconError::Unsupported("Rust function inputs required"))?;
        if raw.len() != d.parameters.len() || raw.len() > MAX_INPUTS {
            return Err(EconError::Unsupported("invalid Rust function arity"));
        }
        Ok(Self {
            index,
            inputs: raw.iter().map(Operand::from_json).collect::<Result<_>>()?,
        })
    }

    pub(super) fn json(&self) -> Json {
        let d = &REGISTRY[self.index];
        Json::object()
            .set("kind", Json::str("RUST_CALL"))
            .set("name", Json::str(d.name))
            .set("version", Json::int(i64::from(d.version)))
            .set("source_sha256", Json::str(d.digest().hex()))
            .set(
                "inputs",
                Json::array(self.inputs.iter().map(Operand::to_json).collect()),
            )
    }

    pub fn inputs(&self) -> &[Operand] {
        &self.inputs
    }

    pub(super) fn evaluate(
        &self,
        mut resolve: impl FnMut(&Operand) -> Result<Option<i128>>,
    ) -> Result<Option<i128>> {
        let mut args = [0i128; MAX_INPUTS];
        for (slot, input) in args.iter_mut().zip(&self.inputs) {
            let Some(v) = resolve(input)? else {
                return Ok(None);
            };
            *slot = v;
        }
        std::panic::catch_unwind(|| (REGISTRY[self.index].evaluate)(&args[..self.inputs.len()]))
            .map_err(|_| EconError::Unsupported("Rust strategy function panicked"))
    }
}
