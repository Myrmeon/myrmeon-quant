use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub(super) const MAX_FILE: u64 = 2 * 1024 * 1024;

pub(super) fn directory(path: &Path) -> io::Result<()> {
    for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        let m = fs::symlink_metadata(ancestor)?;
        if !m.is_dir() || is_link(&m) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

pub(super) fn private_directory(path: &Path, create: bool) -> io::Result<()> {
    if create {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        #[cfg(unix)]
        ensure_directory(parent)?;
        #[cfg(windows)]
        directory(parent)?;
        match platform::make_directory(path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
    }
    directory(path)?;
    platform::check_permissions(&fs::symlink_metadata(path)?)
}

#[cfg(unix)]
fn ensure_directory(path: &Path) -> io::Result<()> {
    match directory(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            ensure_directory(parent)?;
            match platform::make_directory(path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => directory(path),
                result => result,
            }
        }
        result => result,
    }
}

fn is_link(metadata: &Metadata) -> bool {
    metadata.file_type().is_symlink() || platform::is_reparse(metadata)
}

fn open(path: &Path, write: bool, create: bool) -> io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(m) => check_file(&m)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = OpenOptions::new();
    options.read(true).write(write).create(create && write);
    platform::options(&mut options);
    let file = options.open(path)?;
    check_file(&file.metadata()?)?;
    Ok(file)
}

fn check_file(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_file() || is_link(metadata) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    platform::check_permissions(metadata)
}

pub(super) fn lock(path: &Path) -> io::Result<File> {
    open(path, true, true)
}

pub(super) fn read(path: &Path) -> io::Result<Zeroizing<Vec<u8>>> {
    let file = open(path, false, false)?;
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    platform::unseal(bytes)
}

struct Replacement(PathBuf);

impl Drop for Replacement {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn replace(path: &Path, plain: Zeroizing<Vec<u8>>) -> io::Result<()> {
    let data = platform::seal(plain)?;
    if data.len() as u64 > MAX_FILE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|_| io::Error::other("randomness unavailable"))?;
    let sibling = Replacement(path.with_extension(myrmeon_core::sha256::hex(&random)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    platform::options(&mut options);
    let mut file = options.open(&sibling.0)?;
    file.write_all(&data)?;
    file.sync_all()?;
    drop(file);
    platform::replace(&sibling.0, path)?;
    Ok(())
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    pub(super) fn make_directory(path: &Path) -> io::Result<()> {
        fs::DirBuilder::new().mode(0o700).create(path)
    }

    pub(super) fn check_permissions(m: &Metadata) -> io::Result<()> {
        if m.mode() & 0o077 != 0 || (m.is_file() && m.nlink() != 1) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub(super) fn is_reparse(_: &Metadata) -> bool {
        false
    }

    pub(super) fn options(o: &mut OpenOptions) {
        o.mode(0o600);
    }

    pub(super) fn seal(plain: Zeroizing<Vec<u8>>) -> io::Result<Zeroizing<Vec<u8>>> {
        Ok(plain)
    }

    pub(super) fn unseal(plain: Zeroizing<Vec<u8>>) -> io::Result<Zeroizing<Vec<u8>>> {
        Ok(plain)
    }

    pub(super) fn replace(from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)?;
        File::open(to.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::ptr::{null, null_mut};
    use zeroize::Zeroize;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
    const MOVEFILE_REPLACE_EXISTING: u32 = 1;
    const MOVEFILE_WRITE_THROUGH: u32 = 8;
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 1;

    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }

    #[repr(C)]
    struct SecurityAttributes {
        len: u32,
        descriptor: *mut c_void,
        inherit_handle: i32,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            input: *const Blob,
            description: *const u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
        fn CreateDirectoryW(path: *const u16, security: *const SecurityAttributes) -> i32;
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    pub(super) fn make_directory(path: &Path) -> io::Result<()> {
        // A protected ACL gives the owning user and local SYSTEM access. It is
        // inherited by the catalogue and lease files. DPAPI is scoped to this user.
        let sddl: Vec<_> = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)"
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor = null_mut();
        // SAFETY: the arguments are valid for the synchronous Windows API calls.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let security = SecurityAttributes {
                len: std::mem::size_of::<SecurityAttributes>() as u32,
                descriptor,
                inherit_handle: 0,
            };
            let ok = CreateDirectoryW(wide(path).as_ptr(), &security);
            let error = io::Error::last_os_error();
            LocalFree(descriptor);
            if ok == 0 { Err(error) } else { Ok(()) }
        }
    }

    pub(super) fn check_permissions(_: &Metadata) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn is_reparse(m: &Metadata) -> bool {
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    pub(super) fn options(o: &mut OpenOptions) {
        o.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    fn dpapi(mut bytes: Zeroizing<Vec<u8>>, protect: bool) -> io::Result<Zeroizing<Vec<u8>>> {
        let input = Blob {
            len: bytes.len() as u32,
            data: bytes.as_mut_ptr(),
        };
        let mut output = Blob {
            len: 0,
            data: null_mut(),
        };
        // SAFETY: inputs outlive the calls, DPAPI owns its returned allocation,
        // and the allocation is cleared and released once the result is copied.
        unsafe {
            let ok = if protect {
                CryptProtectData(
                    &input,
                    null(),
                    null(),
                    null_mut(),
                    null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    null(),
                    null_mut(),
                    null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if output.data.is_null() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let native = std::slice::from_raw_parts_mut(output.data, output.len as usize);
            let copied = Zeroizing::new(native.to_vec());
            native.zeroize();
            LocalFree(output.data.cast());
            if copied.len() as u64 > MAX_FILE {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(copied)
        }
    }

    pub(super) fn seal(plain: Zeroizing<Vec<u8>>) -> io::Result<Zeroizing<Vec<u8>>> {
        dpapi(plain, true)
    }

    pub(super) fn unseal(sealed: Zeroizing<Vec<u8>>) -> io::Result<Zeroizing<Vec<u8>>> {
        dpapi(sealed, false)
    }

    pub(super) fn replace(from: &Path, to: &Path) -> io::Result<()> {
        // SAFETY: both UTF-16 paths are terminated and retained across the call.
        let ok = unsafe {
            MoveFileExW(
                wide(from).as_ptr(),
                wide(to).as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
