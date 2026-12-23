//! One restricted shell per invocation. This runs before the Bridge starts any
//! threads. No workspace ACL, network capability or ambient credentials are granted.
#![allow(unsafe_code)]
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::{
    io,
    mem::{size_of, size_of_val},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    },
    Security::{
        FreeSid,
        Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        SECURITY_CAPABILITIES,
    },
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        JobObjects::*,
        SystemInformation::GetSystemDirectoryW,
        Threading::*,
    },
};

struct Profile {
    name: Vec<u16>,
    sid: *mut std::ffi::c_void,
}
impl Drop for Profile {
    fn drop(&mut self) {
        // SAFETY: CreateAppContainerProfile uniquely allocated this SID.
        unsafe {
            FreeSid(self.sid);
            DeleteAppContainerProfile(self.name.as_ptr());
        }
    }
}
struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the backing buffer outlives this guard.
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

// Windows resolves the AppContainer profile under LOCALAPPDATA during
// CreateProcessW. Its absence can fail process creation with error 203.
pub(crate) fn local_app_data() -> io::Result<String> {
    use std::path::{Component, Path, Prefix};

    let value =
        std::env::var("LOCALAPPDATA").map_err(|_| io::Error::other("missing LOCALAPPDATA"))?;
    let path = Path::new(&value);
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    {
        return Err(io::Error::other("invalid LOCALAPPDATA"));
    }
    Ok(value)
}

fn shell_environment(local: &str, dir: &str, root: &str) -> Vec<u16> {
    // Sorted entries, each NUL terminated. wide adds the final block terminator.
    wide(&format!(
        "LOCALAPPDATA={local}\0PATH={dir}\0SystemRoot={root}\0WINDIR={root}\0"
    ))
}

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn command_argument(text: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in text.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        let count = if c == '"' { 2 * slashes + 1 } else { slashes };
        out.extend(std::iter::repeat_n('\\', count));
        slashes = 0;
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// Called only in the single-purpose child. The job joins the process at
/// creation, so cancellation never leaves a window with an unowned child.
pub fn run(script: &str) -> io::Result<u32> {
    if script.contains('\0') {
        return Err(io::Error::other("invalid command"));
    }
    let name = wide(&format!(
        "{}.Bot.{}",
        branding::PRODUCT_NAME,
        super::supervisor_native::random_nonce()?
    ));
    let mut sid = null_mut();
    // SAFETY: all strings are NUL-terminated. SECURITY_CAPABILITIES and both
    // handle arrays remain in scope through CreateProcessW. All handles except
    // the inherited standard streams are owned by this short-lived supervisor.
    unsafe {
        let hr = CreateAppContainerProfile(
            name.as_ptr(),
            name.as_ptr(),
            name.as_ptr(),
            null(),
            0,
            &mut sid,
        );
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
        let profile = Profile { name, sid };
        let caps = SECURITY_CAPABILITIES {
            AppContainerSid: profile.sid,
            ..Default::default()
        };
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _job = OwnedHandle::from_raw_handle(job);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        checked(SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ))?;
        let streams = [
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        ];
        for h in streams {
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return Err(io::Error::other("missing isolated stdio"));
            }
            checked(SetHandleInformation(
                h,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
        }
        let mut n = 0;
        InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut n);
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; n.div_ceil(size_of::<usize>())];
        let list = buffer.as_mut_ptr().cast();
        checked(InitializeProcThreadAttributeList(list, 3, 0, &mut n))?;
        let _attributes = Attributes(list);
        let jobs: [HANDLE; 1] = [job];
        for (kind, value, len) in [
            (
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                streams.as_ptr().cast(),
                size_of_val(&streams),
            ),
            (
                PROC_THREAD_ATTRIBUTE_JOB_LIST,
                jobs.as_ptr().cast(),
                size_of_val(&jobs),
            ),
            (
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                (&raw const caps).cast(),
                size_of_val(&caps),
            ),
        ] {
            checked(UpdateProcThreadAttribute(
                list,
                0,
                kind as usize,
                value,
                len,
                null_mut(),
                null(),
            ))?;
        }
        let mut start = STARTUPINFOEXW::default();
        start.StartupInfo.cb = size_of_val(&start) as u32;
        start.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            start.StartupInfo.hStdInput,
            start.StartupInfo.hStdOutput,
            start.StartupInfo.hStdError,
        ] = streams;
        start.lpAttributeList = list;
        let mut system = [0u16; 1024];
        let size = GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) as usize;
        if size == 0 || size >= system.len() {
            return Err(io::Error::other("missing system directory"));
        }
        let dir = String::from_utf16(&system[..size]).map_err(io::Error::other)?;
        let root = dir
            .rsplit_once('\\')
            .ok_or_else(|| io::Error::other("invalid system path"))?
            .0;
        let exe = wide(&format!(r"{dir}\WindowsPowerShell\v1.0\powershell.exe"));
        let mut line = wide(&format!(
            "powershell.exe -NoLogo -NoProfile -NonInteractive -Command {}",
            command_argument(script)
        ));
        let env = shell_environment(&local_app_data()?, &dir, root);
        let mut child = PROCESS_INFORMATION::default();
        checked(CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_SUSPENDED,
            env.as_ptr().cast(),
            system.as_ptr(),
            &start.StartupInfo,
            &mut child,
        ))?;
        let _thread = OwnedHandle::from_raw_handle(child.hThread);
        let _process = OwnedHandle::from_raw_handle(child.hProcess);
        // No script runs before we independently verify both boundaries.
        let mut assigned = 0;
        checked(IsProcessInJob(child.hProcess, job, &mut assigned))?;
        let mut token = null_mut();
        checked(OpenProcessToken(
            child.hProcess,
            windows_sys::Win32::Security::TOKEN_QUERY,
            &mut token,
        ))?;
        let _token = OwnedHandle::from_raw_handle(token);
        let mut isolated = 0u32;
        let mut returned = 0;
        checked(windows_sys::Win32::Security::GetTokenInformation(
            token,
            windows_sys::Win32::Security::TokenIsAppContainer,
            (&raw mut isolated).cast(),
            size_of::<u32>() as u32,
            &mut returned,
        ))?;
        if assigned == 0 || isolated != 1 || returned != size_of::<u32>() as u32 {
            TerminateProcess(child.hProcess, 1);
            return Err(io::Error::other(
                "Windows Bot isolation verification failed",
            ));
        }
        if ResumeThread(child.hThread) != 1 {
            return Err(io::Error::other("isolated process did not resume"));
        }

        if WaitForSingleObject(child.hProcess, 600_000) != WAIT_OBJECT_0 {
            return Err(io::Error::other("isolated shell did not complete"));
        }
        let mut code = 0;
        checked(GetExitCodeProcess(child.hProcess, &mut code))?;
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_environment_only_includes_app_container_and_system_paths() {
        let block = shell_environment(r"C:\用户\Local", r"C:\Windows\System32", r"C:\Windows");
        let text = String::from_utf16(&block).unwrap();
        assert_eq!(
            text.split('\0').collect::<Vec<_>>(),
            [
                r"LOCALAPPDATA=C:\用户\Local",
                r"PATH=C:\Windows\System32",
                r"SystemRoot=C:\Windows",
                r"WINDIR=C:\Windows",
                "",
                "",
            ]
        );
    }
}
