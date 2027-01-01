use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendMode {
    Daemon,
    InProcess,
    Http,
}

#[derive(Debug, Clone)]
pub struct BackendReply {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

pub trait NativeBackend: Send + Sync + 'static {
    fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Vec<u8>,
    ) -> Result<BackendReply, String>;

    fn open_path(&self, _path: &str) -> Result<(), String> {
        Err("unsupported".into())
    }

    fn backend_mode(&self) -> BackendMode {
        BackendMode::Http
    }

    fn try_reconnect_daemon(&self) -> Result<bool, String> {
        Ok(false)
    }

    fn shutdown(&self) {}
}

type QuitHook = Box<dyn Fn() + Send + Sync + 'static>;
type TrayInteractionHook = Arc<dyn Fn() + Send + Sync + 'static>;

static NATIVE_BACKEND: RwLock<Option<Arc<dyn NativeBackend>>> = RwLock::new(None);
static STARTUP_MINIMIZED: AtomicBool = AtomicBool::new(false);
static QUIT_HOOK: Mutex<Option<QuitHook>> = Mutex::new(None);
static TRAY_INTERACTION_HOOK: Mutex<Option<TrayInteractionHook>> = Mutex::new(None);
static ACTIVATE_SEQ: AtomicU64 = AtomicU64::new(0);
static ACTIVATE_SHOW_TRAY: AtomicBool = AtomicBool::new(false);

pub fn register_native_backend(backend: Arc<dyn NativeBackend>) {
    if let Ok(mut slot) = NATIVE_BACKEND.write() {
        *slot = Some(backend);
    }
}

pub fn native_backend() -> Option<Arc<dyn NativeBackend>> {
    NATIVE_BACKEND.read().ok().and_then(|slot| slot.clone())
}

pub fn clear_native_backend() {
    if let Ok(mut slot) = NATIVE_BACKEND.write() {
        *slot = None;
    }
}

pub fn set_startup_minimized(minimized: bool) {
    STARTUP_MINIMIZED.store(minimized, Ordering::SeqCst);
}

pub fn startup_minimized() -> bool {
    STARTUP_MINIMIZED.load(Ordering::SeqCst)
}

pub fn set_quit_hook(f: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut slot) = QUIT_HOOK.lock() {
        *slot = Some(Box::new(f));
    }
}

pub fn run_quit_hook() {
    let hook = QUIT_HOOK.lock().ok().and_then(|mut slot| slot.take());
    if let Some(f) = hook {
        f();
    }
}

pub fn set_tray_interaction_hook(f: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut slot) = TRAY_INTERACTION_HOOK.lock() {
        *slot = Some(Arc::new(f));
    }
}

pub fn notify_tray_interaction() {
    let hook = TRAY_INTERACTION_HOOK
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(f) = hook {
        f();
    }
}

pub fn request_window_activate(show_tray: bool) {
    ACTIVATE_SHOW_TRAY.store(show_tray, Ordering::SeqCst);
    ACTIVATE_SEQ.fetch_add(1, Ordering::SeqCst);
}

pub fn poll_window_activate(last_seen: &mut u64) -> Option<bool> {
    let cur = ACTIVATE_SEQ.load(Ordering::SeqCst);
    if cur != *last_seen {
        *last_seen = cur;
        Some(ACTIVATE_SHOW_TRAY.load(Ordering::SeqCst))
    } else {
        None
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn run_blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    use std::{
        future::Future,
        pin::Pin,
        task::{Context, Poll, Waker},
    };

    struct Slot<T> {
        result: Option<T>,
        waker: Option<Waker>,
    }

    struct BlockingFuture<T>(Arc<Mutex<Slot<T>>>);

    impl<T> Future for BlockingFuture<T> {
        type Output = T;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
            let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(value) = slot.result.take() {
                Poll::Ready(value)
            } else {
                slot.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    let slot = Arc::new(Mutex::new(Slot {
        result: None,
        waker: None,
    }));
    let slot_bg = Arc::clone(&slot);
    std::thread::spawn(move || {
        let value = work();
        let waker = {
            let mut guard = slot_bg.lock().unwrap_or_else(|e| e.into_inner());
            guard.result = Some(value);
            guard.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    });
    BlockingFuture(slot).await
}
