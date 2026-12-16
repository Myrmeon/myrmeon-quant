//! One-way publisher. The receiving Reader alone assigns receipt and availability.
use myrmeon_core::{
    error::{EconError, Result},
    json::Json,
    market::custom::Fields,
};
use std::io::Write;

pub const FORMAT: &str = "myrmeon-custom-observation/1";
pub const MAX_LINE: usize = 68 * 1024;

pub struct Publisher<W> {
    writer: W,
    next: i64,
    failed: bool,
}

impl<W: Write> Publisher<W> {
    pub fn new(writer: W, first: i64) -> Result<Self> {
        if first < 1 {
            return Err(EconError::Unsupported("positive custom sequence required"));
        }
        Ok(Self {
            writer,
            next: first,
            failed: false,
        })
    }
    pub fn publish(&mut self, occurred: Option<i64>, fields: &Json) -> Result<i64> {
        if self.failed || self.next == i64::MAX || occurred.is_some_and(|v| v < 0) {
            return Err(EconError::Unsupported(
                "invalid custom clock or closed publisher",
            ));
        }
        Fields::parse(fields)?;
        let frame = Json::object()
            .set("schema", Json::str(FORMAT))
            .set("sequence", Json::int(self.next))
            .set(
                "occurred_at_ns",
                occurred.map(Json::int).unwrap_or(Json::Null),
            )
            .set("fields", fields.clone());
        self.failed = true;
        writeln!(self.writer, "{}", frame.canonical_string())
            .and_then(|_| self.writer.flush())
            .map_err(|e| EconError::InvalidInput(format!("custom publish: {e}")))?;
        self.failed = false;
        self.next += 1;
        Ok(self.next - 1)
    }
}
