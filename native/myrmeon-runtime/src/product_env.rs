use myrmeon_core::error::{EconError, Result};

pub(crate) const TRACE_DIR: &str = "MYRMEON_TRACE_DIR";
pub(crate) const TRACE_RUN_ID: &str = "MYRMEON_TRACE_RUN_ID";
pub(crate) const WORKER_TICKET: &str = "MYRMEON_MANAGED_WORKER_TICKET";
pub(crate) fn setting(name: &str) -> Result<Option<String>> {
    std::env::var_os(name)
        .map(|value| value.into_string().map_err(|_| {
            EconError::InvalidInput(format!("invalid text in setting {name}"))
        }))
        .transpose()
}
