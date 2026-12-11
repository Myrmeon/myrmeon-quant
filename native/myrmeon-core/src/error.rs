//! Typed errors for the financial kernel. No error carries a float.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EconError {
    Overflow(&'static str),
    DivisionByZero(&'static str),
    InvalidDecimal(String),
    InvalidJson(String),
    InsufficientFunds {
        asset: String,
        required: String,
        available: String,
    },
    InsufficientInventory {
        asset: String,
        required: String,
        available: String,
    },
    LimitExceeded {
        rule: &'static str,
        limit: String,
        observed: String,
    },
    DuplicateConflict {
        key: String,
    },
    UnknownOrder {
        id: String,
    },
    InvalidTransition {
        from: &'static str,
        to: &'static str,
    },
    DeadlineExceeded {
        kind: &'static str,
    },
    StaleGeneration {
        expected: u64,
        observed: u64,
    },
    NotFound {
        what: &'static str,
    },
    InvalidInput(String),
    Unsupported(&'static str),
    ClockNamespace {
        expected: String,
        observed: String,
    },
    ModeViolation {
        expected: String,
        observed: String,
    },
    Conflict {
        what: &'static str,
    },
}

impl fmt::Display for EconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EconError::Overflow(ctx) => write!(f, "arithmetic overflow in {ctx}"),
            EconError::DivisionByZero(ctx) => write!(f, "division by zero in {ctx}"),
            EconError::InvalidDecimal(s) => write!(f, "invalid exact decimal: {s}"),
            EconError::InvalidJson(s) => write!(f, "invalid canonical JSON: {s}"),
            EconError::InsufficientFunds {
                asset,
                required,
                available,
            } => write!(
                f,
                "insufficient funds for {asset}: required {required}, available {available}"
            ),
            EconError::InsufficientInventory {
                asset,
                required,
                available,
            } => write!(
                f,
                "insufficient inventory for {asset}: required {required}, available {available}"
            ),
            EconError::LimitExceeded {
                rule,
                limit,
                observed,
            } => write!(f, "limit {rule} exceeded: limit {limit}, observed {observed}"),
            EconError::DuplicateConflict { key } => {
                write!(f, "same identity with different content: {key}")
            }
            EconError::UnknownOrder { id } => write!(f, "unknown order {id}"),
            EconError::InvalidTransition { from, to } => {
                write!(f, "invalid order transition {from} -> {to}")
            }
            EconError::DeadlineExceeded { kind } => write!(f, "{kind} deadline exceeded"),
            EconError::StaleGeneration { expected, observed } => {
                write!(f, "stale generation: expected {expected}, observed {observed}")
            }
            EconError::NotFound { what } => write!(f, "not found: {what}"),
            EconError::InvalidInput(s) => write!(f, "invalid input: {s}"),
            EconError::Unsupported(s) => write!(f, "unsupported: {s}"),
            EconError::ClockNamespace { expected, observed } => {
                write!(f, "clock namespace mismatch: expected {expected}, observed {observed}")
            }
            EconError::ModeViolation { expected, observed } => {
                write!(f, "mode violation: expected {expected}, observed {observed}")
            }
            EconError::Conflict { what } => write!(f, "conflict: {what}"),
        }
    }
}

impl std::error::Error for EconError {}

pub type Result<T> = std::result::Result<T, EconError>;
