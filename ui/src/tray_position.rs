use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gtk4::prelude::*;

type Display = c_void;
type Atom = c_ulong;
type XWindow = c_ulong;

const RTLD_NOW: c_int = 2;
const XA_ATOM: Atom = 4;
const XA_CARDINAL: Atom = 6;
const XA_WINDOW: Atom = 33;
const PROP_MODE_REPLACE: c_int = 0;
const CLIENT_MESSAGE: c_int = 33;
const SUBSTRUCTURE_NOTIFY_MASK: c_long = 1 << 19;
const SUBSTRUCTURE_REDIRECT_MASK: c_long = 1 << 20;

const US_POSITION: c_long = 1 << 0;
const P_POSITION: c_long = 1 << 2;
const P_WIN_GRAVITY: c_long = 1 << 9;
const NORTH_WEST_GRAVITY: c_int = 1;
const NET_WM_STATE_ADD: c_long = 1;

const BASE_GAP_PX: i32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PanelStruts {
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
}

impl PanelStruts {
    fn is_empty(&self) -> bool {
        self.left <= 0 && self.right <= 0 && self.top <= 0 && self.bottom <= 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

fn spans_overlap(a_start: i64, a_end: i64, b_start: i64, b_end: i64) -> bool {
    let (a0, a1) = if a_start <= a_end {
        (a_start, a_end)
    } else {
        (a_end, a_start)
    };
    a0 <= b_end && a1 >= b_start
}

/// Accumulates an EWMH `_NET_WM_STRUT_PARTIAL` property onto `struts` for `monitor`
/// in root X11 pixel coordinates.
///
/// Order: `[left, right, top, bottom, left_start_y, left_end_y, right_start_y, right_end_y,
/// top_start_x, top_end_x, bottom_start_x, bottom_end_x]`.
pub fn accumulate_ewmh_strut_partial(
    monitor: Rect,
    root_size: (i32, i32),
    partial: &[i64; 12],
    struts: &mut PanelStruts,
) {
    let root_w = root_size.0.max(1) as i64;
    let root_h = root_size.1.max(1) as i64;
    let mon_x = monitor.x as i64;
    let mon_y = monitor.y as i64;
    let mon_w = monitor.width.max(1) as i64;
    let mon_h = monitor.height.max(1) as i64;
    let mon_x_end = mon_x + mon_w - 1;
    let mon_y_end = mon_y + mon_h - 1;
    let half_w = mon_w / 2;
    let half_h = mon_h / 2;

    let [
        left,
        right,
        top,
        bottom,
        left_start_y,
        left_end_y,
        right_start_y,
        right_end_y,
        top_start_x,
        top_end_x,
        bottom_start_x,
        bottom_end_x,
    ] = *partial;

    if left > 0 && spans_overlap(left_start_y, left_end_y, mon_y, mon_y_end) && left > mon_x {
        let eff = (left - mon_x).clamp(0, half_w);
        struts.left = struts.left.max(eff as i32);
    }

    if right > 0
        && spans_overlap(right_start_y, right_end_y, mon_y, mon_y_end)
        && root_w - right < mon_x + mon_w
    {
        let eff = ((mon_x + mon_w) - (root_w - right)).clamp(0, half_w);
        struts.right = struts.right.max(eff as i32);
    }

    if top > 0 && spans_overlap(top_start_x, top_end_x, mon_x, mon_x_end) && top > mon_y {
        let eff = (top - mon_y).clamp(0, half_h);
        struts.top = struts.top.max(eff as i32);
    }

    if bottom > 0
        && spans_overlap(bottom_start_x, bottom_end_x, mon_x, mon_x_end)
        && root_h - bottom < mon_y + mon_h
    {
        let eff = ((mon_y + mon_h) - (root_h - bottom)).clamp(0, half_h);
        struts.bottom = struts.bottom.max(eff as i32);
    }
}

/// Accumulates a legacy EWMH `_NET_WM_STRUT` property `[left, right, top, bottom]`.
pub fn accumulate_ewmh_strut(
    monitor: Rect,
    root_size: (i32, i32),
    strut: &[i64; 4],
    struts: &mut PanelStruts,
) {
    let max_x = (root_size.0.max(1) - 1) as i64;
    let max_y = (root_size.1.max(1) - 1) as i64;
    let partial = [
        strut[0], strut[1], strut[2], strut[3], 0, max_y, 0, max_y, 0, max_x, 0, max_x,
    ];
    accumulate_ewmh_strut_partial(monitor, root_size, &partial, struts);
}

/// Fallback strut calculation derived from intersecting `monitor` with `_NET_WORKAREA`.
pub fn struts_from_workarea(monitor: Rect, workarea: Rect) -> PanelStruts {
    let ix0 = monitor.x.max(workarea.x);
    let iy0 = monitor.y.max(workarea.y);
    let ix1 = (monitor.x + monitor.width).min(workarea.x + workarea.width);
    let iy1 = (monitor.y + monitor.height).min(workarea.y + workarea.height);
    if ix1 <= ix0 || iy1 <= iy0 {
        return PanelStruts::default();
    }
    let half_w = (monitor.width / 2).max(0);
    let half_h = (monitor.height / 2).max(0);
    PanelStruts {
        left: (ix0 - monitor.x).clamp(0, half_w),
        right: ((monitor.x + monitor.width) - ix1).clamp(0, half_w),
        top: (iy0 - monitor.y).clamp(0, half_h),
        bottom: ((monitor.y + monitor.height) - iy1).clamp(0, half_h),
    }
}

fn distance_sq_to_rect(r: Rect, px: i32, py: i32) -> i64 {
    let cx = px.clamp(r.x, r.x + r.width.max(1) - 1) as i64;
    let cy = py.clamp(r.y, r.y + r.height.max(1) - 1) as i64;
    let dx = px as i64 - cx;
    let dy = py as i64 - cy;
    dx * dx + dy * dy
}

/// Selects the monitor containing `anchor`, or the nearest monitor to `anchor`,
/// falling back to the first monitor or root screen bounds.
pub fn pick_monitor(monitors: &[Rect], anchor: Option<(i32, i32)>, root_size: (i32, i32)) -> Rect {
    if let Some((ax, ay)) = anchor {
        if let Some(m) = monitors.iter().copied().find(|m| m.contains(ax, ay)) {
            return m;
        }
        if let Some(m) = monitors
            .iter()
            .copied()
            .min_by_key(|m| distance_sq_to_rect(*m, ax, ay))
        {
            return m;
        }
    }
    monitors.first().copied().unwrap_or(Rect {
        x: 0,
        y: 0,
        width: root_size.0.max(1),
        height: root_size.1.max(1),
    })
}

/// Computes the top-left X11 root coordinate `(x, y)` for the tray popup window so it
/// opens beside the system tray/panel and stays clamped within the usable workarea.
pub fn compute_tray_popup_position(
    monitor: Rect,
    struts: PanelStruts,
    popup_size: (i32, i32),
    anchor: Option<(i32, i32)>,
    gap: i32,
) -> (i32, i32) {
    let gap = gap.max(0);
    let popup_w = popup_size.0.max(1);
    let popup_h = popup_size.1.max(1);
    let s_left = struts.left.max(0);
    let s_right = struts.right.max(0);
    let s_top = struts.top.max(0);
    let s_bottom = struts.bottom.max(0);

    let wa_x = monitor.x + s_left;
    let wa_y = monitor.y + s_top;
    let wa_w = (monitor.width - s_left - s_right).max(1);
    let wa_h = (monitor.height - s_top - s_bottom).max(1);

    let min_x = wa_x + gap;
    let max_x = (wa_x + wa_w - popup_w - gap).max(min_x);
    let min_y = wa_y + gap;
    let max_y = (wa_y + wa_h - popup_h - gap).max(min_y);

    if let Some((ax, ay)) = anchor {
        let d_top = (ay - monitor.y).max(0);
        let d_bottom = (monitor.y + monitor.height - ay).max(0);
        let d_left = (ax - monitor.x).max(0);
        let d_right = (monitor.x + monitor.width - ax).max(0);
        let half_min_dim = monitor.width.min(monitor.height).max(1) / 2;

        let strut_edges = [
            (s_top > 0, Edge::Top, d_top),
            (s_bottom > 0, Edge::Bottom, d_bottom),
            (s_left > 0, Edge::Left, d_left),
            (s_right > 0, Edge::Right, d_right),
        ];
        if let Some((_, edge, _)) = strut_edges
            .into_iter()
            .filter(|(has_strut, _, dist)| *has_strut && *dist <= half_min_dim)
            .min_by_key(|(_, _, dist)| *dist)
        {
            return match edge {
                Edge::Top => ((ax - popup_w / 2).clamp(min_x, max_x), min_y),
                Edge::Bottom => ((ax - popup_w / 2).clamp(min_x, max_x), max_y),
                Edge::Left => (min_x, (ay - popup_h / 2).clamp(min_y, max_y)),
                Edge::Right => (max_x, (ay - popup_h / 2).clamp(min_y, max_y)),
            };
        }

        let nearest = [
            (Edge::Top, d_top),
            (Edge::Bottom, d_bottom),
            (Edge::Left, d_left),
            (Edge::Right, d_right),
        ]
        .into_iter()
        .min_by_key(|(_, dist)| *dist)
        .map(|(edge, _)| edge)
        .unwrap_or(Edge::Top);

        return match nearest {
            Edge::Top => (
                (ax - popup_w / 2).clamp(min_x, max_x),
                (ay + gap).clamp(min_y, max_y),
            ),
            Edge::Bottom => (
                (ax - popup_w / 2).clamp(min_x, max_x),
                (ay - popup_h - gap).clamp(min_y, max_y),
            ),
            Edge::Left => (
                (ax + gap).clamp(min_x, max_x),
                (ay - popup_h / 2).clamp(min_y, max_y),
            ),
            Edge::Right => (
                (ax - popup_w - gap).clamp(min_x, max_x),
                (ay - popup_h / 2).clamp(min_y, max_y),
            ),
        };
    }

    if s_top > 0 {
        (max_x, min_y)
    } else if s_bottom > 0 {
        (max_x, max_y)
    } else if s_right > 0 {
        (max_x, min_y)
    } else if s_left > 0 {
        (min_x, min_y)
    } else {
        (max_x, min_y)
    }
}

#[repr(C)]
struct XSizeHints {
    flags: c_long,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    min_width: c_int,
    min_height: c_int,
    max_width: c_int,
    max_height: c_int,
    width_inc: c_int,
    height_inc: c_int,
    min_aspect_x: c_int,
    min_aspect_y: c_int,
    max_aspect_x: c_int,
    max_aspect_y: c_int,
    base_width: c_int,
    base_height: c_int,
    win_gravity: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XClientMessageEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: XWindow,
    message_type: Atom,
    format: c_int,
    data: [c_long; 5],
}

#[repr(C)]
union XEvent {
    client: XClientMessageEvent,
    pad: [c_long; 24],
}

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

unsafe fn sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
    unsafe {
        let p = dlsym(lib, name.as_ptr());
        (!p.is_null()).then(|| std::mem::transmute_copy::<*mut c_void, T>(&p))
    }
}

struct X11Api {
    dpy: *mut Display,
    gdk_display_ptr: *mut c_void,
    root: XWindow,
    error_trap_push: unsafe extern "C" fn(*mut c_void),
    error_trap_pop_ignored: unsafe extern "C" fn(*mut c_void),
    surface_xid: unsafe extern "C" fn(*mut c_void) -> XWindow,
    set_skip_taskbar: unsafe extern "C" fn(*mut c_void, c_int),
    set_skip_pager: unsafe extern "C" fn(*mut c_void, c_int),
    move_to_current_desktop: unsafe extern "C" fn(*mut c_void),
    default_screen: unsafe extern "C" fn(*mut Display) -> c_int,
    display_width: unsafe extern "C" fn(*mut Display, c_int) -> c_int,
    display_height: unsafe extern "C" fn(*mut Display, c_int) -> c_int,
    query_pointer: unsafe extern "C" fn(
        *mut Display,
        XWindow,
        *mut XWindow,
        *mut XWindow,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_uint,
    ) -> c_int,
    get_window_property: unsafe extern "C" fn(
        *mut Display,
        XWindow,
        Atom,
        c_long,
        c_long,
        c_int,
        Atom,
        *mut Atom,
        *mut c_int,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut u8,
    ) -> c_int,
    change_property: unsafe extern "C" fn(
        *mut Display,
        XWindow,
        Atom,
        Atom,
        c_int,
        c_int,
        *const u8,
        c_int,
    ) -> c_int,
    xfree: unsafe extern "C" fn(*mut c_void) -> c_int,
    get_geometry: unsafe extern "C" fn(
        *mut Display,
        XWindow,
        *mut XWindow,
        *mut c_int,
        *mut c_int,
        *mut c_uint,
        *mut c_uint,
        *mut c_uint,
        *mut c_uint,
    ) -> c_int,
    translate_coordinates: unsafe extern "C" fn(
        *mut Display,
        XWindow,
        XWindow,
        c_int,
        c_int,
        *mut c_int,
        *mut c_int,
        *mut XWindow,
    ) -> c_int,
    alloc_size_hints: unsafe extern "C" fn() -> *mut XSizeHints,
    get_wm_normal_hints:
        unsafe extern "C" fn(*mut Display, XWindow, *mut XSizeHints, *mut c_long) -> c_int,
    set_wm_normal_hints: unsafe extern "C" fn(*mut Display, XWindow, *mut XSizeHints),
    move_window: unsafe extern "C" fn(*mut Display, XWindow, c_int, c_int) -> c_int,
    send_event:
        unsafe extern "C" fn(*mut Display, XWindow, c_int, c_long, *mut XEvent) -> c_int,
    flush: unsafe extern "C" fn(*mut Display) -> c_int,
    atom_net_client_list: Atom,
    atom_net_wm_strut_partial: Atom,
    atom_net_wm_strut: Atom,
    atom_net_workarea: Atom,
    atom_net_wm_state: Atom,
    atom_net_wm_state_above: Atom,
    atom_net_wm_state_skip_taskbar: Atom,
    atom_net_wm_state_skip_pager: Atom,
    atom_net_moveresize_window: Atom,
}

static TRAY_CLICK_PENDING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static X11: OnceCell<Option<X11Api>> = const { OnceCell::new() };
    static LAST_TRAY_ANCHOR: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    static WATCHED_WINDOWS: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
}

impl X11Api {
    fn with<R>(f: impl FnOnce(&X11Api) -> R) -> Option<R> {
        X11.with(|cell| cell.get_or_init(Self::load).as_ref().map(f))
    }

    fn load() -> Option<Self> {
        let display = gtk4::gdk::Display::default()?;
        if display.type_().name() != "GdkX11Display" {
            return None;
        }
        let lib = unsafe { dlopen(c"libX11.so.6".as_ptr(), RTLD_NOW) };
        if lib.is_null() {
            return None;
        }
        unsafe {
            let get_xdisplay: unsafe extern "C" fn(*mut c_void) -> *mut Display =
                sym(std::ptr::null_mut(), c"gdk_x11_display_get_xdisplay")?;
            let gdk_display_ptr = display.as_ptr().cast::<c_void>();
            let dpy = get_xdisplay(gdk_display_ptr);
            if dpy.is_null() {
                return None;
            }
            let default_root: unsafe extern "C" fn(*mut Display) -> XWindow =
                sym(lib, c"XDefaultRootWindow")?;
            let intern_atom: unsafe extern "C" fn(*mut Display, *const c_char, c_int) -> Atom =
                sym(lib, c"XInternAtom")?;
            let root = default_root(dpy);
            Some(Self {
                dpy,
                gdk_display_ptr,
                root,
                error_trap_push: sym(std::ptr::null_mut(), c"gdk_x11_display_error_trap_push")?,
                error_trap_pop_ignored: sym(
                    std::ptr::null_mut(),
                    c"gdk_x11_display_error_trap_pop_ignored",
                )?,
                surface_xid: sym(std::ptr::null_mut(), c"gdk_x11_surface_get_xid")?,
                set_skip_taskbar: sym(
                    std::ptr::null_mut(),
                    c"gdk_x11_surface_set_skip_taskbar_hint",
                )?,
                set_skip_pager: sym(
                    std::ptr::null_mut(),
                    c"gdk_x11_surface_set_skip_pager_hint",
                )?,
                move_to_current_desktop: sym(
                    std::ptr::null_mut(),
                    c"gdk_x11_surface_move_to_current_desktop",
                )?,
                default_screen: sym(lib, c"XDefaultScreen")?,
                display_width: sym(lib, c"XDisplayWidth")?,
                display_height: sym(lib, c"XDisplayHeight")?,
                query_pointer: sym(lib, c"XQueryPointer")?,
                get_window_property: sym(lib, c"XGetWindowProperty")?,
                change_property: sym(lib, c"XChangeProperty")?,
                xfree: sym(lib, c"XFree")?,
                get_geometry: sym(lib, c"XGetGeometry")?,
                translate_coordinates: sym(lib, c"XTranslateCoordinates")?,
                alloc_size_hints: sym(lib, c"XAllocSizeHints")?,
                get_wm_normal_hints: sym(lib, c"XGetWMNormalHints")?,
                set_wm_normal_hints: sym(lib, c"XSetWMNormalHints")?,
                move_window: sym(lib, c"XMoveWindow")?,
                send_event: sym(lib, c"XSendEvent")?,
                flush: sym(lib, c"XFlush")?,
                atom_net_client_list: intern_atom(dpy, c"_NET_CLIENT_LIST".as_ptr(), 0),
                atom_net_wm_strut_partial: intern_atom(dpy, c"_NET_WM_STRUT_PARTIAL".as_ptr(), 0),
                atom_net_wm_strut: intern_atom(dpy, c"_NET_WM_STRUT".as_ptr(), 0),
                atom_net_workarea: intern_atom(dpy, c"_NET_WORKAREA".as_ptr(), 0),
                atom_net_wm_state: intern_atom(dpy, c"_NET_WM_STATE".as_ptr(), 0),
                atom_net_wm_state_above: intern_atom(dpy, c"_NET_WM_STATE_ABOVE".as_ptr(), 0),
                atom_net_wm_state_skip_taskbar: intern_atom(
                    dpy,
                    c"_NET_WM_STATE_SKIP_TASKBAR".as_ptr(),
                    0,
                ),
                atom_net_wm_state_skip_pager: intern_atom(
                    dpy,
                    c"_NET_WM_STATE_SKIP_PAGER".as_ptr(),
                    0,
                ),
                atom_net_moveresize_window: intern_atom(
                    dpy,
                    c"_NET_MOVERESIZE_WINDOW".as_ptr(),
                    0,
                ),
            })
        }
    }

    fn with_error_trap<R>(&self, f: impl FnOnce() -> R) -> R {
        unsafe {
            (self.error_trap_push)(self.gdk_display_ptr);
        }
        let out = f();
        unsafe {
            (self.error_trap_pop_ignored)(self.gdk_display_ptr);
        }
        out
    }

    fn root_size(&self) -> (i32, i32) {
        unsafe {
            let screen = (self.default_screen)(self.dpy);
            let w = (self.display_width)(self.dpy, screen).max(1);
            let h = (self.display_height)(self.dpy, screen).max(1);
            (w, h)
        }
    }

    fn pointer_root_pos(&self) -> Option<(i32, i32)> {
        self.with_error_trap(|| unsafe {
            let mut root_ret: XWindow = 0;
            let mut child_ret: XWindow = 0;
            let mut root_x: c_int = 0;
            let mut root_y: c_int = 0;
            let mut win_x: c_int = 0;
            let mut win_y: c_int = 0;
            let mut mask: c_uint = 0;
            let ok = (self.query_pointer)(
                self.dpy,
                self.root,
                &mut root_ret,
                &mut child_ret,
                &mut root_x,
                &mut root_y,
                &mut win_x,
                &mut win_y,
                &mut mask,
            );
            (ok != 0).then_some((root_x, root_y))
        })
    }

    fn read_u32_prop(&self, win: XWindow, prop: Atom, req_type: Atom, max_longs: c_long) -> Vec<c_ulong> {
        unsafe {
            let mut actual_type: Atom = 0;
            let mut actual_format: c_int = 0;
            let mut nitems: c_ulong = 0;
            let mut bytes_after: c_ulong = 0;
            let mut data: *mut u8 = std::ptr::null_mut();
            let status = (self.get_window_property)(
                self.dpy,
                win,
                prop,
                0,
                max_longs,
                0,
                req_type,
                &mut actual_type,
                &mut actual_format,
                &mut nitems,
                &mut bytes_after,
                &mut data,
            );
            if status != 0 || data.is_null() {
                return Vec::new();
            }
            let out = if actual_format == 32 && nitems > 0 {
                let slice = std::slice::from_raw_parts(data.cast::<c_ulong>(), nitems as usize);
                slice.to_vec()
            } else {
                Vec::new()
            };
            (self.xfree)(data.cast::<c_void>());
            out
        }
    }

    fn panel_struts_for_monitor(&self, monitor: Rect, root_size: (i32, i32)) -> PanelStruts {
        let mut struts = PanelStruts::default();
        self.with_error_trap(|| {
            let clients = self.read_u32_prop(self.root, self.atom_net_client_list, XA_WINDOW, 1024);
            for client in clients {
                let partial = self.read_u32_prop(
                    client,
                    self.atom_net_wm_strut_partial,
                    XA_CARDINAL,
                    12,
                );
                if partial.len() >= 12 {
                    let mut arr = [0i64; 12];
                    for (dst, src) in arr.iter_mut().zip(partial.iter().take(12)) {
                        *dst = *src as i64;
                    }
                    accumulate_ewmh_strut_partial(monitor, root_size, &arr, &mut struts);
                    continue;
                }
                let legacy = self.read_u32_prop(client, self.atom_net_wm_strut, XA_CARDINAL, 4);
                if legacy.len() >= 4 {
                    let mut arr = [0i64; 4];
                    for (dst, src) in arr.iter_mut().zip(legacy.iter().take(4)) {
                        *dst = *src as i64;
                    }
                    accumulate_ewmh_strut(monitor, root_size, &arr, &mut struts);
                }
            }

            if struts.is_empty() {
                let wa = self.read_u32_prop(self.root, self.atom_net_workarea, XA_CARDINAL, 4);
                if wa.len() >= 4 {
                    let workarea = Rect {
                        x: wa[0] as i32,
                        y: wa[1] as i32,
                        width: wa[2] as i32,
                        height: wa[3] as i32,
                    };
                    struts = struts_from_workarea(monitor, workarea);
                }
            }
        });
        struts
    }

    fn window_size(&self, xid: XWindow) -> Option<(i32, i32)> {
        self.with_error_trap(|| unsafe {
            let mut root_ret: XWindow = 0;
            let mut x: c_int = 0;
            let mut y: c_int = 0;
            let mut w: c_uint = 0;
            let mut h: c_uint = 0;
            let mut border: c_uint = 0;
            let mut depth: c_uint = 0;
            let ok = (self.get_geometry)(
                self.dpy,
                xid,
                &mut root_ret,
                &mut x,
                &mut y,
                &mut w,
                &mut h,
                &mut border,
                &mut depth,
            );
            (ok != 0 && w >= 64 && h >= 64).then_some((w as i32, h as i32))
        })
    }

    fn window_root_origin(&self, xid: XWindow) -> Option<(i32, i32)> {
        self.with_error_trap(|| unsafe {
            let mut dest_x: c_int = 0;
            let mut dest_y: c_int = 0;
            let mut child: XWindow = 0;
            let ok = (self.translate_coordinates)(
                self.dpy,
                xid,
                self.root,
                0,
                0,
                &mut dest_x,
                &mut dest_y,
                &mut child,
            );
            (ok != 0).then_some((dest_x, dest_y))
        })
    }

    fn send_client_message(&self, xid: XWindow, message_type: Atom, data: [c_long; 5]) {
        unsafe {
            let mut ev = XEvent { pad: [0; 24] };
            ev.client = XClientMessageEvent {
                type_: CLIENT_MESSAGE,
                serial: 0,
                send_event: 1,
                display: self.dpy,
                window: xid,
                message_type,
                format: 32,
                data,
            };
            (self.send_event)(
                self.dpy,
                self.root,
                0,
                SUBSTRUCTURE_REDIRECT_MASK | SUBSTRUCTURE_NOTIFY_MASK,
                &mut ev,
            );
        }
    }

    fn apply_window_states(&self, xid: XWindow, is_mapped: bool) {
        self.with_error_trap(|| unsafe {
            if !is_mapped {
                let states: [Atom; 3] = [
                    self.atom_net_wm_state_above,
                    self.atom_net_wm_state_skip_taskbar,
                    self.atom_net_wm_state_skip_pager,
                ];
                (self.change_property)(
                    self.dpy,
                    xid,
                    self.atom_net_wm_state,
                    XA_ATOM,
                    32,
                    PROP_MODE_REPLACE,
                    states.as_ptr().cast::<u8>(),
                    states.len() as c_int,
                );
            } else {
                self.send_client_message(
                    xid,
                    self.atom_net_wm_state,
                    [
                        NET_WM_STATE_ADD,
                        self.atom_net_wm_state_above as c_long,
                        self.atom_net_wm_state_skip_taskbar as c_long,
                        0,
                        0,
                    ],
                );
                self.send_client_message(
                    xid,
                    self.atom_net_wm_state,
                    [
                        NET_WM_STATE_ADD,
                        self.atom_net_wm_state_skip_pager as c_long,
                        0,
                        0,
                        0,
                    ],
                );
            }
        });
    }

    fn move_window_to(&self, xid: XWindow, x: i32, y: i32, is_mapped: bool) {
        self.with_error_trap(|| unsafe {
            let hints = (self.alloc_size_hints)();
            if !hints.is_null() {
                let mut supplied: c_long = 0;
                let _ = (self.get_wm_normal_hints)(self.dpy, xid, hints, &mut supplied);
                (*hints).flags |= US_POSITION | P_POSITION | P_WIN_GRAVITY;
                (*hints).x = x;
                (*hints).y = y;
                (*hints).win_gravity = NORTH_WEST_GRAVITY;
                (self.set_wm_normal_hints)(self.dpy, xid, hints);
                (self.xfree)(hints.cast::<c_void>());
            }

            if is_mapped {
                let flags = (NORTH_WEST_GRAVITY as c_long) | (1 << 8) | (1 << 9) | (1 << 12);
                self.send_client_message(
                    xid,
                    self.atom_net_moveresize_window,
                    [flags, x as c_long, y as c_long, 0, 0],
                );
            }
            (self.move_window)(self.dpy, xid, x, y);
            (self.flush)(self.dpy);
        });
    }
}

fn monitor_rects() -> Vec<Rect> {
    let Some(display) = gtk4::gdk::Display::default() else {
        return Vec::new();
    };
    let monitors = display.monitors();
    (0..monitors.n_items())
        .filter_map(|i| monitors.item(i).and_downcast::<gtk4::gdk::Monitor>())
        .map(|m| {
            let g = m.geometry();
            let scale = m.scale_factor().max(1);
            Rect {
                x: g.x() * scale,
                y: g.y() * scale,
                width: g.width() * scale,
                height: g.height() * scale,
            }
        })
        .collect()
}

fn capture_pending_tray_click() {
    if !TRAY_CLICK_PENDING.swap(false, Ordering::SeqCst) {
        return;
    }
    if let Some(pos) = X11Api::with(|x11| x11.pointer_root_pos()).flatten() {
        LAST_TRAY_ANCHOR.set(Some(pos));
    }
}

fn compute_target_for_window(
    x11: &X11Api,
    win: &gtk4::Window,
    xid: XWindow,
) -> (i32, i32) {
    let scale = win.scale_factor().max(1);
    let fallback_w = (anymacfs_ui::tray::TRAY_POPUP_WIDTH * scale as f32).round() as i32;
    let fallback_h = (anymacfs_ui::tray::TRAY_POPUP_HEIGHT * scale as f32).round() as i32;
    let popup_size = x11.window_size(xid).unwrap_or((fallback_w, fallback_h));
    let root_size = x11.root_size();
    let anchor = LAST_TRAY_ANCHOR.get();
    let monitors = monitor_rects();
    let monitor = pick_monitor(&monitors, anchor, root_size);
    let struts = x11.panel_struts_for_monitor(monitor, root_size);
    let gap = BASE_GAP_PX * scale;
    compute_tray_popup_position(monitor, struts, popup_size, anchor, gap)
}

fn verify_and_reposition_once(weak_win: &gtk4::glib::WeakRef<gtk4::Window>) {
    let Some(win) = weak_win.upgrade() else {
        return;
    };
    if !win.is_mapped()
        || !win
            .title()
            .as_deref()
            .is_some_and(anymacfs_ui::tray::is_tray_popup_title)
    {
        return;
    }
    let Some(surface) = win.surface() else {
        return;
    };
    X11Api::with(|x11| {
        let xid = unsafe { (x11.surface_xid)(surface.as_ptr().cast::<c_void>()) };
        if xid == 0 {
            return;
        }
        let (tx, ty) = compute_target_for_window(x11, &win, xid);
        let needs_move = match x11.window_root_origin(xid) {
            Some((cur_x, cur_y)) => (cur_x - tx).abs() > 2 || (cur_y - ty).abs() > 2,
            None => true,
        };
        if needs_move {
            x11.move_window_to(xid, tx, ty, true);
        }
    });
}

fn position_if_tray_popup(win: &gtk4::Window, is_mapped: bool) {
    if !win
        .title()
        .as_deref()
        .is_some_and(anymacfs_ui::tray::is_tray_popup_title)
    {
        return;
    }
    if TRAY_CLICK_PENDING.load(Ordering::SeqCst) {
        capture_pending_tray_click();
    }
    let Some(surface) = win.surface() else {
        return;
    };
    let surface_ptr = surface.as_ptr().cast::<c_void>();
    let positioned = X11Api::with(|x11| {
        let xid = unsafe { (x11.surface_xid)(surface_ptr) };
        if xid == 0 {
            return false;
        }
        unsafe {
            (x11.set_skip_taskbar)(surface_ptr, 1);
            (x11.set_skip_pager)(surface_ptr, 1);
            (x11.move_to_current_desktop)(surface_ptr);
        }
        x11.apply_window_states(xid, is_mapped);
        let (tx, ty) = compute_target_for_window(x11, win, xid);
        x11.move_window_to(xid, tx, ty, is_mapped);
        true
    })
    .unwrap_or(false);

    if positioned && is_mapped {
        let weak_idle = win.downgrade();
        gtk4::glib::idle_add_local_once(move || {
            verify_and_reposition_once(&weak_idle);
        });
        let weak_timer = win.downgrade();
        gtk4::glib::timeout_add_local_once(Duration::from_millis(40), move || {
            verify_and_reposition_once(&weak_timer);
        });
    }
}

fn watch_window(win: &gtk4::Window) {
    let key = win.as_ptr() as usize;
    let is_new = WATCHED_WINDOWS.with(|set| set.borrow_mut().insert(key));
    if !is_new {
        return;
    }
    win.connect_destroy(move |_| {
        WATCHED_WINDOWS.with(|set| {
            set.borrow_mut().remove(&key);
        });
    });
    win.connect_realize(|w| {
        position_if_tray_popup(w, false);
    });
    win.connect_map(|w| {
        position_if_tray_popup(w, true);
    });
}

fn scan_toplevels(model: &gtk4::gio::ListModel) {
    for i in 0..model.n_items() {
        if let Some(win) = model.item(i).and_downcast::<gtk4::Window>() {
            watch_window(&win);
        }
    }
}

pub fn install_tray_popup_positioner() {
    anymacfs_ui::backend::set_tray_interaction_hook(|| {
        TRAY_CLICK_PENDING.store(true, Ordering::SeqCst);
        gtk4::glib::MainContext::default().invoke(capture_pending_tray_click);
    });

    gtk4::glib::idle_add_local_once(|| {
        let toplevels = gtk4::Window::toplevels();
        scan_toplevels(&toplevels);
        toplevels.connect_items_changed(|model, _, _, _| {
            scan_toplevels(model);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON_1080P: Rect = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };

    #[test]
    fn computes_position_for_top_bottom_left_right_panels() {
        let popup = (360, 460);
        let gap = 8;

        // Top panel (23px): click near top-right tray icon.
        let top_struts = PanelStruts {
            top: 23,
            ..Default::default()
        };
        assert_eq!(
            compute_tray_popup_position(MON_1080P, top_struts, popup, Some((1850, 12)), gap),
            (1920 - 360 - 8, 23 + 8)
        );
        // Click near top-center tray icon.
        assert_eq!(
            compute_tray_popup_position(MON_1080P, top_struts, popup, Some((1000, 10)), gap),
            (1000 - 180, 23 + 8)
        );

        // Bottom panel (40px): click near bottom-right tray icon.
        let bottom_struts = PanelStruts {
            bottom: 40,
            ..Default::default()
        };
        assert_eq!(
            compute_tray_popup_position(MON_1080P, bottom_struts, popup, Some((1880, 1060)), gap),
            (1920 - 360 - 8, 1080 - 40 - 460 - 8)
        );

        // Left panel (48px): click near middle-left centers vertically; near bottom clamps cleanly.
        let left_struts = PanelStruts {
            left: 48,
            ..Default::default()
        };
        assert_eq!(
            compute_tray_popup_position(MON_1080P, left_struts, popup, Some((24, 500)), gap),
            (48 + 8, 500 - 230)
        );
        assert_eq!(
            compute_tray_popup_position(MON_1080P, left_struts, popup, Some((24, 900)), gap),
            (48 + 8, 1080 - 460 - 8)
        );

        // Right panel (48px): click near lower-right tray icon.
        let right_struts = PanelStruts {
            right: 48,
            ..Default::default()
        };
        assert_eq!(
            compute_tray_popup_position(MON_1080P, right_struts, popup, Some((1900, 1020)), gap),
            (1920 - 48 - 360 - 8, 1080 - 460 - 8)
        );
    }

    #[test]
    fn context_menu_click_offset_stays_anchored_to_panel_edge() {
        let top_struts = PanelStruts {
            top: 23,
            ..Default::default()
        };
        // User right-clicked at y=12, then moved down into context menu to click item at y=120.
        assert_eq!(
            compute_tray_popup_position(
                MON_1080P,
                top_struts,
                (360, 460),
                Some((1780, 120)),
                8,
            ),
            (1920 - 360 - 8, 31)
        );
    }

    #[test]
    fn fallback_without_anchor_uses_panel_corner() {
        let top_struts = PanelStruts {
            top: 23,
            ..Default::default()
        };
        assert_eq!(
            compute_tray_popup_position(MON_1080P, top_struts, (360, 460), None, 8),
            (1552, 31)
        );

        let bottom_struts = PanelStruts {
            bottom: 36,
            ..Default::default()
        };
        assert_eq!(
            compute_tray_popup_position(MON_1080P, bottom_struts, (360, 460), None, 8),
            (1552, 1080 - 36 - 460 - 8)
        );

        let left_struts = PanelStruts {
            left: 50,
            ..Default::default()
        };
        assert_eq!(
            compute_tray_popup_position(MON_1080P, left_struts, (360, 460), None, 8),
            (58, 8)
        );

        assert_eq!(
            compute_tray_popup_position(MON_1080P, PanelStruts::default(), (360, 460), None, 8),
            (1552, 8)
        );
    }

    #[test]
    fn auto_hide_panel_without_struts_clamps_to_anchor_edge() {
        assert_eq!(
            compute_tray_popup_position(
                MON_1080P,
                PanelStruts::default(),
                (360, 460),
                Some((1890, 6)),
                8,
            ),
            (1552, 14)
        );
        assert_eq!(
            compute_tray_popup_position(
                MON_1080P,
                PanelStruts::default(),
                (360, 460),
                Some((1800, 1070)),
                8,
            ),
            (1552, 1070 - 460 - 8)
        );
    }

    #[test]
    fn multi_monitor_selection_and_strut_accumulation() {
        let mon_left = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let mon_right = Rect {
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
        };
        let root_size = (4480, 1440);
        let monitors = [mon_left, mon_right];

        assert_eq!(pick_monitor(&monitors, Some((2100, 20)), root_size), mon_right);
        assert_eq!(pick_monitor(&monitors, Some((500, 10)), root_size), mon_left);
        assert_eq!(pick_monitor(&monitors, None, root_size), mon_left);

        // Panel strictly on mon_left top (0..1919) must not add strut to mon_right.
        let mut s_left = PanelStruts::default();
        let mut s_right = PanelStruts::default();
        let partial_left_top = [0, 0, 24, 0, 0, 0, 0, 0, 0, 1919, 0, 0];
        accumulate_ewmh_strut_partial(mon_left, root_size, &partial_left_top, &mut s_left);
        accumulate_ewmh_strut_partial(mon_right, root_size, &partial_left_top, &mut s_right);
        assert_eq!(s_left.top, 24);
        assert_eq!(s_right.top, 0);

        // Panel on mon_right bottom spanning right monitor.
        let partial_right_bottom = [0, 0, 0, 48, 0, 0, 0, 0, 0, 0, 1920, 4479];
        accumulate_ewmh_strut_partial(mon_left, root_size, &partial_right_bottom, &mut s_left);
        accumulate_ewmh_strut_partial(mon_right, root_size, &partial_right_bottom, &mut s_right);
        assert_eq!(s_left.bottom, 0);
        assert_eq!(s_right.bottom, 48);

        assert_eq!(
            compute_tray_popup_position(mon_right, s_right, (360, 460), Some((4400, 1410)), 8),
            (1920 + 2560 - 360 - 8, 1440 - 48 - 460 - 8)
        );
    }

    #[test]
    fn struts_from_workarea_computes_margins() {
        let wa = Rect {
            x: 40,
            y: 23,
            width: 1880,
            height: 1017,
        };
        assert_eq!(
            struts_from_workarea(MON_1080P, wa),
            PanelStruts {
                left: 40,
                right: 0,
                top: 23,
                bottom: 40,
            }
        );
    }

    #[test]
    #[ignore = "requires live X11 display (DISPLAY=:0)"]
    fn live_x11_places_tray_popup_beside_panel() {
        gtk4::init().expect("gtk init");
        let x11 = X11Api::load().expect("X11Api::load on live X11 display");
        let root_size = x11.root_size();
        let monitors = monitor_rects();
        let monitor = pick_monitor(&monitors, None, root_size);
        let struts = x11.panel_struts_for_monitor(monitor, root_size);
        let expected = compute_tray_popup_position(
            monitor,
            struts,
            (
                anymacfs_ui::tray::TRAY_POPUP_WIDTH as i32,
                anymacfs_ui::tray::TRAY_POPUP_HEIGHT as i32,
            ),
            None,
            BASE_GAP_PX,
        );

        let win = gtk4::Window::new();
        win.set_title(Some(anymacfs_ui::tray::TRAY_POPUP_TITLE));
        win.set_decorated(false);
        win.set_default_size(
            anymacfs_ui::tray::TRAY_POPUP_WIDTH as i32,
            anymacfs_ui::tray::TRAY_POPUP_HEIGHT as i32,
        );
        watch_window(&win);
        win.present();

        let ctx = gtk4::glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            while ctx.iteration(false) {}
            std::thread::sleep(Duration::from_millis(10));
        }

        let surface = win.surface().expect("window surface");
        let xid = unsafe { (x11.surface_xid)(surface.as_ptr().cast::<c_void>()) };
        let origin = x11.window_root_origin(xid).expect("window_root_origin");
        eprintln!(
            "live_x11_check: root={root_size:?} monitor={monitor:?} struts={struts:?} expected={expected:?} actual={origin:?}"
        );
        win.destroy();
        while ctx.iteration(false) {}

        assert!(
            (origin.0 - expected.0).abs() <= 16 && (origin.1 - expected.1).abs() <= 16,
            "tray popup was placed at {origin:?}, expected near {expected:?} (monitor={monitor:?}, struts={struts:?})"
        );
    }
}
