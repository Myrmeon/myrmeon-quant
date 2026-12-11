//! CPU placement for processes owned by the application. No system policy changes.
use std::collections::BTreeSet;
use std::io;

#[cfg(target_os = "linux")]
#[path = "cpu_linux.rs"]
mod os;

#[cfg(windows)]
#[path = "cpu_windows.rs"]
mod os;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Cpu {
    pub group: u16,
    pub index: u32,
}

impl Cpu {
    pub fn id(self) -> String {
        format!("g{}:{}", self.group, self.index)
    }

    pub fn parse(value: &str) -> Option<Self> {
        let (group, index) = value.strip_prefix('g')?.split_once(':')?;
        let processor = Self {
            group: group.parse().ok()?,
            index: index.parse().ok()?,
        };
        (processor.id() == value).then_some(processor)
    }
}

pub type CpuSet = BTreeSet<Cpu>;

#[derive(Debug)]
pub struct Core {
    pub siblings: CpuSet,
    pub kind: &'static str,
    pub efficiency_class: Option<u8>,
}

impl Core {
    pub fn id(&self) -> String {
        self.siblings
            .first()
            .map(|cpu| cpu.id())
            .unwrap_or_default()
    }
}

#[derive(Debug)]
pub struct Topology {
    pub platform: &'static str,
    pub locality: &'static str,
    pub cores: Vec<Core>,
    pub allowed: CpuSet,
    pub constraint: Option<&'static str>,
    pub cpuset: Option<CpuSet>,
    pub cpuset_partition: Option<String>,
}

pub fn inspect() -> io::Result<Topology> {
    os::inspect()
}

pub fn current() -> io::Result<CpuSet> {
    os::current()
}

pub fn child_affinity(child: &std::process::Child) -> io::Result<CpuSet> {
    os::child_affinity(child)
}

pub fn apply_to_current(cpus: &CpuSet) -> io::Result<()> {
    os::set(cpus)?;
    if current()? != *cpus {
        return Err(invalid("CPU_AFFINITY_READBACK_MISMATCH"));
    }
    Ok(())
}

fn invalid(code: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, code)
}

#[cfg(not(any(target_os = "linux", windows)))]
mod os {
    use super::*;
    pub(super) fn inspect() -> io::Result<Topology> {
        Err(invalid("CPU_PLATFORM_UNSUPPORTED"))
    }
    pub(super) fn current() -> io::Result<CpuSet> {
        Err(invalid("CPU_PLATFORM_UNSUPPORTED"))
    }
    pub(super) fn child_affinity(_: &std::process::Child) -> io::Result<CpuSet> {
        Err(invalid("CPU_PLATFORM_UNSUPPORTED"))
    }
    pub(super) fn set(_: &CpuSet) -> io::Result<()> {
        Err(invalid("CPU_PLATFORM_UNSUPPORTED"))
    }
}
