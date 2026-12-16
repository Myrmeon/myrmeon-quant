//! Example of a checked dimensionless output in eight-place fixed point.
use super::Definition;
use crate::fixed::SCALE;

pub const DEFINITION: Definition = Definition {
    name: "relative_change",
    version: 1,
    parameters: &["current", "positive_reference"],
    source: include_bytes!("relative_change.rs"),
    evaluate: calculate,
};

fn calculate(values: &[i128]) -> Option<i128> {
    let [current, reference] = values else {
        return None;
    };
    if *reference <= 0 {
        return None;
    }
    current
        .checked_sub(*reference)?
        .checked_mul(SCALE)?
        .checked_div(*reference)
}
