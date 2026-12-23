use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult, ErrorCode};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessIdentity {
    pub pid: u32,
    pub started_at: String,
    pub executable_path: String,
    pub args: Vec<String>,
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn normalize_path_str(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            normalize_lexical(path)
        } else if let Ok(cwd) = std::env::current_dir() {
            normalize_lexical(&cwd.join(path))
        } else {
            normalize_lexical(path)
        }
    });
    let s = resolved.to_string_lossy();
    #[cfg(windows)]
    {
        let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
        trimmed.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    normalize_path_str(a) == normalize_path_str(b)
}

pub fn split_command_line(command: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in command.chars() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

pub fn process_uses_directory(identity: &ProcessIdentity, directory: &Path) -> bool {
    let Some(dir_arg) = identity
        .args
        .iter()
        .find_map(|a| a.strip_prefix("--user-data-dir="))
    else {
        return false;
    };
    if dir_arg.is_empty() {
        return false;
    }
    let has_child_type = identity.args.iter().any(|a| a.starts_with("--type="));
    !has_child_type && same_path(Path::new(dir_arg), directory)
}

pub fn matches_identity(
    current: Option<&ProcessIdentity>,
    expected: &ProcessIdentity,
    directory: &Path,
) -> bool {
    let Some(cur) = current else {
        return false;
    };
    cur.pid == expected.pid
        && cur.started_at == expected.started_at
        && same_path(Path::new(&cur.executable_path), Path::new(&expected.executable_path))
        && process_uses_directory(cur, directory)
}

/// Parses Chromium's `SingletonLock` symlink target (`<hostname>-<pid>`) on Linux.
pub fn parse_singleton_lock_pid(target: &Path) -> Option<u32> {
    let s = target.to_str()?;
    let (_, pid_str) = s.rsplit_once('-')?;
    let pid = pid_str.parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

#[cfg(target_os = "linux")]
pub async fn inspect_process(pid: u32) -> AppResult<Option<ProcessIdentity>> {
    if pid == 0 {
        return Ok(None);
    }
    let pid_copy = pid;
    tokio::task::spawn_blocking(move || inspect_process_linux(pid_copy))
        .await
        .map_err(|err| AppError::internal(format!("Falha ao inspecionar processo: {err}")))?
}

#[cfg(target_os = "linux")]
fn inspect_process_linux(pid: u32) -> AppResult<Option<ProcessIdentity>> {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let cmdline_bytes = match std::fs::read(proc_dir.join("cmdline")) {
        Ok(b) => b,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e.into()),
    };
    let stat = match std::fs::read_to_string(proc_dir.join("stat")) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e.into()),
    };
    let exe_path = match std::fs::read_link(proc_dir.join("exe")) {
        Ok(p) => p,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e.into()),
    };

    let Some(rparen) = stat.rfind(')') else {
        return Ok(None);
    };
    let after = stat.get(rparen + 2..).unwrap_or("");
    let fields: Vec<&str> = after.split_whitespace().collect();
    // Field 22 in /proc/[pid]/stat (0-indexed from field 3 = 19) is starttime.
    let Some(started_at) = fields.get(19).map(|s| (*s).to_string()) else {
        return Ok(None);
    };

    let args: Vec<String> = cmdline_bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();

    Ok(Some(ProcessIdentity {
        pid,
        started_at,
        executable_path: exe_path.to_string_lossy().into_owned(),
        args,
    }))
}

#[cfg(target_os = "linux")]
pub async fn find_processes(directory: &Path) -> AppResult<Vec<ProcessIdentity>> {
    let dir = directory.to_path_buf();
    tokio::task::spawn_blocking(move || find_processes_linux(&dir))
        .await
        .map_err(|err| AppError::internal(format!("Falha ao procurar processos: {err}")))?
}

#[cfg(target_os = "linux")]
fn find_processes_linux(directory: &Path) -> AppResult<Vec<ProcessIdentity>> {
    // O(1) fast path via SingletonLock (<hostname>-<pid>)
    if let Ok(target) = std::fs::read_link(directory.join("SingletonLock")) {
        if let Some(pid) = parse_singleton_lock_pid(&target) {
            if let Ok(Some(identity)) = inspect_process_linux(pid) {
                if process_uses_directory(&identity, directory) {
                    return Ok(vec![identity]);
                }
            }
        }
    }

    // Fallback: scan /proc if SingletonLock wasn't present or stale
    let mut result = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Ok(result);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if let Ok(Some(identity)) = inspect_process_linux(pid) {
            if process_uses_directory(&identity, directory) {
                result.push(identity);
            }
        }
    }
    Ok(result)
}

#[cfg(target_os = "linux")]
pub async fn assert_directory_idle(directory: &Path) -> AppResult<()> {
    if !directory.exists() {
        return Ok(());
    }
    // O(1) SingletonLock check
    let lock_path = directory.join("SingletonLock");
    match std::fs::read_link(&lock_path) {
        Ok(target) => {
            if let Some(pid) = parse_singleton_lock_pid(&target) {
                if let Some(identity) = inspect_process(pid).await? {
                    if process_uses_directory(&identity, directory) {
                        return Err(AppError::new(
                            ErrorCode::ProfileInUse,
                            "Esta pasta já está aberta em outro processo",
                        ));
                    }
                }
                return Ok(());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(_) => {}
    }
    if !find_processes(directory).await?.is_empty() {
        return Err(AppError::new(
            ErrorCode::ProfileInUse,
            "Esta pasta já está aberta em outro processo",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub async fn terminate_owned_process(
    identity: &ProcessIdentity,
    directory: &Path,
) -> AppResult<()> {
    if !identity_still_matches(identity, directory).await? {
        return Ok(());
    }
    let pid = identity.pid as libc::pid_t;
    let rc = unsafe { libc::kill(pid, libc::SIGKILL) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.into());
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_SHARING_VIOLATION, FILETIME, GENERIC_READ,
        GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    const PROCESS_COMMAND_LINE_INFORMATION: i32 = 60;

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            process_handle: HANDLE,
            process_information_class: i32,
            process_information: *mut core::ffi::c_void,
            process_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    fn to_wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// O(1) lockfile check via CreateFileW with FILE_SHARE_NONE (0).
    /// Returns `Some(true)` if locked by another process, `Some(false)` if idle/absent, `None` if inconclusive.
    pub fn is_lockfile_held(directory: &Path) -> Option<bool> {
        let lockfile = directory.join("lockfile");
        if !lockfile.exists() {
            return Some(false);
        }
        let wide = to_wide(lockfile.as_os_str());
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                core::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                0 as HANDLE,
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(handle) };
            return Some(false);
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_SHARING_VIOLATION {
            Some(true)
        } else {
            None
        }
    }

    fn query_command_line(handle: HANDLE) -> Option<String> {
        let mut needed: u32 = 0;
        unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION,
                core::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 || needed > (1 << 20) {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let mut out_len: u32 = 0;
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                needed,
                &mut out_len,
            )
        };
        if status != 0 {
            return None;
        }
        if buf.len() < core::mem::size_of::<UnicodeString>() {
            return None;
        }
        let us = unsafe { &*(buf.as_ptr() as *const UnicodeString) };
        if us.buffer.is_null() {
            return if us.length == 0 {
                Some(String::new())
            } else {
                None
            };
        }
        let char_len = (us.length as usize) / 2;
        let slice = unsafe { core::slice::from_raw_parts(us.buffer, char_len) };
        Some(String::from_utf16_lossy(slice))
    }

    fn query_exe_path(handle: HANDLE) -> Option<String> {
        let mut buf = vec![0u16; 32768];
        let mut size = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
        if ok == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    }

    fn query_started_at(handle: HANDLE) -> Option<String> {
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = creation;
        let mut kernel = creation;
        let mut user = creation;
        let ok = unsafe {
            GetProcessTimes(
                handle,
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        let ft = ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64);
        Some(ft.to_string())
    }

    pub fn inspect_process_win(pid: u32) -> Option<ProcessIdentity> {
        if pid == 0 {
            return None;
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let result = (|| {
            let cmdline = query_command_line(handle)?;
            let exe = query_exe_path(handle)?;
            let started_at = query_started_at(handle)?;
            Some(ProcessIdentity {
                pid,
                started_at,
                executable_path: exe,
                args: split_command_line(&cmdline),
            })
        })();
        unsafe { CloseHandle(handle) };
        result
    }

    pub fn find_processes_win(directory: &Path) -> Vec<ProcessIdentity> {
        if matches!(is_lockfile_held(directory), Some(false)) {
            return Vec::new();
        }
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = unsafe { core::mem::zeroed() };
        entry.dwSize = core::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut matches = Vec::new();
        let mut has_next = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        while has_next {
            let pid = entry.th32ProcessID;
            if let Some(identity) = inspect_process_win(pid) {
                if process_uses_directory(&identity, directory) {
                    matches.push(identity);
                }
            }
            has_next = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        unsafe { CloseHandle(snapshot) };
        matches
    }

    pub fn terminate_pid(pid: u32) -> AppResult<()> {
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Ok(());
        }
        let ok = unsafe { TerminateProcess(handle, 1) };
        unsafe { CloseHandle(handle) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(err.into());
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub async fn inspect_process(pid: u32) -> AppResult<Option<ProcessIdentity>> {
    tokio::task::spawn_blocking(move || win_impl::inspect_process_win(pid))
        .await
        .map_err(|err| AppError::internal(format!("Falha ao inspecionar processo: {err}")))
}

#[cfg(target_os = "windows")]
pub async fn find_processes(directory: &Path) -> AppResult<Vec<ProcessIdentity>> {
    let dir = directory.to_path_buf();
    tokio::task::spawn_blocking(move || win_impl::find_processes_win(&dir))
        .await
        .map_err(|err| AppError::internal(format!("Falha ao procurar processos: {err}")))
}

#[cfg(target_os = "windows")]
pub async fn assert_directory_idle(directory: &Path) -> AppResult<()> {
    if !directory.exists() {
        return Ok(());
    }
    let dir = directory.to_path_buf();
    let held = tokio::task::spawn_blocking(move || win_impl::is_lockfile_held(&dir))
        .await
        .map_err(|err| AppError::internal(format!("Falha ao verificar lockfile: {err}")))?;
    match held {
        Some(false) => Ok(()),
        Some(true) => Err(AppError::new(
            ErrorCode::ProfileInUse,
            "Esta pasta já está aberta em outro processo",
        )),
        None => {
            if !find_processes(directory).await?.is_empty() {
                return Err(AppError::new(
                    ErrorCode::ProfileInUse,
                    "Esta pasta já está aberta em outro processo",
                ));
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
pub async fn terminate_owned_process(
    identity: &ProcessIdentity,
    directory: &Path,
) -> AppResult<()> {
    if !identity_still_matches(identity, directory).await? {
        return Ok(());
    }
    let pid = identity.pid;
    tokio::task::spawn_blocking(move || win_impl::terminate_pid(pid))
        .await
        .map_err(|err| AppError::internal(format!("Falha ao encerrar processo: {err}")))?
}

#[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
pub async fn inspect_process(_pid: u32) -> AppResult<Option<ProcessIdentity>> {
    Ok(None)
}

#[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
pub async fn find_processes(_directory: &Path) -> AppResult<Vec<ProcessIdentity>> {
    Ok(Vec::new())
}

#[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
pub async fn assert_directory_idle(_directory: &Path) -> AppResult<()> {
    Ok(())
}

#[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
pub async fn terminate_owned_process(
    _identity: &ProcessIdentity,
    _directory: &Path,
) -> AppResult<()> {
    Ok(())
}

pub async fn identity_still_matches(
    identity: &ProcessIdentity,
    directory: &Path,
) -> AppResult<bool> {
    let current = inspect_process(identity.pid).await?;
    Ok(matches_identity(current.as_ref(), identity, directory))
}

pub async fn wait_for_exit(
    identity: &ProcessIdentity,
    directory: &Path,
    timeout_ms: u64,
) -> AppResult<bool> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if !identity_still_matches(identity, directory).await? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}
