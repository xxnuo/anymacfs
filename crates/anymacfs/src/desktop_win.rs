pub const ENGINE_INSTANCE_MUTEX_NAME: &str = "Local\\io.anymacfs.desktop.engine.lock";
pub const ENGINE_ACTIVATE_EVENT_NAME: &str = "Local\\io.anymacfs.desktop.activate.event";

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns `true` when the current Windows process token is elevated (Administrator or SYSTEM).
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

/// RAII guard for the Windows named mutex used to confirm primary desktop UI instance ownership.
pub struct WindowsInstanceMutexGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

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
/// `Ok(None)` when another process already holds it, or `Err(win32_error)` on unexpected failure.
pub fn try_acquire_engine_mutex(name: &str) -> Result<Option<WindowsInstanceMutexGuard>, u32> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name_w = to_wide_nul(name);
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name_w.as_ptr()) };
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
    Ok(Some(WindowsInstanceMutexGuard { handle }))
}

/// Signals the running primary AnyMacFS desktop UI instance to show/focus its main window.
pub fn signal_existing_instance_activate() -> bool {
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};

    let name_w = to_wide_nul(ENGINE_ACTIVATE_EVENT_NAME);
    let h = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name_w.as_ptr()) };
    if h.is_null() {
        return false;
    }
    let ok = unsafe { SetEvent(h) } != 0;
    unsafe { CloseHandle(h) };
    ok
}

/// Spawns a background thread listening for single-instance `Activate` events.
pub fn spawn_instance_activate_listener<F>(on_activate: F)
where
    F: Fn() + Send + 'static,
{
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

    let _ = std::thread::Builder::new()
        .name("anymacfs-win-ipc-activate".to_string())
        .spawn(move || {
            let act_w = to_wide_nul(ENGINE_ACTIVATE_EVENT_NAME);
            let h_act: HANDLE = unsafe { CreateEventW(std::ptr::null(), 0, 0, act_w.as_ptr()) };
            if h_act.is_null() {
                return;
            }
            while unsafe { WaitForSingleObject(h_act, INFINITE) } == WAIT_OBJECT_0 {
                on_activate();
            }
            unsafe {
                CloseHandle(h_act);
            }
        });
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

/// Best-effort focus/restore the current process's real, ALREADY-VISIBLE top-level main UI window.
///
/// Never calls `ShowWindow` on invisible `nsh` host windows (`IsWindowVisible(hwnd) == 0`).
/// Note: `nsh >= 0.11.1` renders its visible DirectComposition main window with
/// `WS_EX_NOREDIRECTIONBITMAP`, so we filter strictly by process ID, visibility, unowned
/// top-level status, non-trivial bounds (or iconic state), and exact window title.
pub fn focus_own_visible_main_window(title: &str) -> bool {
    const SW_RESTORE: i32 = 9;
    const GW_OWNER: u32 = 4;

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            lpEnumFunc: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32,
            lParam: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hWnd: *mut std::ffi::c_void, lpdwProcessId: *mut u32) -> u32;
        fn IsWindowVisible(hWnd: *mut std::ffi::c_void) -> i32;
        fn IsIconic(hWnd: *mut std::ffi::c_void) -> i32;
        fn GetWindow(hWnd: *mut std::ffi::c_void, uCmd: u32) -> *mut std::ffi::c_void;
        fn GetWindowRect(hWnd: *mut std::ffi::c_void, lpRect: *mut Rect) -> i32;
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
        if !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null() {
            return 1;
        }
        if unsafe { IsIconic(hwnd) } == 0 {
            let mut rect = Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
                return 1;
            }
            if (rect.right - rect.left) <= 100 || (rect.bottom - rect.top) <= 100 {
                return 1;
            }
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
