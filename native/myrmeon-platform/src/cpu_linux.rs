use super::{Core, Cpu, CpuSet, Topology, invalid};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const CPU_ROOT: &str = "/sys/devices/system/cpu";
const MAX_CPU: u32 = 65_535;

unsafe extern "C" {
    fn sched_getaffinity(pid: i32, cpusetsize: usize, mask: *mut usize) -> i32;
    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const usize) -> i32;
}

fn affinity_mask(pid: i32) -> io::Result<Vec<usize>> {
    let mut words = 1024 / usize::BITS as usize;
    loop {
        let mut mask = vec![0usize; words];
        // SAFETY: the kernel receives an initialized, writable buffer sized in bytes.
        if unsafe { sched_getaffinity(pid, mask.len() * size_of::<usize>(), mask.as_mut_ptr()) }
            == 0
        {
            return Ok(mask);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(22) || words * usize::BITS as usize > MAX_CPU as usize {
            return Err(error);
        }
        words *= 2;
    }
}

fn affinity(pid: i32) -> io::Result<CpuSet> {
    let mask = affinity_mask(pid)?;
    Ok(mask
        .into_iter()
        .enumerate()
        .flat_map(|(word, word_mask)| {
            (0..usize::BITS)
                .filter(move |index| word_mask & (1usize << index) != 0)
                .map(move |index| Cpu {
                    group: 0,
                    index: word as u32 * usize::BITS + index,
                })
        })
        .collect())
}

pub(super) fn current() -> io::Result<CpuSet> {
    affinity(0)
}

pub(super) fn child_affinity(child: &std::process::Child) -> io::Result<CpuSet> {
    affinity(i32::try_from(child.id()).map_err(|_| invalid("CPU_LINUX_INVALID_CHILD_PID"))?)
}

pub(super) fn set(cpus: &CpuSet) -> io::Result<()> {
    let mut mask = affinity_mask(0)?;
    mask.fill(0);
    if cpus.is_empty() {
        return Err(invalid("CPU_LINUX_EMPTY_MASK"));
    }
    for cpu in cpus {
        let index = cpu.index / usize::BITS;
        if cpu.group != 0 || index as usize >= mask.len() {
            return Err(invalid("CPU_LINUX_MASK_OUTSIDE_KERNEL_RANGE"));
        }
        mask[index as usize] |= 1usize << (cpu.index % usize::BITS);
    }
    // SAFETY: the kernel receives an initialized input mask. PID zero means
    // the calling thread. New threads created from it inherit this mask.
    if unsafe { sched_setaffinity(0, mask.len() * size_of::<usize>(), mask.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn parse_cpu_list(value: &str) -> io::Result<CpuSet> {
    let parse = |s: &str| {
        s.parse::<u32>()
            .ok()
            .filter(|cpu| *cpu <= MAX_CPU)
            .ok_or_else(|| invalid("CPU_LINUX_MALFORMED_CPU_LIST"))
    };
    let mut result = CpuSet::new();
    for fragment in value
        .trim()
        .split(',')
        .filter(|fragment| !fragment.is_empty())
    {
        let (start, end) = match fragment.split_once('-') {
            Some((start, end)) => (parse(start)?, parse(end)?),
            None => {
                let cpu = parse(fragment)?;
                (cpu, cpu)
            }
        };
        if start > end {
            return Err(invalid("CPU_LINUX_MALFORMED_CPU_LIST"));
        }
        result.extend((start..=end).map(|index| Cpu { group: 0, index }));
    }
    Ok(result)
}

fn read_mask(path: &Path) -> io::Result<CpuSet> {
    parse_cpu_list(&fs::read_to_string(path)?)
}

fn cgroup_path() -> Option<PathBuf> {
    let membership = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = Path::new(
        membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))?,
    );
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    let mounts = fs::read_to_string("/proc/self/mountinfo").ok()?;
    for line in mounts.lines() {
        let Some((fields, description)) = line.split_once(" - ") else {
            continue;
        };
        if description.split_whitespace().next() != Some("cgroup2") {
            continue;
        }
        let mut fields = fields.split_whitespace().skip(3);
        let decode = |s: &str| {
            s.replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\134", "\\")
        };
        let root = PathBuf::from(decode(fields.next()?));
        let mount = PathBuf::from(decode(fields.next()?));
        if let Ok(suffix) = path.strip_prefix(root) {
            let current = mount.join(suffix);
            if current.is_dir() {
                return Some(current);
            }
        }
    }
    None
}

fn sibling_cores(online: &CpuSet) -> io::Result<Vec<Core>> {
    let mut lists = BTreeMap::new();
    for cpu in online {
        let path = Path::new(CPU_ROOT).join(format!("cpu{}", cpu.index));
        let siblings = read_mask(&path.join("topology/thread_siblings_list"))?;
        if !siblings.contains(cpu) {
            return Err(invalid("CPU_LINUX_INCONSISTENT_SMT_TOPOLOGY"));
        }
        lists.insert(*cpu, siblings);
    }
    for list in lists.values() {
        if list
            .intersection(online)
            .any(|cpu| lists.get(cpu) != Some(list))
        {
            return Err(invalid("CPU_LINUX_INCONSISTENT_SMT_TOPOLOGY"));
        }
    }
    let mut cores: Vec<_> = lists
        .into_values()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|siblings| Core {
            siblings,
            kind: "unknown",
            efficiency_class: None,
        })
        .collect();
    cores.sort_by_key(|core| core.siblings.first().copied());
    Ok(cores)
}

#[cfg(target_arch = "x86_64")]
fn classify(cores: &mut [Core], allowed: &CpuSet, virtual_guest: bool) {
    use std::arch::x86_64::{__cpuid, __cpuid_count};
    let vendor = __cpuid(0);
    if virtual_guest
        || vendor.eax < 0x1a
        || (vendor.ebx, vendor.edx, vendor.ecx) != (0x756e6547, 0x49656e69, 0x6c65746e)
        || __cpuid_count(7, 0).edx & (1 << 15) == 0
    {
        return;
    }
    // CPUID reports the executing core's type. This short owned thread
    // probes each eligible core without changing its caller's affinity.
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                for core in cores {
                    let Some(cpu) = core.siblings.intersection(allowed).next().copied() else {
                        continue;
                    };
                    let one = CpuSet::from([cpu]);
                    if set(&one).is_err() || current().ok().as_ref() != Some(&one) {
                        continue;
                    }
                    let class = (__cpuid(0x1a).eax >> 24) as u8;
                    match class {
                        0x20 => {
                            core.kind = "efficiency";
                            core.efficiency_class = Some(class);
                        }
                        0x40 => {
                            core.kind = "performance";
                            core.efficiency_class = Some(class);
                        }
                        _ => {}
                    }
                }
            })
            .join()
            .expect("CPU type observer");
    });
}

#[cfg(not(target_arch = "x86_64"))]
fn classify(_: &mut [Core], _: &CpuSet, _: bool) {}

pub(super) fn inspect() -> io::Result<Topology> {
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let virtual_guest = kernel.to_ascii_lowercase().contains("microsoft")
        || fs::read_to_string("/proc/cpuinfo").is_ok_and(|value| {
            value.lines().any(|line| {
                line.starts_with("flags")
                    && line.split_whitespace().any(|flag| flag == "hypervisor")
            })
        });
    let allowed = current()?;
    let online = read_mask(&Path::new(CPU_ROOT).join("online"))?;
    let mut cores = sibling_cores(&online)?;
    classify(&mut cores, &allowed, virtual_guest);
    let cgroup = cgroup_path();
    let cpuset = cgroup
        .as_ref()
        .and_then(|path| read_mask(&path.join("cpuset.cpus.effective")).ok());
    let cpuset_partition = cgroup
        .and_then(|path| fs::read_to_string(path.join("cpuset.cpus.partition")).ok())
        .map(|value| value.trim().to_owned());
    let constraint = if allowed.is_empty() || !allowed.is_subset(&online) {
        Some("CPU_LINUX_ALLOWED_MASK_INCONSISTENT")
    } else if cpuset
        .as_ref()
        .is_some_and(|cpuset| !allowed.is_subset(cpuset))
    {
        Some("CPU_LINUX_CPUSET_CHANGED")
    } else {
        None
    };
    Ok(Topology {
        platform: "linux",
        locality: if virtual_guest {
            "virtual_guest"
        } else {
            "os_visible"
        },
        cores,
        allowed,
        constraint,
        cpuset,
        cpuset_partition,
    })
}
