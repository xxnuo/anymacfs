use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use crate::desktop::{ElevateOutcome, SudoDesktopSession};

pub const ELEVATE_WAIT_PID_ARG: &str = "--elevate-wait-pid";
pub const ELEVATE_WAIT_PID_ENV: &str = "ANYMACFS_ELEVATE_WAIT_PID";
pub const ENGINE_INSTANCE_MUTEX_NAME: &str = "Local\\io.anymacfs.desktop.engine.lock";
pub const ENGINE_ACTIVATE_EVENT_NAME: &str = "Local\\io.anymacfs.desktop.activate.event";
pub const ENGINE_TAKEOVER_QUIT_EVENT_NAME: &str = "Local\\io.anymacfs.desktop.takeover.event";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WindowsInstanceInfo {
    pub pid: u32,
    pub elevated: bool,
}

fn instance_info_path() -> Option<PathBuf> {
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| env::var_os("TEMP").map(PathBuf::from))?;
    Some(base.join("AnyMacFS").join("run").join("desktop-instance.json"))
}

pub fn write_running_instance_info(pid: u32, elevated: bool) {
    let Some(path) = instance_info_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let info = WindowsInstanceInfo { pid, elevated };
    if let Ok(bytes) = serde_json::to_vec(&info) {
        let _ = fs::write(&path, bytes);
    }
}

pub fn clear_running_instance_info_if_self() {
    let Some(path) = instance_info_path() else {
        return;
    };
    if let Ok(bytes) = fs::read(&path) {
        if let Ok(info) = serde_json::from_slice::<WindowsInstanceInfo>(&bytes) {
            if info.pid == std::process::id() {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

pub fn read_running_instance_info() -> Option<WindowsInstanceInfo> {
    let path = instance_info_path()?;
    let bytes = fs::read(&path).ok()?;
    let info: WindowsInstanceInfo = serde_json::from_slice(&bytes).ok()?;
    if info.pid == 0 {
        return None;
    }
    Some(info)
}

/// Builds a `SECURITY_ATTRIBUTES` allowing medium-integrity processes of the same interactive
/// user session to open/signal kernel objects (Mutex/Event) created by an elevated Admin process.
struct WinSecurityAttrs {
    sd: *mut std::ffi::c_void,
    sa: windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
}

impl WinSecurityAttrs {
    fn medium_integrity_user() -> Option<Self> {
        const SDDL_REVISION_1: u32 = 1;
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                StringSecurityDescriptor: *const u16,
                StringSDRevision: u32,
                SecurityDescriptor: *mut *mut std::ffi::c_void,
                SecurityDescriptorSize: *mut u32,
            ) -> i32;
        }
        // Authenticated Users + Admins + SYSTEM full access, Medium mandatory label (ME)
        // so non-elevated desktop launches can signal ActivateEvent on an elevated instance.
        let sddl = to_wide_nul("D:(A;;GA;;;AU)(A;;GA;;;BA)(A;;GA;;;SY)S:(ML;;NW;;;ME)");
        let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return None;
        }
        let sa = windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>()
                as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        Some(Self { sd, sa })
    }

    fn as_ptr(&self) -> *const windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        &self.sa
    }
}

impl Drop for WinSecurityAttrs {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            unsafe {
                let _ = windows_sys::Win32::Foundation::LocalFree(self.sd);
            }
            self.sd = std::ptr::null_mut();
        }
    }
}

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
        clear_running_instance_info_if_self();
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
/// `Ok(None)` when another process already holds it (`ERROR_ALREADY_EXISTS` or
/// `ERROR_ACCESS_DENIED` when held by an elevated instance),
/// or `Err(win32_error)` on unexpected failure.
pub fn try_acquire_engine_mutex(name: &str) -> Result<Option<WindowsInstanceMutexGuard>, u32> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name_w = to_wide_nul(name);
    let sec = WinSecurityAttrs::medium_integrity_user();
    let sa_ptr = sec.as_ref().map_or(std::ptr::null(), WinSecurityAttrs::as_ptr);
    let handle = unsafe { CreateMutexW(sa_ptr, 0, name_w.as_ptr()) };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        if err == ERROR_ACCESS_DENIED {
            return Ok(None);
        }
        return Err(err);
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return Ok(None);
    }
    write_running_instance_info(std::process::id(), is_current_process_elevated());
    Ok(Some(WindowsInstanceMutexGuard { handle }))
}

fn signal_named_event(name: &str) -> bool {
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};

    let name_w = to_wide_nul(name);
    let h = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name_w.as_ptr()) };
    if h.is_null() {
        return false;
    }
    let ok = unsafe { SetEvent(h) } != 0;
    unsafe { CloseHandle(h) };
    ok
}

/// Signals the running primary AnyMacFS instance to show/focus its real main UI window.
pub fn signal_existing_instance_activate() -> bool {
    signal_named_event(ENGINE_ACTIVATE_EVENT_NAME)
}

/// Signals an existing unprivileged primary instance to cleanly quit so an elevated
/// Administrator instance can take over ownership seamlessly.
pub fn signal_existing_instance_takeover_quit() -> bool {
    signal_named_event(ENGINE_TAKEOVER_QUIT_EVENT_NAME)
}

/// Spawns a background daemon thread listening for cross-process Activate and TakeoverQuit
/// events. Uses medium-integrity SDDL so non-elevated launches can signal an elevated primary.
pub fn spawn_instance_event_listener<F1, F2>(on_activate: F1, on_takeover_quit: F2)
where
    F1: Fn() + Send + 'static,
    F2: Fn() + Send + 'static,
{
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects, INFINITE};

    let _ = std::thread::Builder::new()
        .name("anymacfs-win-ipc-events".to_string())
        .spawn(move || {
            let sec = WinSecurityAttrs::medium_integrity_user();
            let sa_ptr = sec.as_ref().map_or(std::ptr::null(), WinSecurityAttrs::as_ptr);
            let act_w = to_wide_nul(ENGINE_ACTIVATE_EVENT_NAME);
            let quit_w = to_wide_nul(ENGINE_TAKEOVER_QUIT_EVENT_NAME);

            let h_act: HANDLE = unsafe { CreateEventW(sa_ptr, 0, 0, act_w.as_ptr()) };
            let h_quit: HANDLE = unsafe { CreateEventW(sa_ptr, 0, 0, quit_w.as_ptr()) };
            if h_act.is_null() || h_quit.is_null() {
                if !h_act.is_null() {
                    unsafe { CloseHandle(h_act) };
                }
                if !h_quit.is_null() {
                    unsafe { CloseHandle(h_quit) };
                }
                return;
            }
            let handles = [h_act, h_quit];
            loop {
                let rc = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                if rc == WAIT_OBJECT_0 {
                    on_activate();
                } else if rc == WAIT_OBJECT_0 + 1 {
                    on_takeover_quit();
                    break;
                } else {
                    break;
                }
            }
            unsafe {
                CloseHandle(h_act);
                CloseHandle(h_quit);
            }
        });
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

/// Best-effort focus/restore the current process's real, ALREADY-VISIBLE main UI window.
/// Never calls `ShowWindow` on hidden `nsh` host windows (which carry `WS_EX_NOREDIRECTIONBITMAP`
/// and render solid white if forcibly shown).
pub fn focus_own_visible_main_window(title: &str) -> bool {
    const SW_RESTORE: i32 = 9;
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_NOREDIRECTIONBITMAP: u32 = 0x0020_0000;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            lpEnumFunc: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32,
            lParam: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hWnd: *mut std::ffi::c_void, lpdwProcessId: *mut u32) -> u32;
        fn IsWindowVisible(hWnd: *mut std::ffi::c_void) -> i32;
        fn IsIconic(hWnd: *mut std::ffi::c_void) -> i32;
        fn GetWindowLongW(hWnd: *mut std::ffi::c_void, nIndex: i32) -> i32;
        fn GetWindowTextW(hWnd: *mut std::ffi::c_void, lpString: *mut u16, nMaxCount: i32) -> i32;
        fn ShowWindow(hWnd: *mut std::ffi::c_void, nCmdShow: i32) -> i32;
        fn SetForegroundWindow(hWnd: *mut std::ffi::c_void) -> i32;
    }

    struct SearchCtx {
        target_pid: u32,
        target_title: String,
        found: *mut std::ffi::c_void,
    }

    unsafe extern "system" fn enum_cb(hwnd: *mut std::ffi::c_void, lparam: isize) -> i32 {
        let ctx = unsafe { &mut *(lparam as *mut SearchCtx) };
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid != ctx.target_pid {
            return 1;
        }
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let exstyle = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (exstyle & WS_EX_NOREDIRECTIONBITMAP) != 0 {
            return 1;
        }
        let mut buf = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len > 0 {
            let text = String::from_utf16_lossy(&buf[..len as usize]);
            if text == ctx.target_title {
                ctx.found = hwnd;
                return 0;
            }
        }
        1
    }

    let mut ctx = SearchCtx {
        target_pid: std::process::id(),
        target_title: title.to_string(),
        found: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(enum_cb, (&mut ctx as *mut SearchCtx) as isize);
    }
    if ctx.found.is_null() {
        return false;
    }
    unsafe {
        if IsIconic(ctx.found) != 0 {
            let _ = ShowWindow(ctx.found, SW_RESTORE);
        }
        let _ = SetForegroundWindow(ctx.found);
    }
    true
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
