use std::env;
use std::time::Duration;

use crate::desktop::{ElevateOutcome, SudoDesktopSession};

pub const ELEVATE_WAIT_PID_ARG: &str = "--elevate-wait-pid";
pub const ELEVATE_WAIT_PID_ENV: &str = "ANYMACFS_ELEVATE_WAIT_PID";
pub const ENGINE_INSTANCE_MUTEX_NAME: &str = "Local\\io.anymacfs.desktop.engine.lock";

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns `true` when the current Windows process token is elevated (Administrator).
pub fn is_current_process_elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 || token.is_null() {
        return false;
    }
    let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut ret_len: u32 = 0;
    let ok_info = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    unsafe {
        CloseHandle(token);
    }
    ok_info != 0 && elev.TokenIsElevated != 0
}

pub fn is_privileged_user() -> bool {
    is_current_process_elevated()
}

pub fn should_split_sudo_desktop_session() -> Option<SudoDesktopSession> {
    None
}

pub fn can_elevate_via_pkexec() -> bool {
    !is_current_process_elevated()
}

pub fn notify_elevate_ready_from_env() {}

/// RAII guard for a Windows named mutex used to confirm primary desktop instance ownership
/// before starting `NativeEngineHandle`.
pub struct WindowsInstanceMutexGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// Win32 kernel mutex HANDLEs can be closed from any thread once ownership is not held.
unsafe impl Send for WindowsInstanceMutexGuard {}

impl Drop for WindowsInstanceMutexGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Attempts to acquire a named Windows mutex without taking ownership (`bInitialOwner = FALSE`).
/// Returns `Ok(Some(guard))` when this process created the mutex (primary instance),
/// `Ok(None)` when another process already holds it (`ERROR_ALREADY_EXISTS`),
/// or `Err(win32_error)` on unexpected failure.
pub fn try_acquire_engine_mutex(name: &str) -> Result<Option<WindowsInstanceMutexGuard>, u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name_w = to_wide_nul(name);
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name_w.as_ptr()) };
    if handle.is_null() {
        return Err(unsafe { GetLastError() });
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return Ok(None);
    }
    Ok(Some(WindowsInstanceMutexGuard { handle }))
}

/// Waits up to `timeout` for the previous unprivileged Windows process (`pid`) to exit
/// during UAC elevation handover so the new elevated instance does not collide with
/// the outgoing process's single-instance lock.
pub fn wait_for_elevate_parent_exit(pid: u32, timeout: Duration) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    if pid == 0 || pid == std::process::id() {
        return true;
    }
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return true;
    }
    let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
    let rc = unsafe { WaitForSingleObject(handle, ms) };
    unsafe { CloseHandle(handle) };
    rc == WAIT_OBJECT_0
}

pub fn build_elevated_runas_args(extra_args: &[String], parent_pid: u32) -> Vec<String> {
    let has_wait_pid = extra_args.iter().any(|a| {
        a == ELEVATE_WAIT_PID_ARG || a.starts_with(&format!("{ELEVATE_WAIT_PID_ARG}="))
    });
    let mut out = Vec::with_capacity(extra_args.len() + 1);
    if !has_wait_pid && parent_pid != 0 {
        out.push(format!("{ELEVATE_WAIT_PID_ARG}={parent_pid}"));
    }
    out.extend(extra_args.iter().cloned());
    out
}

fn quote_win_arg(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        for ch in arg.chars() {
            if ch == '"' {
                out.push_str("\\\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
        out
    } else {
        arg.to_string()
    }
}

fn shell_execute(verb: &str, file: &str, params: Option<&str>) -> Result<(), u32> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW};

    let verb_w = to_wide_nul(verb);
    let file_w = to_wide_nul(file);
    let params_w = params.map(to_wide_nul);

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.lpVerb = verb_w.as_ptr();
    info.lpFile = file_w.as_ptr();
    info.lpParameters = params_w
        .as_ref()
        .map_or(std::ptr::null(), |v| v.as_ptr());
    info.nShow = 1; // SW_SHOWNORMAL

    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok != 0 {
        Ok(())
    } else {
        Err(unsafe { GetLastError() })
    }
}

pub fn spawn_pkexec_elevated_self_and_wait_ready(
    extra_args: &[String],
    _timeout: Duration,
) -> ElevateOutcome {
    let exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => return ElevateOutcome::Failed(format!("failed to resolve current exe: {e}")),
    };
    let effective_args = build_elevated_runas_args(extra_args, std::process::id());
    let joined_args = effective_args
        .iter()
        .map(|a| quote_win_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let params = (!joined_args.is_empty()).then_some(joined_args.as_str());

    match shell_execute("runas", &exe.to_string_lossy(), params) {
        Ok(()) => ElevateOutcome::Launched,
        Err(1223) => ElevateOutcome::Cancelled, // ERROR_CANCELLED
        Err(code) => ElevateOutcome::Failed(format!("ShellExecuteExW(runas) failed with error {code}")),
    }
}

#[allow(dead_code)]
pub fn spawn_pkexec_elevated_self(extra_args: &[String]) -> Result<(), String> {
    match spawn_pkexec_elevated_self_and_wait_ready(extra_args, Duration::from_secs(120)) {
        ElevateOutcome::Launched => Ok(()),
        ElevateOutcome::Cancelled => Err("UAC elevation cancelled".to_string()),
        ElevateOutcome::Failed(msg) => Err(msg),
    }
}

pub fn launch_desktop_ui_or_browser(
    api_url: &str,
    api_token: Option<&str>,
    _force_browser: bool,
) -> Result<(), String> {
    let base = api_url.trim_end_matches('/');
    let url = match api_token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(tok) => format!("{base}/?token={tok}"),
        None => base.to_string(),
    };
    open_in_desktop_session(&url)
}

pub fn open_in_desktop_session(target: &str) -> Result<(), String> {
    shell_execute("open", target, None)
        .map_err(|code| format!("ShellExecuteExW(open, {target}) failed with error {code}"))
}

/// Best-effort focus/restore an existing AnyMacFS desktop window when a secondary instance
/// detects the single-instance mutex is already held.
pub fn focus_existing_window(title: &str) -> bool {
    const SW_RESTORE: i32 = 9;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn FindWindowW(lpClassName: *const u16, lpWindowName: *const u16) -> *mut std::ffi::c_void;
        fn ShowWindow(hWnd: *mut std::ffi::c_void, nCmdShow: i32) -> i32;
        fn SetForegroundWindow(hWnd: *mut std::ffi::c_void) -> i32;
    }

    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wide.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
        true
    }
}

pub fn collect_desktop_env_pairs() -> Vec<String> {
    let mut out = Vec::new();
    for key in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "CACHE_DIR", "RUN_DIR"] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push(format!("{key}={trimmed}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_elevated_runas_args_prepends_parent_pid_once() {
        let args = build_elevated_runas_args(&["--tray".to_string()], 4321);
        assert_eq!(args, vec!["--elevate-wait-pid=4321", "--tray"]);

        let existing = build_elevated_runas_args(
            &["--elevate-wait-pid=999".to_string(), "--tray".to_string()],
            4321,
        );
        assert_eq!(existing, vec!["--elevate-wait-pid=999", "--tray"]);
    }

    #[test]
    fn quote_win_arg_escapes_spaces_and_quotes() {
        assert_eq!(quote_win_arg("--elevate-wait-pid=123"), "--elevate-wait-pid=123");
        assert_eq!(quote_win_arg("C:\\My Dir"), "\"C:\\My Dir\"");
        assert_eq!(quote_win_arg("a\"b"), "\"a\\\"b\"");
    }
}
