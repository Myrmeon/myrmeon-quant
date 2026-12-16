use myrmeon_strategy::{serve_stateful, Error, Outputs};

fn main() -> Result<(), Error> {
    serve_stateful("inventory_target", 1, |step, state| {
        if let Some(event) = step.event() {
            if event["kind"] == "FILL_APPLIED" {
                let count = state.ok_or("missing state")?;
                let n = if count.is_empty() {
                    0
                } else {
                    count.parse::<u64>()?
                };
                *count = n.checked_add(1).ok_or("fill count overflow")?.to_string();
            }
            return Ok(Outputs::new());
        }
        let bid = step.raw("bid")?;
        let position = step.raw("position")?;
        let entry = step.raw("entry")?;
        let exit = step.raw("exit")?;
        let target = if position < 0 || entry >= exit || step.raw("size")? <= 0 {
            None
        } else if bid >= exit {
            Some("0".into())
        } else if position == 0 && bid <= entry {
            Some(step.inputs["size"].clone())
        } else {
            Some(step.inputs["position"].clone())
        };
        Ok([("target".into(), target)].into())
    })
}
