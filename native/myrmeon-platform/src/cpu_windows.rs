use super::{Core, Cpu, CpuSet, Topology, invalid};
use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::null_mut;

type Handle = *mut c_void;
const RELATION_PROCESSOR_CORE: i32 = 0;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

#[repr(C)]
struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn GetActiveProcessorGroupCount() -> u16;
    fn GetProcessGroupAffinity(process: Handle, count: *mut u16, groups: *mut u16) -> i32;
    fn GetProcessAffinityMask(process: Handle, mask: *mut usize, system: *mut usize) -> i32;
    fn SetProcessAffinityMask(process: Handle, mask: usize) -> i32;
    fn GetProcessDefaultCpuSets(
        process: Handle,
        ids: *mut u32,
        count: u32,
        needed: *mut u32,
    ) -> i32;
    fn GetSystemCpuSetInformation(
        buffer: *mut c_void,
        size: u32,
        needed: *mut u32,
        process: Handle,
        flags: u32,
    ) -> i32;
    fn GetLogicalProcessorInformationEx(kind: i32, buffer: *mut c_void, bytes: *mut u32) -> i32;
}

fn available_cpu_sets() -> io::Result<CpuSet> {
    let mut size = 0;
    // SAFETY: a null buffer requests the exact required allocation length.
    let process = unsafe { GetCurrentProcess() };
    let ok = unsafe { GetSystemCpuSetInformation(null_mut(), 0, &mut size, process, 0) };
    if ok != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER)
        || size == 0
        || size > 8 * 1024 * 1024
    {
        return Err(invalid("CPU_WINDOWS_CPU_SET_SIZE_UNAVAILABLE"));
    }
    let capacity = size;
    let mut memory = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the aligned buffer is initialized and sized for the OS data.
    if unsafe {
        GetSystemCpuSetInformation(memory.as_mut_ptr().cast(), capacity, &mut size, process, 0)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if size > capacity {
        return Err(invalid("CPU_WINDOWS_CPU_SET_SIZE_CHANGED"));
    }
    // SAFETY: the OS returned no more than the original initialized capacity.
    let data = unsafe { std::slice::from_raw_parts(memory.as_ptr().cast::<u8>(), size as usize) };
    let mut available = CpuSet::new();
    let mut start = 0;
    while start < data.len() {
        let head = data
            .get(start..start + 8)
            .ok_or_else(|| invalid("CPU_WINDOWS_CPU_SET_TRUNCATED"))?;
        let length = u32::from_ne_bytes(head[0..4].try_into().unwrap()) as usize;
        let kind = u32::from_ne_bytes(head[4..8].try_into().unwrap());
        let end = start
            .checked_add(length)
            .filter(|end| length >= 8 && *end <= data.len())
            .ok_or_else(|| invalid("CPU_WINDOWS_CPU_SET_TRUNCATED"))?;
        if kind == 0 {
            let row = data
                .get(start..end)
                .filter(|row| row.len() >= 20)
                .ok_or_else(|| invalid("CPU_WINDOWS_CPU_SET_TRUNCATED"))?;
            let flags = row[19];
            // CPU Sets allocated exclusively to another application do not belong
            // to the selectable process set. Parked CPUs are a scheduler state.
            if flags & 0x02 == 0 || flags & 0x04 != 0 {
                available.insert(Cpu {
                    group: u16::from_ne_bytes([row[12], row[13]]),
                    index: u32::from(row[14]),
                });
            }
        }
        start = end;
    }
    Ok(available)
}

fn cpus(group: u16, mask: usize) -> CpuSet {
    (0..usize::BITS)
        .filter(|i| mask & (1usize << i) != 0)
        .map(|index| Cpu { group, index })
        .collect()
}

fn process_group(process: Handle) -> io::Result<u16> {
    // SAFETY: the caller owns the process handle. The group array has the
    // requested OS size, and all output pointers outlive each synchronous call.
    unsafe {
        let mut count = GetActiveProcessorGroupCount();
        if count != 1 {
            return Err(invalid("CPU_WINDOWS_MULTIPLE_SYSTEM_GROUPS_UNSUPPORTED"));
        }
        let mut groups = vec![0u16; usize::from(count)];
        if GetProcessGroupAffinity(process, &mut count, groups.as_mut_ptr()) == 0 {
            return Err(io::Error::last_os_error());
        }
        if count != 1 {
            return Err(invalid("CPU_WINDOWS_PROCESS_SPANS_GROUPS"));
        }
        let mut needed = 0;
        let queried = GetProcessDefaultCpuSets(process, null_mut(), 0, &mut needed);
        if needed != 0 {
            return Err(invalid("CPU_WINDOWS_EXTERNAL_CPU_SETS"));
        }
        if queried == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(groups[0])
    }
}

fn affinity(process: Handle) -> io::Result<CpuSet> {
    let group = process_group(process)?;
    let mut process_mask = 0;
    let mut system_mask = 0;
    // SAFETY: both masks are valid outputs for the current process.
    if unsafe { GetProcessAffinityMask(process, &mut process_mask, &mut system_mask) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if process_mask == 0 || process_mask & !system_mask != 0 {
        return Err(invalid("CPU_WINDOWS_AFFINITY_UNAVAILABLE"));
    }
    Ok(cpus(group, process_mask))
}

pub(super) fn current() -> io::Result<CpuSet> {
    // SAFETY: the pseudo-handle identifies this process and does not require cleanup.
    affinity(unsafe { GetCurrentProcess() })
}

pub(super) fn child_affinity(child: &std::process::Child) -> io::Result<CpuSet> {
    use std::os::windows::io::AsRawHandle;
    affinity(child.as_raw_handle())
}

pub(super) fn set(cpus: &CpuSet) -> io::Result<()> {
    // SAFETY: the pseudo-handle identifies this process and does not require cleanup.
    let process = unsafe { GetCurrentProcess() };
    let group = process_group(process)?;
    if cpus.is_empty()
        || cpus
            .iter()
            .any(|cpu| cpu.group != group || cpu.index >= usize::BITS)
    {
        return Err(invalid("CPU_WINDOWS_MASK_OUTSIDE_PROCESS_GROUP"));
    }
    let mask = cpus
        .iter()
        .fold(0, |mask, cpu| mask | (1usize << cpu.index));
    // SAFETY: this changes only the current process, within its one processor group.
    if unsafe { SetProcessAffinityMask(process, mask) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn core_rows() -> io::Result<Vec<Core>> {
    let mut size = 0;
    // SAFETY: a null buffer is the documented sizing call.
    let ok =
        unsafe { GetLogicalProcessorInformationEx(RELATION_PROCESSOR_CORE, null_mut(), &mut size) };
    if ok != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER)
        || size == 0
        || size > 8 * 1024 * 1024
    {
        return Err(invalid("CPU_WINDOWS_TOPOLOGY_SIZE_UNAVAILABLE"));
    }
    let capacity = size;
    let mut memory = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the aligned buffer is initialized and can hold the original size.
    if unsafe {
        GetLogicalProcessorInformationEx(
            RELATION_PROCESSOR_CORE,
            memory.as_mut_ptr().cast(),
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if size > capacity {
        return Err(invalid("CPU_WINDOWS_TOPOLOGY_SIZE_CHANGED"));
    }
    // SAFETY: exactly the reported byte length is within the initialized allocation.
    let data = unsafe { std::slice::from_raw_parts(memory.as_ptr().cast::<u8>(), size as usize) };
    let mut start = 0;
    let mut cores = Vec::new();
    while start < data.len() {
        let head = data
            .get(start..start + 32)
            .ok_or_else(|| invalid("CPU_WINDOWS_TOPOLOGY_RECORD_TRUNCATED"))?;
        let kind = i32::from_ne_bytes(head[0..4].try_into().unwrap());
        let length = u32::from_ne_bytes(head[4..8].try_into().unwrap()) as usize;
        let efficiency_class = head[9];
        let groups = usize::from(u16::from_ne_bytes(head[30..32].try_into().unwrap()));
        let end = start
            .checked_add(length)
            .filter(|n| *n <= data.len())
            .ok_or_else(|| invalid("CPU_WINDOWS_TOPOLOGY_RECORD_TRUNCATED"))?;
        if kind != RELATION_PROCESSOR_CORE
            || groups == 0
            || length < 32 + groups * size_of::<GroupAffinity>()
        {
            return Err(invalid("CPU_WINDOWS_TOPOLOGY_RECORD_INVALID"));
        }
        let mut siblings = CpuSet::new();
        for group in data[start + 32..end]
            .chunks_exact(size_of::<GroupAffinity>())
            .take(groups)
        {
            let width = size_of::<usize>();
            let mask = usize::from_ne_bytes(group[..width].try_into().unwrap());
            let number = u16::from_ne_bytes(group[width..width + 2].try_into().unwrap());
            siblings.extend(cpus(number, mask));
        }
        if siblings.is_empty() {
            return Err(invalid("CPU_WINDOWS_EMPTY_PHYSICAL_CORE"));
        }
        cores.push(Core {
            siblings,
            kind: "unknown",
            efficiency_class: Some(efficiency_class),
        });
        start = end;
    }
    let least = cores.iter().filter_map(|core| core.efficiency_class).min();
    let greatest = cores.iter().filter_map(|core| core.efficiency_class).max();
    for core in &mut cores {
        core.kind = match core.efficiency_class {
            _ if least == greatest => "uniform",
            class if class == least => "efficiency",
            class if class == greatest => "performance",
            _ => "intermediate",
        };
    }
    cores.sort_by_key(|core| core.siblings.first().copied());
    Ok(cores)
}

pub(super) fn inspect() -> io::Result<Topology> {
    let cores = core_rows()?;
    let (allowed, constraint) = match current() {
        Ok(allowed) => {
            let cpu_sets = available_cpu_sets()?;
            let allowed = allowed.intersection(&cpu_sets).copied().collect::<CpuSet>();
            let constraint = allowed
                .is_empty()
                .then_some("CPU_WINDOWS_NO_PROCESSORS_AVAILABLE");
            (allowed, constraint)
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
            let constraint = match error.to_string().as_str() {
                "CPU_WINDOWS_PROCESS_SPANS_GROUPS" => "CPU_WINDOWS_PROCESS_SPANS_GROUPS",
                "CPU_WINDOWS_MULTIPLE_SYSTEM_GROUPS_UNSUPPORTED" => {
                    "CPU_WINDOWS_MULTIPLE_SYSTEM_GROUPS_UNSUPPORTED"
                }
                "CPU_WINDOWS_EXTERNAL_CPU_SETS" => "CPU_WINDOWS_EXTERNAL_CPU_SETS",
                _ => "CPU_WINDOWS_AFFINITY_UNAVAILABLE",
            };
            (CpuSet::new(), Some(constraint))
        }
        Err(error) => return Err(error),
    };
    Ok(Topology {
        platform: "windows",
        locality: "os_visible",
        cores,
        allowed,
        constraint,
        cpuset: None,
        cpuset_partition: None,
    })
}
