//! Windows-only operator callback. A low-integrity restricted primary token and
//! a fixed handle list are required even when the worker itself is privileged.
use super::{failed, Pipes, Process, Spec};
use myrmeon_core::error::{EconError, Result};
use std::fs::File;
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Threading::*;

const BOOTSTRAP: &str = include_str!("isolated.py");
const DENY_ONLY: u32 = 0x10; // SE_GROUP_USE_FOR_DENY_ONLY
const INTEGRITY: u32 = 0x20; // SE_GROUP_INTEGRITY
const NO_CHILDREN: u32 = 1; // PROCESS_CREATION_CHILD_PROCESS_RESTRICTED

fn blocked() -> EconError {
    EconError::Unsupported("operator Python isolation unavailable. No callback was authorized")
}

#[track_caller]
fn check(ok: i32) -> Result<()> {
    if ok == 0 {
        #[cfg(test)]
        eprintln!(
            "isolation API error at {} {:?}",
            std::panic::Location::caller(),
            std::io::Error::last_os_error()
        );
        return Err(blocked());
    }
    Ok(())
}

pub(super) struct Isolated(OwnedHandle);

impl Isolated {
    pub(super) fn running(&self) -> Result<bool> {
        // SAFETY: self owns a live process handle.
        match unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(true),
            WAIT_OBJECT_0 => Ok(false),
            _ => Err(failed()),
        }
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        // This also runs for any failed check before the suspended child is resumed.
        unsafe {
            let process = self.0.as_raw_handle();
            if TerminateProcess(process, 1) != 0 {
                WaitForSingleObject(process, 1000);
            }
        }
    }
}

fn token(process: HANDLE, rights: u32) -> Result<OwnedHandle> {
    let mut handle = null_mut();
    // SAFETY: OpenProcessToken initializes an owned handle on success.
    unsafe {
        check(OpenProcessToken(process, rights, &mut handle))?;
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

// Aligned storage for TokenUser, TokenIntegrityLevel or the three narrow
// restricting groups. Windows fails the lookup if the buffer is too small.
type Buffer = [usize; 32];

fn info(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS, buf: &mut Buffer) -> Result<()> {
    let mut size = 0;
    // SAFETY: buf is aligned, writable and lives through every use of its SID.
    unsafe {
        check(GetTokenInformation(
            token.as_raw_handle(),
            class,
            buf.as_mut_ptr().cast(),
            size_of_val(buf) as u32,
            &mut size,
        ))
    }
}

fn sid(kind: WELL_KNOWN_SID_TYPE, buf: &mut Buffer) -> Result<PSID> {
    let mut size = size_of_val(buf) as u32;
    let value = buf.as_mut_ptr().cast();
    unsafe {
        check(CreateWellKnownSid(kind, null_mut(), value, &mut size))?;
    }
    Ok(value)
}

fn restricted(users: PSID, low: PSID) -> Result<OwnedHandle> {
    // SAFETY: all SID buffers remain in scope until Windows copies them.
    unsafe {
        let parent = token(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY,
        )?;
        let mut owner = [0; 32];
        info(&parent, TokenUser, &mut owner)?;
        let mut admins = [0; 32];
        let deny = [
            SID_AND_ATTRIBUTES {
                Sid: (*(owner.as_ptr().cast::<TOKEN_USER>())).User.Sid,
                Attributes: 0,
            },
            SID_AND_ATTRIBUTES {
                Sid: sid(WinBuiltinAdministratorsSid, &mut admins)?,
                Attributes: 0,
            },
        ];
        let mut rc_buf = [0; 32];
        let mut world = [0; 32];
        // The second access check must be granted through a shared system
        // group. Neither the operator, the logon SID nor administrators qualify.
        let allow = [
            SID_AND_ATTRIBUTES {
                Sid: sid(WinWorldSid, &mut world)?,
                Attributes: 0,
            },
            SID_AND_ATTRIBUTES {
                Sid: users,
                Attributes: 0,
            },
            SID_AND_ATTRIBUTES {
                Sid: sid(WinRestrictedCodeSid, &mut rc_buf)?,
                Attributes: 0,
            },
        ];
        let mut raw = null_mut();
        check(CreateRestrictedToken(
            parent.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE,
            deny.len() as u32,
            deny.as_ptr(),
            0,
            null(),
            allow.len() as u32,
            allow.as_ptr(),
            &mut raw,
        ))?;
        let child = OwnedHandle::from_raw_handle(raw);
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: low,
                Attributes: INTEGRITY,
            },
        };
        check(SetTokenInformation(
            raw,
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of_val(&label) as u32 + GetLengthSid(low),
        ))?;
        Ok(child)
    }
}

fn verify(process: HANDLE, users: PSID, low: PSID) -> Result<()> {
    let child = token(process, TOKEN_QUERY)?;
    let mut buf = [0; 32];
    // SAFETY: GetTokenInformation returns the requested structure and all
    // in-buffer pointers are consumed before the next query reuses buf.
    unsafe {
        check(IsTokenRestricted(child.as_raw_handle()))?;
        info(&child, TokenUser, &mut buf)?;
        if (*buf.as_ptr().cast::<TOKEN_USER>()).User.Attributes & DENY_ONLY == 0 {
            return Err(blocked());
        }
        info(&child, TokenRestrictedSids, &mut buf)?;
        let groups = &*buf.as_ptr().cast::<TOKEN_GROUPS>();
        let mut rc_buf = [0; 32];
        let rc = sid(WinRestrictedCodeSid, &mut rc_buf)?;
        let sids = buf
            .as_ptr()
            .byte_add(std::mem::offset_of!(TOKEN_GROUPS, Groups))
            .cast::<SID_AND_ATTRIBUTES>();
        let mut world = [0; 32];
        if groups.GroupCount != 3
            || EqualSid((*sids).Sid, sid(WinWorldSid, &mut world)?) == 0
            || EqualSid((*sids.add(1)).Sid, users) == 0
            || EqualSid((*sids.add(2)).Sid, rc) == 0
        {
            return Err(blocked());
        }
        info(&child, TokenIntegrityLevel, &mut buf)?;
        check(EqualSid(
            (*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid,
            low,
        ))
    }
}

struct Attributes(Vec<usize>);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast());
        }
    }
}

pub(super) fn launch(
    python: &Path,
    scripts: Option<(&Path, &Path, &Path)>,
    spec: &Spec,
    outputs: &str,
) -> Result<Pipes> {
    let mut users_buf = [0; 32];
    let mut low_buf = [0; 32];
    let users = sid(WinBuiltinUsersSid, &mut users_buf)?;
    let low = sid(WinLowLabelSid, &mut low_buf)?;
    let restricted = restricted(users, low)?;
    let (reader, input) = std::io::pipe().map_err(|_| blocked())?;
    let (output, writer) = std::io::pipe().map_err(|_| blocked())?;
    let stderr = File::options()
        .write(true)
        .open("NUL")
        .map_err(|_| blocked())?;
    if scripts.is_some() == spec.rust_process {
        return Err(blocked());
    }
    let mut handles = vec![
        reader.as_raw_handle(),
        writer.as_raw_handle(),
        stderr.as_raw_handle(),
    ];
    let mut files = Vec::new();
    if let Some((sdk, host, source)) = scripts {
        for path in [sdk, host, source] {
            let file = File::open(path).map_err(|_| blocked())?;
            handles.push(file.as_raw_handle());
            files.push(file);
        }
    }
    let exe: Vec<u16> = python.as_os_str().encode_wide().chain([0]).collect();
    let cwd: Vec<u16> = python
        .parent()
        .ok_or_else(blocked)?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    // Spec fields are validated identifiers. No source, file path or command
    // from the strategy participates in command-line parsing.
    let line = if spec.rust_process {
        "strategy.exe".to_owned()
    } else {
        format!(
            "python.exe -I -B -u -c \"{}\" {} {} {} {} {} {} {}",
            BOOTSTRAP,
            handles[3] as usize,
            handles[4] as usize,
            handles[5] as usize,
            spec.name,
            spec.version,
            spec.digest.hex(),
            outputs
        )
    };
    let mut args: Vec<u16> = line.encode_utf16().chain([0]).collect();
    let system = std::env::var("SystemRoot").map_err(|_| blocked())?;
    let env: Vec<u16> = format!("SystemRoot={system}\0WINDIR={system}\0\0")
        .encode_utf16()
        .collect();
    // SAFETY: only short-lived child-side handles are made inheritable. The
    // attribute list and every referenced value live across CreateProcessAsUserW.
    unsafe {
        for &handle in &handles {
            check(SetHandleInformation(
                handle,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
        }
        let policy = NO_CHILDREN;
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes);
        if bytes == 0 {
            return Err(blocked());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(list, 2, 0, &mut bytes))?;
        let _attributes = Attributes(storage);
        check(UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(handles.as_slice()),
            null_mut(),
            null(),
        ))?;
        check(UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY as usize,
            (&raw const policy).cast(),
            size_of_val(&policy),
            null_mut(),
            null(),
        ))?;
        let mut startup = STARTUPINFOEXW::default();
        startup.lpAttributeList = list;
        startup.StartupInfo.cb = size_of_val(&startup) as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[1];
        startup.StartupInfo.hStdError = handles[2];
        let mut child = PROCESS_INFORMATION::default();
        // A detached interpreter needs no console-host child process.
        check(CreateProcessAsUserW(
            restricted.as_raw_handle(),
            exe.as_ptr(),
            args.as_mut_ptr(),
            null(),
            null(),
            1,
            DETACHED_PROCESS
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_SUSPENDED
                | EXTENDED_STARTUPINFO_PRESENT,
            env.as_ptr().cast(),
            cwd.as_ptr(),
            &startup.StartupInfo,
            &mut child,
        ))?;
        let process = Isolated(OwnedHandle::from_raw_handle(child.hProcess));
        let thread = OwnedHandle::from_raw_handle(child.hThread);
        verify(process.0.as_raw_handle(), users, low)?;
        if ResumeThread(thread.as_raw_handle()) != 1 {
            return Err(blocked());
        }
        Ok(Pipes {
            child: Process::Operator(process),
            input: Box::new(input),
            output: Box::new(output),
        })
    }
}
