//! Windows capability boundary for the shared shell supervisor.
#![allow(unsafe_code)]
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

type Handle = *mut c_void;
#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: Handle,
    inherit: i32,
}
#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut Handle,
        size: *mut u32,
    ) -> i32;
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
        descriptor: Handle,
        revision: u32,
        info: u32,
        text: *mut *mut u16,
        len: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: Handle, text: *mut *mut u16) -> i32;
    fn GetSecurityInfo(
        handle: Handle,
        kind: u32,
        info: u32,
        owner: *mut Handle,
        group: *mut Handle,
        dacl: *mut Handle,
        sacl: *mut Handle,
        descriptor: *mut Handle,
    ) -> u32;
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        data: Handle,
        size: u32,
        needed: *mut u32,
    ) -> i32;
    fn EqualSid(a: Handle, b: Handle) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(memory: Handle) -> Handle;
    fn GetCurrentProcess() -> Handle;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn WaitForSingleObject(handle: Handle, timeout_ms: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn CreateDirectoryW(path: *const u16, attributes: *const SecurityAttributes) -> i32;
    fn GetNamedPipeServerProcessId(pipe: Handle, pid: *mut u32) -> i32;
}
#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(algorithm: Handle, bytes: *mut u8, len: u32, flags: u32) -> i32;
}
struct Local(Handle);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}
const PRIVATE_DACL: &str = "D:P(A;;GA;;;OW)(A;;GA;;;SY)";

fn descriptor_from_sddl(sddl: &str) -> std::io::Result<Local> {
    let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: buffers are valid for this synchronous allocation; Local frees it.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(last_error());
    }
    Ok(Local(descriptor))
}

/// The SID pointer in TOKEN_USER points into this aligned backing buffer.
fn current_user_sid() -> std::io::Result<Vec<usize>> {
    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), 8, &mut token) } == 0 {
        return Err(last_error());
    }
    struct Token(Handle);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let token = Token(token);
    let mut needed = 0;
    unsafe {
        GetTokenInformation(token.0, 1, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(last_error());
    }
    // usize storage supplies the alignment required by TOKEN_USER/SID_AND_ATTRIBUTES.
    let mut data = vec![
        0usize;
        (needed as usize + std::mem::size_of::<usize>() - 1)
            / std::mem::size_of::<usize>()
    ];
    if unsafe { GetTokenInformation(token.0, 1, data.as_mut_ptr().cast(), needed, &mut needed) }
        == 0
    {
        return Err(last_error());
    }
    if data.is_empty() || data[0] == 0 {
        return Err(std::io::Error::other("current user SID is missing"));
    }
    Ok(data)
}

fn sid_string(sid: Handle) -> std::io::Result<String> {
    let mut text = std::ptr::null_mut();
    // SAFETY: the SID remains live while Windows creates a LocalFree-owned string.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(last_error());
    }
    let allocation = Local(text.cast());
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let string = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) })
        .map_err(|_| std::io::Error::other("Windows returned an invalid SID string"));
    drop(allocation);
    string
}
pub(super) fn random_nonce() -> std::io::Result<String> {
    let mut bytes = [0u8; 24];
    // SAFETY: system-preferred RNG accepts a null algorithm and a valid buffer.
    if unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            2,
        )
    } < 0
    {
        return Err(std::io::Error::other("Windows system RNG failed"));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
pub(super) fn create_private_directory(nonce: &str) -> std::io::Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("lxs-{}", &nonce[..16]));
    let user = current_user_sid()?;
    let owner = sid_string(user[0] as Handle)?;
    // TOKEN_OWNER can be an administrators group even when TOKEN_USER is an
    // individual account. Specify the user at creation; validation stays strict.
    let descriptor = descriptor_from_sddl(&format!("O:{owner}{PRIVATE_DACL}"))?;
    let attributes = SecurityAttributes {
        length: std::mem::size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit: 0,
    };
    let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // Create-new only: never accept a precreated attacker-owned directory.
    if unsafe { CreateDirectoryW(path_wide.as_ptr(), &attributes) } == 0 {
        return Err(last_error());
    }
    validate_private_directory(&path)?;
    Ok(path)
}
pub(super) fn validate_private_directory(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)?;
    if !path.is_absolute() || !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
        return Err(std::io::Error::other(
            "supervisor directory is a reparse point or not absolute",
        ));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(path)?;
    let opened = file.metadata()?;
    if !opened.is_dir() || opened.file_attributes() & 0x400 != 0 {
        return Err(std::io::Error::other(
            "opened supervisor directory is a reparse point",
        ));
    }
    let dacl = private_dacl(&file)?;
    // The filesystem maps GENERIC_ALL to FILE_ALL_ACCESS when creating the
    // directory; both serialize the same access rights for these two ACEs.
    if dacl.replace(";;FA;;;", ";;GA;;;") != PRIVATE_DACL {
        return Err(std::io::Error::other(
            "supervisor directory DACL is not private and protected",
        ));
    }
    Ok(())
}
pub(super) fn create_pipe(endpoint: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let descriptor = descriptor_from_sddl(PRIVATE_DACL)?;
    let mut attributes = SecurityAttributes {
        length: std::mem::size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit: 0,
    };
    // SAFETY: CreateNamedPipe copies the security descriptor during this call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                endpoint,
                (&mut attributes as *mut SecurityAttributes).cast(),
            )
    }
}
pub(super) fn verify_server(pipe: RawHandle, expected: u32) -> std::io::Result<()> {
    let mut actual = 0;
    // SAFETY: caller holds an open named-pipe client for this synchronous query.
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut actual) } == 0 {
        return Err(last_error());
    }
    if actual != expected {
        return Err(std::io::Error::other("supervisor named-pipe PID mismatch"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_supervisor_directory_is_created_once_and_validated() {
        let nonce = random_nonce().unwrap();
        assert_eq!(nonce.len(), 48);
        let directory = create_private_directory(&nonce).unwrap();
        validate_private_directory(&directory).unwrap();
        assert!(create_private_directory(&nonce).is_err());
        std::fs::remove_dir(directory).unwrap();
    }

    fn create_test_directory_with_sddl(path: &Path, sddl: &str) -> std::io::Result<()> {
        let descriptor = descriptor_from_sddl(sddl)?;
        let attributes = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: descriptor.0,
            inherit: 0,
        };
        let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { CreateDirectoryW(path_wide.as_ptr(), &attributes) } == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    #[test]
    fn private_supervisor_directory_rejects_untrusted_existing_entries() {
        let nonce = random_nonce().unwrap();
        let directory = std::env::temp_dir().join(format!("lxs-{}", &nonce[..16]));
        let user = current_user_sid().unwrap();
        let owner = sid_string(user[0] as Handle).unwrap();
        // Even with the correct owner, a directory that grants access to
        // Everyone must fail validation and cannot be reused by create-new.
        create_test_directory_with_sddl(
            &directory,
            &format!("O:{owner}D:P(A;;GA;;;WD)(A;;GA;;;SY)"),
        )
        .unwrap();
        assert!(validate_private_directory(&directory)
            .unwrap_err()
            .to_string()
            .contains("DACL is not private and protected"));
        assert!(create_private_directory(&nonce).is_err());
        std::fs::remove_dir(&directory).unwrap();

        // An elevated administrator can create this directory with a different
        // owner but the exact protected DACL. Ordinary users may be forbidden
        // to assign that owner, which itself prevents creating this fixture.
        match create_test_directory_with_sddl(&directory, &format!("O:BA{PRIVATE_DACL}")) {
            Ok(()) => {
                assert!(validate_private_directory(&directory)
                    .unwrap_err()
                    .to_string()
                    .contains("owner differs from current user"));
                assert!(create_private_directory(&nonce).is_err());
                std::fs::remove_dir(&directory).unwrap();
                eprintln!("foreign-owner negative control exercised");
            }
            Err(error) => {
                assert!(matches!(error.raw_os_error(), Some(5 | 1307 | 1314)));
                assert!(!directory.exists());
                eprintln!("foreign-owner fixture is not permitted: {error}");
            }
        }
    }

    #[tokio::test]
    async fn pipe_rejects_name_takeover_and_wrong_server_identity() {
        use tokio::net::windows::named_pipe::ClientOptions;
        let endpoint = format!(r"\\.\pipe\lingxi-shell-{}", random_nonce().unwrap());
        let server = create_pipe(&endpoint, true).unwrap();
        assert!(create_pipe(&endpoint, true).is_err());
        let client = ClientOptions::new().open(&endpoint).unwrap();
        server.connect().await.unwrap();
        verify_server(client.as_raw_handle(), std::process::id()).unwrap();
        assert!(verify_server(client.as_raw_handle(), std::process::id().wrapping_add(1)).is_err());
        // A replacement acceptor is created while the original is still held.
        let _next = create_pipe(&endpoint, false).unwrap();
        assert!(create_pipe(&endpoint, true).is_err());
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateMemoryResourceNotification(kind: u32) -> Handle;
    fn QueryMemoryResourceNotification(resource: Handle, state: *mut i32) -> i32;
}
pub(super) fn memory_pressure() -> bool {
    // A real OS low-memory signal, without inferring pressure from our own RSS.
    let handle = unsafe { CreateMemoryResourceNotification(0) };
    if handle.is_null() {
        return false;
    }
    let mut pressure = 0;
    let success = unsafe { QueryMemoryResourceNotification(handle, &mut pressure) };
    unsafe {
        CloseHandle(handle);
    }
    success != 0 && pressure != 0
}

/// Distinguish a known dead PID from an inaccessible process.
pub(super) fn process_is_alive(pid: u32) -> Option<bool> {
    // SAFETY: the query-only handle is closed on every successful-open path.
    let process = unsafe { OpenProcess(0x1000 | 0x0010_0000, 0, pid) };
    if process.is_null() {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(87) => Some(false), // ERROR_INVALID_PARAMETER: PID absent
            _ => None,
        };
    }
    // Waiting on the process object avoids mistaking an actual exit code 259
    // for STILL_ACTIVE, which GetExitCodeProcess alone cannot distinguish.
    let state = unsafe { WaitForSingleObject(process, 0) };
    unsafe {
        CloseHandle(process);
    }
    match state {
        0 => Some(false),
        258 => Some(true),
        _ => None,
    }
}

fn owner_descriptor(file: &std::fs::File) -> std::io::Result<Local> {
    let mut owner = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: file is held while querying owner and DACL; returned pointers live in descriptor.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            1,
            1 | 4,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = Local(descriptor);
    let user = current_user_sid()?;
    if unsafe { EqualSid(owner, user[0] as Handle) } == 0 {
        return Err(std::io::Error::other(
            "supervisor directory owner differs from current user",
        ));
    }
    Ok(descriptor)
}

fn private_dacl(file: &std::fs::File) -> std::io::Result<String> {
    let descriptor = owner_descriptor(file)?;
    let mut text = std::ptr::null_mut();
    let mut len = 0;
    if unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            1,
            4,
            &mut text,
            &mut len,
        )
    } == 0
    {
        return Err(last_error());
    }
    let allocation = Local(text.cast());
    let dacl = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len as usize) })
        .trim_end_matches('\0')
        .to_string();
    drop(allocation);

    Ok(dacl)
}

/// Access is decided by the binary ACE, independent of any SDDL spelling
/// Windows chooses for the account, control flags or access mask.
fn owner_only_acl(descriptor: &Local, user: Handle, directory: bool) -> std::io::Result<bool> {
    use windows_sys::Win32::Security::{
        GetAce, GetSecurityDescriptorDacl, IsValidAcl, ACCESS_ALLOWED_ACE, CONTAINER_INHERIT_ACE,
        INHERITED_ACE, OBJECT_INHERIT_ACE,
    };
    let (mut present, mut defaulted) = (0, 0);
    let mut acl = std::ptr::null_mut();
    let mut entry = std::ptr::null_mut();
    // SAFETY: descriptor was returned for the open handle by GetSecurityInfo.
    // The ACL and ACE are borrowed from it until all comparisons finish.
    unsafe {
        if GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut acl, &mut defaulted) == 0 {
            return Err(last_error());
        }
        if present == 0 || acl.is_null() || IsValidAcl(acl) == 0 || (*acl).AceCount != 1 {
            return Ok(false);
        }
        if GetAce(acl, 0, &mut entry) == 0 {
            return Err(last_error());
        }
        let header = &*entry.cast::<windows_sys::Win32::Security::ACE_HEADER>();
        if header.AceType != 0
            || usize::from(header.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>()
        {
            return Ok(false);
        }
        let ace = &*entry.cast::<ACCESS_ALLOWED_ACE>();
        let required_flags = if directory {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        if u32::from(header.AceFlags) & !INHERITED_ACE != required_flags || ace.Mask != 0x001f_01ff
        {
            return Ok(false);
        }
        Ok(EqualSid((&raw const ace.SidStart).cast_mut().cast(), user) != 0)
    }
}

// CreateDirectoryW has a shorter legacy limit than OpenOptions. Only extend
// validated drive paths whose components keep their meaning in verbatim syntax.
fn bot_directory_name(path: &Path) -> std::io::Result<Vec<u16>> {
    let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
    if name.len() >= 248 {
        let invalid = || std::io::Error::other("unsafe long Bot storage path");
        let normalized = std::path::absolute(path)?;
        if normalized.as_os_str() != path.as_os_str() {
            return Err(invalid());
        }
        for component in path.components() {
            if let std::path::Component::Normal(part) = component {
                let text = part.to_str().ok_or_else(invalid)?;
                let stem = text
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .trim_end()
                    .to_ascii_uppercase();
                if text.ends_with(['.', ' '])
                    || text.contains(':')
                    || matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                    || stem
                        .strip_prefix("COM")
                        .or_else(|| stem.strip_prefix("LPT"))
                        .is_some_and(|suffix| {
                            matches!(suffix.as_bytes(), [b'0'..=b'9'])
                                || matches!(suffix, "¹" | "²" | "³")
                        })
                {
                    return Err(invalid());
                }
            }
        }
        name.splice(..0, r"\\?\".encode_utf16());
    }
    name.push(0);
    Ok(name)
}

/// Create with a protected inheritable DACL, never repair an existing object.
/// Inspection is on a no-follow handle and rejects junctions as well as links.
pub fn bot_storage(path: &Path, create: bool, directory: bool) -> std::io::Result<(u32, u64)> {
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};
    if !path.is_absolute()
        || !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || path.as_os_str().encode_wide().any(|u| u == 0)
    {
        return Err(std::io::Error::other("unsafe Bot storage path"));
    }
    let user = current_user_sid()?;
    let sid = sid_string(user[0] as Handle)?;
    let private = format!("D:P(A;OICI;FA;;;{sid})");
    if create {
        let descriptor = descriptor_from_sddl(&format!("O:{sid}{private}"))?;
        let attributes = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: descriptor.0,
            inherit: 0,
        };
        let name = bot_directory_name(path)?;
        // SAFETY: descriptor and terminated path stay live through creation.
        if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } == 0 {
            let e = last_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.is_dir() != directory || meta.file_attributes() & 0x400 != 0 {
        return Err(std::io::Error::other("invalid Bot storage kind"));
    }
    let descriptor = owner_descriptor(&file)?;
    if owner_only_acl(&descriptor, user[0] as Handle, directory)? {
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file is still open and info has exactly the requested layout.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(last_error());
        }
        if !directory && info.nNumberOfLinks != 1 {
            return Err(std::io::Error::other("linked Bot file"));
        }
        return Ok((
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ));
    }
    Err(std::io::Error::other(
        "Bot storage permissions are not private",
    ))
}

#[cfg(test)]
mod private_bot_tests {
    use super::*;
    #[test]
    fn private_storage_is_inherited_without_repairing_shared_paths() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        let id = bot_storage(&path, true, true).unwrap();
        assert_eq!(id, bot_storage(&path, false, true).unwrap());
        let file = path.join("state");
        std::fs::write(&file, b"private").unwrap();
        bot_storage(&file, false, false).unwrap();
        assert!(bot_storage(&file, false, true).is_err());
        std::fs::hard_link(&file, path.join("other")).unwrap();
        assert!(bot_storage(&file, false, false).is_err());
        let shared = root.path().join("shared");
        create_test_directory_with_sddl_for_bot(&shared);
        assert!(bot_storage(&shared, true, true).is_err());
    }
    #[test]
    fn long_bot_storage_paths_retain_private_identity_and_reject_aliases() {
        let root = tempfile::tempdir().unwrap();
        let mut parent = root.path().to_owned();
        for _ in 0..5 {
            parent.push("a".repeat(64));
            let identity = bot_storage(&parent, true, true).unwrap();
            assert_eq!(identity, bot_storage(&parent, false, true).unwrap());
        }
        let file = parent.join("page");
        std::fs::write(&file, b"private").unwrap();
        bot_storage(&file, false, false).unwrap();
        for alias in ["..", "state.", "state ", "NUL.txt", "COM1", "x:stream"] {
            assert!(bot_storage(&parent.join(alias), true, true).is_err());
        }
    }
    fn create_test_directory_with_sddl_for_bot(path: &Path) {
        let descriptor = descriptor_from_sddl("D:P(A;;GA;;;WD)").unwrap();
        let attrs = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: descriptor.0,
            inherit: 0,
        };
        let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: both buffers are valid for this call.
        assert_ne!(unsafe { CreateDirectoryW(name.as_ptr(), &attrs) }, 0);
    }
}
