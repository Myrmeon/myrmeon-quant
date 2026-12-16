//! Synthetic continuity fixture. All prices and quantities are chosen by the caller.
use super::{Definition, Inputs, Outputs, Result};
pub const DEFINITION: Definition = Definition {
    name: "inventory_target",
    version: 1,
    source: include_bytes!("inventory_target.rs"),
    inputs: &["bid", "entry", "exit", "position", "size"],
    outputs: &["target"],
    on_event,
};
fn on_event(x: &Inputs, _time_ns: i64) -> Result<Outputs> {
    let position = x["position"];
    let target = if x["entry"] >= x["exit"] || x["size"] <= 0 || position < 0 {
        None
    } else if x["bid"] >= x["exit"] {
        Some(0)
    } else if position == 0 && x["bid"] <= x["entry"] {
        Some(x["size"])
    } else {
        Some(position)
    };
    Ok(Outputs::from([("target".into(), target)]))
}
