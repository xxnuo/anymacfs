use std::env;
use std::time::Duration;

use crate::desktop::{ElevateOutcome, SudoDesktopSession};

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
    let joined_args = extra_args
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
