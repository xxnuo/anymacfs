use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, IconName, tokens};

use crate::{
    state::AppStore,
    types::{FinderEntry, FsListResponse, MountedDiskEntry, SessionPhase, format_bytes},
};

// ---------------------------------------------------------------------------
// 纯函数辅助 (可单元测试)
// ---------------------------------------------------------------------------

const TEXT_EXTS: &[&str] = &[
    "txt", "md", "log", "json", "xml", "yaml", "yml", "toml", "ini", "conf", "cfg", "csv", "tsv",
    "rs", "py", "js", "ts", "html", "css", "sh", "c", "h", "cpp", "hpp", "java", "go", "plist",
    "swift", "m", "rb", "sql", "strings",
];
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    Text,
    Image,
    Binary,
}

fn entry_ext(e: &FinderEntry) -> String {
    let raw = if e.ext.is_empty() {
        e.name.rsplit_once('.').map(|(_, x)| x).unwrap_or("")
    } else {
        e.ext.as_str()
    };
    raw.trim_start_matches('.').to_ascii_lowercase()
}

pub fn preview_kind(e: &FinderEntry) -> PreviewKind {
    let ext = entry_ext(e);
    if IMAGE_EXTS.contains(&ext.as_str()) {
        PreviewKind::Image
    } else if TEXT_EXTS.contains(&ext.as_str()) {
        PreviewKind::Text
    } else {
        PreviewKind::Binary
    }
}

/// `<stem> copy<.ext>`
pub fn copy_name(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => format!("{} copy{}", &name[..i], &name[i..]),
        _ => format!("{name} copy"),
    }
}

pub fn join_path(dir: &str, name: &str) -> String {
    let d = dir.trim_end_matches('/');
    format!("{d}/{}", name.trim_start_matches('/'))
}

pub fn parent_path(path: &str) -> String {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(i) => p[..i].to_owned(),
    }
}

pub fn breadcrumbs(path: &str) -> Vec<(String, String)> {
    let mut out = vec![("/".to_owned(), "/".to_owned())];
    let mut acc = String::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        acc.push('/');
        acc.push_str(seg);
        out.push((seg.to_owned(), acc.clone()));
    }
    out
}

pub fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') || name == "Icon\r" || name == "__MACOSX"
}

fn is_valid_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && n != "." && n != ".." && !n.contains('/')
}

pub fn has_direct_root_mount(mounts: &[MountedDiskEntry]) -> bool {
    mounts.iter().any(|m| {
        m.phase == SessionPhase::Mounted && (m.finder_root.is_empty() || m.finder_root == "/")
    })
}

pub fn is_virtual_root_path(mounts: &[MountedDiskEntry], path: &str) -> bool {
    (path.trim().is_empty() || path == "/") && !has_direct_root_mount(mounts)
}

/// 写操作门禁: 返回禁用原因, `None` 表示允许。
pub fn write_gate(path: &str, read_only: bool) -> Option<&'static str> {
    if path.trim().is_empty() || path == "/" {
        Some("虚拟根目录 / 不可写，请先进入某块硬盘")
    } else if read_only {
        Some("当前硬盘为只读 (RO)，无法修改；可使用“复制到其他硬盘...”")
    } else {
        None
    }
}

pub fn write_gate_with_mounts(
    mounts: &[MountedDiskEntry],
    path: &str,
    read_only: bool,
) -> Option<&'static str> {
    if is_virtual_root_path(mounts, path) {
        Some("虚拟根目录 / 不可写，请先进入某块硬盘")
    } else if read_only {
        Some("当前硬盘为只读 (RO)，无法修改；可使用“复制到其他硬盘...”")
    } else {
        None
    }
}

/// 找到包含 `path` 的挂载盘 (最长 finder_root 前缀)。
pub fn mount_for_path<'a>(
    mounts: &'a [MountedDiskEntry],
    path: &str,
) -> Option<&'a MountedDiskEntry> {
    mounts
        .iter()
        .filter(|m| {
            let r = m.finder_root.trim_end_matches('/');
            !r.is_empty() && (path == r || path.starts_with(&format!("{r}/")))
        })
        .max_by_key(|m| m.finder_root.trim_end_matches('/').len())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyTarget {
    pub label: String,
    pub path: String,
}

/// 跨盘复制目标: 需要 >= 2 块已挂载硬盘, 目标为其他可读写盘 (源盘只读也允许)。
pub fn cross_copy_targets(mounts: &[MountedDiskEntry], src_path: &str) -> Vec<CopyTarget> {
    let mounted: Vec<&MountedDiskEntry> = mounts
        .iter()
        .filter(|m| m.phase == SessionPhase::Mounted)
        .collect();
    if mounted.len() < 2 {
        return Vec::new();
    }
    let src_id = mount_for_path(mounts, src_path).map(|m| m.mount_id.clone());
    let mut out = Vec::new();
    for m in mounted {
        if m.read_only || m.finder_root.is_empty() || Some(&m.mount_id) == src_id.as_ref() {
            continue;
        }
        out.push(CopyTarget {
            label: m.display_name.clone(),
            path: m.finder_root.clone(),
        });
        for v in &m.volumes {
            if v.read_only || v.locked {
                continue;
            }
            if let Some(fp) = v.finder_path.as_ref().filter(|p| !p.is_empty()) {
                out.push(CopyTarget {
                    label: format!("{} / {}", m.display_name, v.name),
                    path: fp.clone(),
                });
            }
        }
    }
    out
}

fn target_allows(targets: &[CopyTarget], dir: &str) -> bool {
    targets.iter().any(|t| {
        let r = t.path.trim_end_matches('/');
        dir.trim_end_matches('/') == r || dir.starts_with(&format!("{r}/"))
    })
}

pub fn format_time(ms: u64) -> String {
    if ms == 0 {
        return "-".to_owned();
    }
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}

pub fn upload_progress_text(i: usize, n: usize, name: &str, size: u64) -> String {
    format!("正在上传 {i}/{n}: {name} ({})...", format_bytes(size))
}

#[cfg(not(target_arch = "wasm32"))]
fn file_uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let b = rest.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&rest[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

// ---------------------------------------------------------------------------
// 视图状态
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Modal {
    None,
    Mkdir,
    Rename(FinderEntry),
    Delete(FinderEntry),
    CopyTo(FinderEntry),
    Preview(FinderEntry),
}

#[derive(Debug, Clone, PartialEq)]
enum PreviewState {
    Idle,
    Loading,
    Text { content: String, truncated: bool },
    ImageReady { src: String },
    Failed(String),
}

fn image_mime_for_entry(entry: &FinderEntry) -> &'static str {
    match entry_ext(entry).as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        _ => "image/png",
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[derive(Clone, Copy)]
struct St {
    listing: Signal<Option<FsListResponse>>,
    loading: Signal<bool>,
    error: Signal<Option<String>>,
    show_hidden: Signal<bool>,
    grid: Signal<bool>,
    search: Signal<SharedString>,
    selected: Signal<Option<FinderEntry>>,
    modal: Signal<Modal>,
    input: Signal<SharedString>,
    input2: Signal<SharedString>,
    preview: Signal<PreviewState>,
    upload_msg: Signal<Option<String>>,
    reload: Signal<u32>,
    history: Signal<Vec<String>>,
    back_skip: Signal<bool>,
    last_path: Signal<String>,
    seq: Signal<u64>,
    busy: Signal<bool>,
    copy_done: Signal<Option<String>>,
}

impl St {
    fn new(initial: &str) -> Self {
        Self {
            listing: signal(None),
            loading: signal(false),
            error: signal(None),
            show_hidden: signal(false),
            grid: signal(false),
            search: signal(SharedString::default()),
            selected: signal(None),
            modal: signal(Modal::None),
            input: signal(SharedString::default()),
            input2: signal(SharedString::default()),
            preview: signal(PreviewState::Idle),
            upload_msg: signal(None),
            reload: signal(0),
            history: signal(Vec::new()),
            back_skip: signal(false),
            last_path: signal(initial.to_owned()),
            seq: signal(0),
            busy: signal(false),
            copy_done: signal(None),
        }
    }

    fn bump(self) {
        self.reload.update(|n| *n = n.wrapping_add(1));
    }

    fn close(self) {
        self.modal.set(Modal::None);
    }
}

fn load_dir(store: AppStore, st: St) {
    let path = store.finder_path.get().to_string();
    let hidden = st.show_hidden.get();
    let _ = st.reload.get();
    let prev = st.last_path.get_untracked();
    if prev != path {
        if st.back_skip.get_untracked() {
            st.back_skip.set(false);
        } else {
            st.history.update(|h| h.push(prev));
        }
        st.last_path.set(path.clone());
    }
    let seq = st.seq.get_untracked().wrapping_add(1);
    st.seq.set(seq);
    if is_virtual_root_path(&store.active_mounts(), &path) {
        st.listing.set(None);
        st.loading.set(false);
        st.error.set(None);
        return;
    }
    st.loading.set(true);
    spawn(async move {
        let res = store.api.get_fs_list(&path, hidden).await;
        if st.seq.try_get() != Some(seq) {
            return;
        }
        match res {
            Ok(list) => {
                let _ = st.error.try_set(None);
                let _ = st.listing.try_set(Some(list));
            }
            Err(e) => {
                let _ = st.listing.try_set(None);
                let _ = st.error.try_set(Some(e.to_string()));
            }
        }
        let _ = st.loading.try_set(false);
    });
}

fn go_back(store: AppStore, st: St) {
    let mut target = None;
    st.history.update(|h| target = h.pop());
    let cur = store.finder_path.get_untracked().to_string();
    let t = target.unwrap_or_else(|| parent_path(&cur));
    if t != cur {
        st.back_skip.set(true);
        store.finder_path.set(SharedString::from(t));
    }
}

fn go_up(store: AppStore) {
    let cur = store.finder_path.get_untracked().to_string();
    if cur != "/" {
        store.finder_path.set(SharedString::from(parent_path(&cur)));
    }
}

fn open_download(store: AppStore, entry: &FinderEntry) {
    let _ = open_url(store.api.download_url(&entry.path, false));
}

fn download_or_export_entry(store: AppStore, entry: FinderEntry) {
    if store.is_desktop_native() {
        save_as(store, entry);
    } else {
        open_download(store, &entry);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn save_as(store: AppStore, entry: FinderEntry) {
    spawn(async move {
        let dlg = nsh_core::file_dialog::SaveDialog::new()
            .title("导出文件")
            .file_name(entry.name.clone());
        match pick_save_path(dlg).await {
            Ok(Some(path)) => {
                if let Some(backend) = crate::backend::native_backend() {
                    let src = entry.path.clone();
                    let dest = path.to_string_lossy().into_owned();
                    let exported = crate::backend::run_blocking(move || {
                        backend.export_local_file(&src, &dest)
                    })
                    .await;
                    match exported {
                        Ok(_) => {
                            store.show_toast(format!("已导出到 {}", path.display()), false);
                            return;
                        }
                        Err(err) if err == "unsupported" => {}
                        Err(err) => {
                            store.show_toast(format!("导出失败: {err}"), true);
                            return;
                        }
                    }
                }
                match store.api.get_fs_download_bytes(&entry.path).await {
                    Ok(bytes) => match std::fs::write(&path, &bytes) {
                        Ok(()) => store.show_toast(format!("已导出到 {}", path.display()), false),
                        Err(e) => store.show_toast(format!("写入失败: {e}"), true),
                    },
                    Err(e) => {
                        store.show_toast(format!("导出失败: {e}"), true);
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                store.show_toast(format!("无法打开保存对话框: {e}"), true);
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn save_as(store: AppStore, entry: FinderEntry) {
    open_download(store, &entry);
}

async fn upload_files(store: AppStore, st: St, dir: String, files: Vec<(String, Vec<u8>)>) {
    let n = files.len();
    let mut okc = 0usize;
    for (i, (name, bytes)) in files.into_iter().enumerate() {
        let _ = st.upload_msg.try_set(Some(upload_progress_text(
            i + 1,
            n,
            &name,
            bytes.len() as u64,
        )));
        match store.api.post_fs_upload(&dir, &name, false, bytes).await {
            Ok(_) => okc += 1,
            Err(e) => store.show_toast(format!("上传 {name} 失败: {e}"), true),
        }
    }
    let _ = st.upload_msg.try_set(None);
    if okc > 0 {
        store.show_toast(format!("已上传 {okc}/{n} 个文件"), false);
    }
    if let Some(cur) = st.reload.try_get() {
        let _ = st.reload.try_set(cur.wrapping_add(1));
    }
}

fn pick_and_upload(store: AppStore, st: St) {
    let dir = store.finder_path.get_untracked().to_string();
    #[cfg(not(target_arch = "wasm32"))]
    if store.is_desktop_native() && crate::backend::native_backend().is_some() {
        spawn(async move {
            let dlg = nsh_core::file_dialog::OpenDialog::files()
                .title("选择要导入的文件")
                .button_label("导入")
                .multiple(true);
            match pick_paths(dlg).await {
                Ok(Some(paths)) if !paths.is_empty() => {
                    let mut imported = 0usize;
                    let mut fallback_files = Vec::new();
                    for path in paths {
                        let mut handled = false;
                        if let Some(backend) = crate::backend::native_backend() {
                            let src = path.to_string_lossy().into_owned();
                            let dst = dir.clone();
                            let res = crate::backend::run_blocking(move || {
                                backend.import_local_file(&src, &dst)
                            })
                            .await;
                            match res {
                                Ok(_) => {
                                    imported += 1;
                                    handled = true;
                                }
                                Err(err) if err == "unsupported" => {}
                                Err(err) => {
                                    store.show_toast(
                                        format!("导入 {} 失败: {err}", path.display()),
                                        true,
                                    );
                                    handled = true;
                                }
                            }
                        }
                        if !handled
                            && let (Some(name), Ok(bytes)) =
                                (path.file_name(), std::fs::read(&path))
                        {
                            fallback_files.push((name.to_string_lossy().into_owned(), bytes));
                        }
                    }
                    if imported > 0 {
                        store.show_toast(format!("已导入 {imported} 个文件"), false);
                        st.bump();
                    }
                    if !fallback_files.is_empty() {
                        upload_files(store, st, dir, fallback_files).await;
                    }
                }
                Ok(_) => {}
                Err(e) => store.show_toast(format!("无法打开文件选择器: {e}"), true),
            }
        });
        return;
    }
    spawn(async move {
        let picked = pick_files(nsh_core::picker::FilePickRequest::new(true, 64)).await;
        if picked.is_empty() {
            return;
        }
        let files = picked
            .into_iter()
            .map(|f| (f.name.clone(), f.data.bytes().to_vec()))
            .collect();
        upload_files(store, st, dir, files).await;
    });
}

fn handle_drop(store: AppStore, st: St, reason: Option<&'static str>, ev: &FileDropEvent) {
    if let Some(r) = reason {
        store.show_toast(format!("无法上传: {r}"), true);
        return;
    }
    let dir = store.finder_path.get_untracked().to_string();
    #[allow(unused_mut)]
    let mut files: Vec<(String, Vec<u8>)> = ev
        .files
        .iter()
        .map(|f| (f.name.clone(), f.data.bytes().to_vec()))
        .collect();
    #[cfg(not(target_arch = "wasm32"))]
    let mut local_paths: Vec<String> = Vec::new();
    #[cfg(not(target_arch = "wasm32"))]
    for uri in &ev.uris {
        if let Some(p) = file_uri_to_path(uri) {
            local_paths.push(p);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !local_paths.is_empty() {
        let dir_for_import = dir.clone();
        spawn(async move {
            let mut imported = 0usize;
            let mut remaining: Vec<(String, Vec<u8>)> = files;
            for p in local_paths {
                let mut done = false;
                if let Some(backend) = crate::backend::native_backend() {
                    let src = p.clone();
                    let dst = dir_for_import.clone();
                    let res = crate::backend::run_blocking(move || {
                        backend.import_local_file(&src, &dst)
                    })
                    .await;
                    match res {
                        Ok(_) => {
                            imported += 1;
                            done = true;
                        }
                        Err(err) if err == "unsupported" => {}
                        Err(err) => {
                            store.show_toast(format!("导入 {p} 失败: {err}"), true);
                            done = true;
                        }
                    }
                }
                if !done {
                    let path = std::path::Path::new(&p);
                    if let (Some(name), Ok(bytes)) = (path.file_name(), std::fs::read(path)) {
                        remaining.push((name.to_string_lossy().into_owned(), bytes));
                    }
                }
            }
            if imported > 0 {
                store.show_toast(format!("已导入 {imported} 个文件"), false);
                st.bump();
            }
            if !remaining.is_empty() {
                upload_files(store, st, dir_for_import, remaining).await;
            }
        });
        return;
    }
    if files.is_empty() {
        return;
    }
    spawn(async move { upload_files(store, st, dir, files).await });
}

fn open_preview(store: AppStore, st: St, entry: FinderEntry) {
    st.selected.set(Some(entry.clone()));
    st.preview.set(PreviewState::Idle);
    match preview_kind(&entry) {
        PreviewKind::Text => {
            st.preview.set(PreviewState::Loading);
            let path = entry.path.clone();
            spawn(async move {
                let res = store.api.get_fs_preview_text(&path).await;
                let still = st
                    .modal
                    .try_get()
                    .is_some_and(|m| matches!(m, Modal::Preview(e) if e.path == path));
                if !still {
                    return;
                }
                match res {
                    Ok(p) => {
                        let _ = st.preview.try_set(PreviewState::Text {
                            content: p.text_content.unwrap_or_default(),
                            truncated: p.truncated,
                        });
                    }
                    Err(e) => {
                        let _ = st.preview.try_set(PreviewState::Failed(e.to_string()));
                    }
                }
            });
        }
        PreviewKind::Image => {
            let use_native_bytes = cfg!(not(target_arch = "wasm32"))
                && crate::backend::native_backend().is_some();
            if use_native_bytes {
                if entry.size_bytes > 16 * 1024 * 1024 {
                    st.preview
                        .set(PreviewState::Failed("图片超过 16 MiB，请导出后查看".to_owned()));
                } else {
                    st.preview.set(PreviewState::Loading);
                    let path = entry.path.clone();
                    let mime = image_mime_for_entry(&entry);
                    spawn(async move {
                        let res = store.api.get_fs_download_bytes(&path).await;
                        let still = st
                            .modal
                            .try_get()
                            .is_some_and(|m| matches!(m, Modal::Preview(e) if e.path == path));
                        if !still {
                            return;
                        }
                        match res {
                            Ok(bytes) => {
                                let src = format!("data:{mime};base64,{}", encode_base64(&bytes));
                                let _ = st.preview.try_set(PreviewState::ImageReady { src });
                            }
                            Err(e) => {
                                let _ = st.preview.try_set(PreviewState::Failed(e.to_string()));
                            }
                        }
                    });
                }
            } else {
                st.preview.set(PreviewState::ImageReady {
                    src: store.api.download_url(&entry.path, true),
                });
            }
        }
        PreviewKind::Binary => {}
    }
    st.modal.set(Modal::Preview(entry));
}

fn open_entry(store: AppStore, st: St, entry: FinderEntry) {
    if entry.is_dir() {
        st.selected.set(None);
        store.finder_path.set(SharedString::from(entry.path));
    } else {
        open_preview(store, st, entry);
    }
}

fn quick_copy(store: AppStore, st: St, entry: FinderEntry) {
    let dst = join_path(&parent_path(&entry.path), &copy_name(&entry.name));
    st.busy.set(true);
    spawn(async move {
        match store
            .api
            .post_fs_copy(&entry.path, Some(&dst), None, false)
            .await
        {
            Ok(r) => store.show_toast(
                format!("已创建副本 {} ({} ms)", r.path, r.elapsed_ms),
                false,
            ),
            Err(e) => store.show_toast(format!("创建副本失败: {e}"), true),
        }
        let _ = st.busy.try_set(false);
        if let Some(cur) = st.reload.try_get() {
        let _ = st.reload.try_set(cur.wrapping_add(1));
    }
    });
}

fn open_copy_to(store: AppStore, st: St, entry: FinderEntry) {
    let targets = store
        .status
        .with_untracked(|s| cross_copy_targets(&s.mounts, &entry.path));
    st.input.set(SharedString::from(
        targets.first().map(|t| t.path.clone()).unwrap_or_default(),
    ));
    st.input2.set(SharedString::from(entry.name.clone()));
    st.copy_done.set(None);
    st.modal.set(Modal::CopyTo(entry));
}

fn submit_copy_to(store: AppStore, st: St, entry: FinderEntry) {
    let dir = st.input.get_untracked().trim().to_owned();
    let name = st.input2.get_untracked().trim().to_owned();
    let targets = store
        .status
        .with_untracked(|s| cross_copy_targets(&s.mounts, &entry.path));
    if !is_valid_name(&name) {
        store.show_toast("文件名无效", true);
        return;
    }
    if !target_allows(&targets, &dir) {
        store.show_toast("目标目录必须位于某块可读写硬盘内", true);
        return;
    }
    let dst = join_path(&dir, &name);
    st.busy.set(true);
    spawn(async move {
        match store
            .api
            .post_fs_copy(&entry.path, Some(&dst), None, false)
            .await
        {
            Ok(r) => {
                store.show_toast(format!("已复制到 {}", r.path), false);
                let _ = st.copy_done.try_set(Some(dir));
            }
            Err(e) => store.show_toast(format!("跨盘复制失败: {e}"), true),
        }
        let _ = st.busy.try_set(false);
    });
}

fn submit_name_dialog(store: AppStore, st: St) {
    let name = st.input.get_untracked().trim().to_owned();
    if !is_valid_name(&name) {
        store.show_toast("名称无效 (不能为空或包含 /)", true);
        return;
    }
    let modal = st.modal.get_untracked();
    let cur = store.finder_path.get_untracked().to_string();
    st.busy.set(true);
    spawn(async move {
        let res = match &modal {
            Modal::Mkdir => store
                .api
                .post_fs_mkdir(&join_path(&cur, &name))
                .await
                .map(|_| format!("已创建文件夹 {name}")),
            Modal::Rename(e) => store
                .api
                .post_fs_rename(&e.path, &join_path(&parent_path(&e.path), &name), false)
                .await
                .map(|_| format!("已重命名为 {name}")),
            _ => {
                st.busy.set(false);
                return;
            }
        };
        match res {
            Ok(msg) => {
                store.show_toast(msg, false);
                let _ = st.modal.try_set(Modal::None);
                if let Some(cur) = st.reload.try_get() {
        let _ = st.reload.try_set(cur.wrapping_add(1));
    }
            }
            Err(e) => store.show_toast(e.to_string(), true),
        }
        let _ = st.busy.try_set(false);
    });
}

fn submit_delete(store: AppStore, st: St, entry: FinderEntry) {
    st.busy.set(true);
    spawn(async move {
        match store.api.post_fs_delete(&[entry.path.clone()]).await {
            Ok(r) => {
                store.show_toast(format!("已删除 {} 项", r.deleted.max(1)), false);
                let _ = st.modal.try_set(Modal::None);
                if let Some(cur) = st.reload.try_get() {
        let _ = st.reload.try_set(cur.wrapping_add(1));
    }
            }
            Err(e) => store.show_toast(format!("删除失败: {e}"), true),
        }
        let _ = st.busy.try_set(false);
    });
}

// ---------------------------------------------------------------------------
// 视图
// ---------------------------------------------------------------------------

pub fn finder_view(store: AppStore) -> AnyElement {
    store.sync_finder_path_for_selection(true);
    let st = St::new(&store.finder_path.get_untracked());
    effect(move || load_dir(store, st));

    let path = computed(move || store.finder_path.get().to_string());
    let read_only = computed(move || {
        let p = path.get();
        let list_ro = st
            .listing
            .with(|l| l.as_ref().map(|l| l.read_only).unwrap_or(false));
        list_ro
            || store.status.with(|s| {
                mount_for_path(&s.mounts, &p)
                    .map(|m| m.read_only)
                    .unwrap_or(false)
            })
    });
    let write_reason = computed(move || {
        write_gate_with_mounts(&store.active_mounts(), &path.get(), read_only.get())
    });
    let mounts_count = computed(move || store.active_mounts().len());
    let total_volumes = computed(move || {
        store
            .active_mounts()
            .iter()
            .map(|m| m.volumes.len().max(1))
            .sum::<usize>()
    });

    view()
        .w_full()
        .flex_1()
        .min_h_0()
        .flex_col()
        .bg(move || tokens::background())
        .child(when(
            move || mounts_count.get() >= 2 || total_volumes.get() >= 2,
            move || volume_switcher_strip(store, path, mounts_count),
        ))
        .child(main_panel(store, st, path, read_only, write_reason))
        .child(name_dialog(store, st))
        .child(delete_dialog(store, st))
        .child(copy_to_dialog(store, st))
        .into_element()
}

fn volume_switcher_strip(
    store: AppStore,
    path: Memo<String>,
    mounts_count: Memo<usize>,
) -> AnyElement {
    scroll()
        .horizontal()
        .scrollbar(false)
        .w_full()
        .bg(move || tokens::surface())
        .border_b_1()
        .border_color(move || tokens::border())
        .child(
            view()
                .flex_row()
                .items_center()
                .px(px(tokens::SPACE_4))
                .py(px(6.0))
                .gap(px(tokens::SPACE_2))
                .child(when(
                    move || mounts_count.get() >= 2,
                    move || {
                        wp::button("全部已挂载盘")
                            .preserve_case(true)
                            .small()
                            .variant(move || {
                                if path.get() == "/" {
                                    wp::ButtonVariant::Primary
                                } else {
                                    wp::ButtonVariant::Secondary
                                }
                            })
                            .on_press(move || store.finder_path.set(SharedString::from("/")))
                    },
                ))
                .child(each(
                    move || store.active_mounts(),
                    |m: &MountedDiskEntry| m.mount_id.clone(),
                    move |sig, _| {
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_1))
                            .child(each(
                                move || {
                                    let m = sig.get();
                                    if m.volumes.is_empty() {
                                        vec![(m.display_name.clone(), m.finder_root.clone())]
                                    } else {
                                        m.volumes
                                            .iter()
                                            .map(|v| {
                                                let fp = v
                                                    .finder_path
                                                    .clone()
                                                    .filter(|s| !s.is_empty())
                                                    .unwrap_or_else(|| m.finder_root.clone());
                                                (v.name.clone(), fp)
                                            })
                                            .collect()
                                    }
                                },
                                |item: &(String, String)| format!("{}:{}", item.0, item.1),
                                move |vol_sig, _| {
                                    let fp_cmp = vol_sig.get_untracked().1;
                                    let fp_click = fp_cmp.clone();
                                    wp::button(move || vol_sig.get().0)
                                        .preserve_case(true)
                                        .small()
                                        .variant(move || {
                                            if !fp_cmp.is_empty() && path.get() == fp_cmp {
                                                wp::ButtonVariant::Primary
                                            } else {
                                                wp::ButtonVariant::Secondary
                                            }
                                        })
                                        .on_press(move || {
                                            if !fp_click.is_empty() {
                                                store
                                                    .finder_path
                                                    .set(SharedString::from(fp_click.clone()));
                                            }
                                        })
                                },
                            ))
                    },
                )),
        )
        .into_element()
}

fn main_panel(
    store: AppStore,
    st: St,
    path: Memo<String>,
    read_only: Memo<bool>,
    write_reason: Memo<Option<&'static str>>,
) -> AnyElement {
    let preview_open = computed(move || st.modal.with(|m| matches!(m, Modal::Preview(_))));
    view()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .w_full()
        .flex_col()
        .p(px(tokens::SPACE_4))
        .gap(px(tokens::SPACE_3))
        .child(toolbar(store, st, path, read_only, write_reason))
        .child(
            view()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex_row()
                .gap(px(tokens::SPACE_3))
                .child(
                    view()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .bg(move || tokens::surface())
                        .border_1()
                        .border_color(move || tokens::border())
                        .on_file_drop(move |ev: &FileDropEvent| {
                            handle_drop(store, st, write_reason.get_untracked(), ev);
                        })
                        .child(
                            scroll()
                                .w_full()
                                .h_full()
                                .child(content_area(store, st, path, write_reason)),
                        ),
                )
                .child(when(
                    move || preview_open.get(),
                    move || inline_preview_pane(store, st),
                )),
        )
        .into_element()
}

fn toolbar(
    store: AppStore,
    st: St,
    path: Memo<String>,
    read_only: Memo<bool>,
    write_reason: Memo<Option<&'static str>>,
) -> AnyElement {
    let at_root = computed(move || path.get() == "/");
    view()
        .w_full()
        .flex_col()
        .gap(px(tokens::SPACE_2))
        .p(px(tokens::SPACE_3))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .min_w_0()
                        .child(
                            wp::button("后退")
                                .secondary()
                                .small()
                                .disabled(move || {
                                    path.get() == "/" && st.history.with(Vec::is_empty)
                                })
                                .on_press(move || go_back(store, st)),
                        )
                        .child(
                            wp::button("上级目录")
                                .secondary()
                                .small()
                                .disabled(move || at_root.get())
                                .on_press(move || go_up(store)),
                        )
                        .child(each(
                            move || {
                                breadcrumbs(&path.get())
                                    .into_iter()
                                    .enumerate()
                                    .collect::<Vec<(usize, (String, String))>>()
                            },
                            |item: &(usize, (String, String))| item.1.1.clone(),
                            move |crumb, _| {
                                view()
                                    .flex_row()
                                    .items_center()
                                    .child(when(move || crumb.get().0 > 0, || wp::caption(">")))
                                    .child(
                                        wp::button(move || crumb.get().1.0)
                                            .preserve_case(true)
                                            .ghost()
                                            .small()
                                            .on_press(move || {
                                                st.selected.set(None);
                                                store.finder_path.set(SharedString::from(
                                                    crumb.get_untracked().1.1,
                                                ))
                                            }),
                                    )
                            },
                        ))
                        .child(when(
                            move || !at_root.get() && read_only.get(),
                            || wp::badge("只读").variant(BadgeVariant::Warning),
                        ))
                        .child(when(
                            move || !at_root.get() && !read_only.get(),
                            || wp::badge("可读写").variant(BadgeVariant::Success),
                        )),
                )
                .child(wp::caption(move || format!("当前路径: {}", path.get()))),
        )
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(
                    view().w(px(220.0)).child(
                        wp::input()
                            .small()
                            .placeholder("搜索文件名")
                            .value(move || Some(st.search.get()))
                            .on_change(move |v: &SharedString| st.search.set(v.clone())),
                    ),
                )
                .child(
                    wp::button(move || if st.grid.get() { "列表视图" } else { "磁贴视图" })
                        .secondary()
                        .small()
                        .on_press(move || st.grid.update(|g| *g = !*g)),
                )
                .child(crate::views::compact_toggle(
                    "显示隐藏文件",
                    move || st.show_hidden.get(),
                    false,
                    "",
                    "",
                    move |v| st.show_hidden.set(v),
                ))
                .child(
                    wp::button("刷新")
                        .secondary()
                        .small()
                        .on_press(move || st.bump()),
                )
                .child(
                    wp::button("新建文件夹")
                        .secondary()
                        .small()
                        .disabled(move || write_reason.get().is_some() || st.busy.get())
                        .on_press(move || {
                            st.input.set(SharedString::default());
                            st.modal.set(Modal::Mkdir);
                        }),
                )
                .child(
                    wp::button(move || {
                        if store.is_desktop_native() && crate::backend::native_backend().is_some() {
                            "导入文件"
                        } else {
                            "上传文件"
                        }
                    })
                    .small()
                    .primary()
                    .disabled(move || {
                        write_reason.get().is_some() || st.upload_msg.with(Option::is_some)
                    })
                    .on_press(move || pick_and_upload(store, st)),
                )
                .child(
                    wp::button("创建副本")
                        .secondary()
                        .small()
                        .disabled(move || {
                            write_reason.get().is_some()
                                || st.busy.get()
                                || st.selected.with(Option::is_none)
                        })
                        .on_press(move || {
                            if let Some(e) = st.selected.get_untracked() {
                                quick_copy(store, st, e);
                            }
                        }),
                )
                .child(when(
                    move || store.active_mounts().len() >= 2,
                    move || {
                        let can_cross_selected = computed(move || {
                            let Some(e) = st.selected.get() else {
                                return false;
                            };
                            store
                                .status
                                .with(|s| !cross_copy_targets(&s.mounts, &e.path).is_empty())
                        });
                        wp::button("复制到其他硬盘...")
                            .secondary()
                            .small()
                            .disabled(move || !can_cross_selected.get())
                            .on_press(move || {
                                if let Some(e) = st.selected.get_untracked() {
                                    open_copy_to(store, st, e);
                                }
                            })
                    },
                ))
                .child(when(
                    move || store.is_desktop_native() || store.status.with(|s| s.desktop_gui),
                    move || {
                        wp::button("在系统文件管理器中打开")
                            .secondary()
                            .small()
                            .on_press(move || {
                                let p = store.finder_path.get_untracked().to_string();
                                let mounts = store.active_mounts();
                                let matched = mount_for_path(&mounts, &p);
                                let id = matched
                                    .map(|m| m.mount_id.clone())
                                    .filter(|s| !s.trim().is_empty());
                                let host_fallback = matched
                                    .map(|m| m.mount_point.clone())
                                    .or_else(|| {
                                        let mp = store.status.with_untracked(|s| s.mount_point.clone());
                                        (!mp.trim().is_empty()).then_some(mp)
                                    });
                                let logical = if p == "/" { None } else { Some(p) };
                                store.open_host_folder(logical, id, host_fallback);
                            })
                    },
                )),
        )
        .child(when(
            move || write_reason.get().is_some(),
            move || wp::caption(move || write_reason.get().unwrap_or("").to_owned()),
        ))
        .child(when(
            move || st.upload_msg.with(Option::is_some),
            move || wp::body(move || st.upload_msg.get().unwrap_or_default()),
        ))
        .into_element()
}

fn visible_entries(st: St) -> Vec<FinderEntry> {
    let show_hidden = st.show_hidden.get();
    let q = st.search.get().trim().to_lowercase();
    let mut list: Vec<FinderEntry> = st
        .listing
        .with(|l| l.as_ref().map(|l| l.entries.clone()).unwrap_or_default());
    list.retain(|e| {
        (show_hidden || !is_hidden_name(&e.name))
            && (q.is_empty() || e.name.to_lowercase().contains(&q))
    });
    list.sort_by(|a, b| {
        b.is_dir()
            .cmp(&a.is_dir())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    list
}

fn content_area(
    store: AppStore,
    st: St,
    path: Memo<String>,
    write_reason: Memo<Option<&'static str>>,
) -> AnyElement {
    let entries = computed(move || visible_entries(st));
    view()
        .w_full()
        .flex_col()
        .p(px(tokens::SPACE_3))
        .gap(px(tokens::SPACE_2))
        .child(when(
            move || st.loading.get(),
            || {
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(tokens::SPACE_2))
                    .child(wp::spinner().active(true))
                    .child(wp::body("正在加载目录..."))
            },
        ))
        .child(when(
            move || st.error.with(Option::is_some),
            move || {
                view()
                    .w_full()
                    .p(px(tokens::SPACE_3))
                    .border_l(px(tokens::ACCENT_BAR))
                    .border_l_color(move || tokens::danger())
                    .bg(move || tokens::inset())
                    .child(wp::body(move || {
                        format!("目录加载失败: {}", st.error.get().unwrap_or_default())
                    }))
            },
        ))
        .child(when(
            move || is_virtual_root_path(&store.active_mounts(), &path.get()),
            move || virtual_root(store),
        ))
        .child(when(
            move || {
                !is_virtual_root_path(&store.active_mounts(), &path.get())
                    && !st.loading.get()
                    && st.error.with(Option::is_none)
                    && entries.with(Vec::is_empty)
            },
            || wp::caption("此目录没有可显示的文件 (可拖放文件到此处上传)"),
        ))
        .child(when(
            move || !is_virtual_root_path(&store.active_mounts(), &path.get()) && !st.grid.get(),
            move || {
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(0.0))
                    .child(when(
                        move || !entries.with(Vec::is_empty),
                        || {
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .gap(px(tokens::SPACE_2))
                                .px(px(tokens::SPACE_2))
                                .py(px(6.0))
                                .bg(move || tokens::inset())
                                .border_b_1()
                                .border_color(move || tokens::border())
                                .child(view().w(px(16.0)).flex_shrink_0())
                                .child(view().flex_1().min_w(px(140.0)).child(wp::caption("名称")))
                                .child(
                                    view()
                                        .w(px(88.0))
                                        .flex_shrink_0()
                                        .child(wp::caption("类型 / 大小")),
                                )
                                .child(
                                    view()
                                        .w(px(120.0))
                                        .flex_shrink_0()
                                        .child(wp::caption("修改时间")),
                                )
                                .child(
                                    view()
                                        .w(px(188.0))
                                        .flex_shrink_0()
                                        .flex_row()
                                        .justify_end()
                                        .child(wp::caption("操作")),
                                )
                        },
                    ))
                    .child(each(
                        move || entries.get(),
                        |e: &FinderEntry| e.path.clone(),
                        move |sig, _| list_row(store, st, sig, write_reason),
                    ))
            },
        ))
        .child(when(
            move || !is_virtual_root_path(&store.active_mounts(), &path.get()) && st.grid.get(),
            move || {
                view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(tokens::SPACE_2))
                    .child(each(
                        move || entries.get(),
                        |e: &FinderEntry| e.path.clone(),
                        move |sig, _| grid_tile(store, st, sig, write_reason),
                    ))
            },
        ))
        .child(when(
            move || st.listing.with(|l| l.as_ref().is_some_and(|l| l.truncated)),
            || wp::caption("目录条目过多，仅显示部分结果"),
        ))
        .into_element()
}

fn virtual_root(store: AppStore) -> AnyElement {
    view()
        .w_full()
        .flex_col()
        .gap(px(tokens::SPACE_2))
        .child(wp::subtitle("已挂载硬盘"))
        .child(when(
            move || store.status.with(|s| s.mounts.is_empty()),
            || wp::caption("当前没有已挂载硬盘，请先在“卷与概览”中挂载。"),
        ))
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .gap(px(tokens::SPACE_3))
                .child(each(
                    move || store.active_mounts(),
                    |m: &MountedDiskEntry| m.mount_id.clone(),
                    move |sig, _| {
                        view()
                            .w(px(260.0))
                            .flex_col()
                            .gap(px(tokens::SPACE_1))
                            .p(px(tokens::SPACE_3))
                            .bg(move || tokens::inset())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::accent())
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(tokens::SPACE_2))
                                    .child(wp::wp_icon(IconName::Disk).size(20.0))
                                    .child(wp::body(move || sig.get().display_name))
                                    .child(wp::badge(move || {
                                        if sig.get().read_only { "只读" } else { "读写" }
                                    })),
                            )
                            .child(wp::caption(move || sig.get().finder_root))
                            .child(wp::button("打开").small().primary().on_press(move || {
                                let r = sig.get_untracked().finder_root;
                                if !r.is_empty() {
                                    store.finder_path.set(SharedString::from(r));
                                }
                            }))
                    },
                )),
        )
        .into_element()
}

fn entry_icon_el(sig: ReadSignal<FinderEntry>, size: f32) -> AnyElement {
    view()
        .child(when(
            move || sig.get().is_dir(),
            move || wp::wp_icon(IconName::Folder).size(size),
        ))
        .child(when(
            move || !sig.get().is_dir() && preview_kind(&sig.get()) == PreviewKind::Image,
            move || wp::wp_icon(IconName::Image).size(size),
        ))
        .child(when(
            move || !sig.get().is_dir() && preview_kind(&sig.get()) != PreviewKind::Image,
            move || wp::wp_icon(IconName::File).size(size),
        ))
        .into_element()
}

fn entry_size_text(e: &FinderEntry) -> String {
    if e.is_dir() {
        "文件夹".to_owned()
    } else {
        format_bytes(e.size_bytes)
    }
}

fn list_row(
    store: AppStore,
    st: St,
    sig: ReadSignal<FinderEntry>,
    write_reason: Memo<Option<&'static str>>,
) -> AnyElement {
    let is_selected = computed(move || {
        let p = sig.get().path;
        st.selected
            .with(|s| s.as_ref().is_some_and(|sel| sel.path == p))
    });
    view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(tokens::SPACE_2))
        .px(px(tokens::SPACE_2))
        .py(px(tokens::SPACE_1))
        .bg(move || {
            if is_selected.get() {
                tokens::selected_fill()
            } else {
                AdaptiveColor::TRANSPARENT
            }
        })
        .border_t_1()
        .border_color(move || tokens::border())
        .on_press(move || st.selected.set(Some(sig.get_untracked())))
        .child(entry_icon_el(sig, 16.0))
        .child(
            view().flex_1().min_w(px(140.0)).child(
                wp::button(move || sig.get().name)
                    .preserve_case(true)
                    .ghost()
                    .small()
                    .on_press(move || open_entry(store, st, sig.get_untracked())),
            ),
        )
        .child(
            view()
                .w(px(88.0))
                .flex_shrink_0()
                .child(wp::caption(move || entry_size_text(&sig.get()))),
        )
        .child(
            view()
                .w(px(120.0))
                .flex_shrink_0()
                .child(wp::caption(move || format_time(sig.get().modified_ms))),
        )
        .child(
            view()
                .w(px(188.0))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(entry_actions(store, st, sig, write_reason)),
        )
        .into_element()
}

fn grid_tile(
    store: AppStore,
    st: St,
    sig: ReadSignal<FinderEntry>,
    write_reason: Memo<Option<&'static str>>,
) -> AnyElement {
    let is_selected = computed(move || {
        let p = sig.get().path;
        st.selected
            .with(|s| s.as_ref().is_some_and(|sel| sel.path == p))
    });
    view()
        .w(px(184.0))
        .flex_col()
        .gap(px(tokens::SPACE_1))
        .p(px(tokens::SPACE_2))
        .bg(move || {
            if is_selected.get() {
                tokens::selected_fill()
            } else {
                tokens::inset()
            }
        })
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || {
            if sig.get().is_dir() || is_selected.get() {
                tokens::accent()
            } else {
                tokens::border()
            }
        })
        .on_press(move || st.selected.set(Some(sig.get_untracked())))
        .child(entry_icon_el(sig, 28.0))
        .child(
            wp::button(move || sig.get().name)
                .preserve_case(true)
                .ghost()
                .small()
                .on_press(move || open_entry(store, st, sig.get_untracked())),
        )
        .child(wp::caption(move || entry_size_text(&sig.get())))
        .child(entry_actions(store, st, sig, write_reason))
        .into_element()
}

fn entry_actions(
    store: AppStore,
    st: St,
    sig: ReadSignal<FinderEntry>,
    write_reason: Memo<Option<&'static str>>,
) -> AnyElement {
    view()
        .flex_row()
        .flex_shrink_0()
        .gap(px(tokens::SPACE_1))
        .child(when(
            move || !sig.get().is_dir(),
            move || {
                wp::button(move || {
                    if store.is_desktop_native() {
                        "导出"
                    } else {
                        "下载"
                    }
                })
                .secondary()
                .small()
                .on_press(move || download_or_export_entry(store, sig.get_untracked()))
            },
        ))
        .child(
            wp::button("重命名")
                .secondary()
                .small()
                .disabled(move || write_reason.get().is_some())
                .on_press(move || {
                    let e = sig.get_untracked();
                    st.selected.set(Some(e.clone()));
                    st.input.set(SharedString::from(e.name.clone()));
                    st.modal.set(Modal::Rename(e));
                }),
        )
        .child(
            wp::button("删除")
                .small()
                .danger()
                .disabled(move || write_reason.get().is_some())
                .on_press(move || {
                    let e = sig.get_untracked();
                    st.selected.set(Some(e.clone()));
                    st.modal.set(Modal::Delete(e));
                }),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// 弹窗
// ---------------------------------------------------------------------------

fn modal_open(st: St, f: fn(&Modal) -> bool) -> impl Fn() -> Option<bool> + 'static {
    move || Some(st.modal.with(f))
}

fn preview_entry(st: St) -> Option<FinderEntry> {
    match st.modal.get() {
        Modal::Preview(e) => Some(e),
        _ => None,
    }
}

fn inline_preview_pane(store: AppStore, st: St) -> AnyElement {
    let kind = computed(move || preview_entry(st).map(|e| preview_kind(&e)));
    view()
        .w(px(300.0))
        .h_full()
        .flex_shrink_0()
        .flex_col()
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .child(
            view()
                .w_full()
                .px(px(tokens::SPACE_3))
                .py(px(tokens::SPACE_2))
                .border_b_1()
                .border_color(move || tokens::border())
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(
                    text(move || preview_entry(st).map(|e| e.name).unwrap_or_default())
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .number_of_lines(1),
                )
                .child(wp::button("关闭").ghost().small().on_press(move || st.close())),
        )
        .child(
            scroll().w_full().flex_1().min_h_0().child(
                view()
                    .w_full()
                    .flex_col()
                    .p(px(tokens::SPACE_3))
                    .gap(px(tokens::SPACE_2))
                    .child(wp::caption(move || {
                        preview_entry(st)
                            .map(|e| {
                                format!(
                                    "{} · {}",
                                    format_bytes(e.size_bytes),
                                    format_time(e.modified_ms)
                                )
                            })
                            .unwrap_or_default()
                    }))
                    .child(when(
                        move || kind.get() == Some(PreviewKind::Image),
                        move || {
                            view()
                                .w_full()
                                .child(dynamic(move || match st.preview.get() {
                                    PreviewState::Loading => {
                                        wp::caption("正在加载图片预览...").into_element()
                                    }
                                    PreviewState::Failed(err) => text(format!("预览失败: {err}"))
                                        .text_size(px(tokens::TYPE_CAPTION))
                                        .text_color(move || tokens::danger())
                                        .into_element(),
                                    PreviewState::ImageReady { src } => image(src)
                                        .w_full()
                                        .h(px(220.0))
                                        .into_element(),
                                    _ => view().into_element(),
                                }))
                        },
                    ))
                    .child(when(
                        move || kind.get() == Some(PreviewKind::Text),
                        move || {
                            view()
                                .w_full()
                                .p(px(tokens::SPACE_2))
                                .bg(move || tokens::inset())
                                .border_1()
                                .border_color(move || tokens::border())
                                .child(
                                    text(move || match st.preview.get() {
                                        PreviewState::Loading => "正在加载预览...".to_owned(),
                                        PreviewState::Failed(e) => format!("预览失败: {e}"),
                                        PreviewState::Text { content, truncated } => {
                                            if truncated {
                                                format!("{content}\n\n[已截断，仅显示前 128 KiB]")
                                            } else {
                                                content
                                            }
                                        }
                                        PreviewState::ImageReady { .. } => String::new(),
                                        PreviewState::Idle => String::new(),
                                    })
                                    .font_family(tokens::font_mono())
                                    .text_size(px(12.0)),
                                )
                        },
                    ))
                    .child(when(
                        move || kind.get() == Some(PreviewKind::Binary),
                        || wp::caption("此文件类型暂不支持预览。"),
                    )),
            ),
        )
        .child(
            view()
                .w_full()
                .p(px(tokens::SPACE_2))
                .border_t_1()
                .border_color(move || tokens::border())
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(
                    wp::button(move || {
                        if store.is_desktop_native() {
                            "导出..."
                        } else {
                            "下载"
                        }
                    })
                    .primary()
                    .small()
                    .on_press(move || {
                        if let Some(e) = preview_entry(st) {
                            download_or_export_entry(store, e);
                        }
                    }),
                )
                .child(
                    wp::button("创建副本")
                        .secondary()
                        .small()
                        .disabled(move || {
                            let Some(e) = preview_entry(st) else {
                                return true;
                            };
                            let mounts = store.active_mounts();
                            let ro = mount_for_path(&mounts, &e.path)
                                .is_some_and(|m| m.read_only);
                            ro || st.busy.get()
                        })
                        .on_press(move || {
                            if let Some(e) = preview_entry(st) {
                                quick_copy(store, st, e);
                            }
                        }),
                ),
        )
        .into_element()
}

fn name_dialog(store: AppStore, st: St) -> AnyElement {
    wp::dialog()
        .open(modal_open(st, |m| {
            matches!(m, Modal::Mkdir | Modal::Rename(_))
        }))
        .on_open_change(move |o: &bool| {
            if !*o {
                st.close();
            }
        })
        .child(
            wp::dialog_content()
                .child(
                    wp::dialog_header()
                        .child(wp::dialog_title().text(move || match st.modal.get() {
                            Modal::Rename(_) => "重命名",
                            _ => "新建文件夹",
                        }))
                        .child(
                            wp::dialog_description()
                                .text(move || format!("位置: {}", store.finder_path.get())),
                        ),
                )
                .child(
                    wp::field().label("名称").child(
                        wp::input()
                            .value(move || Some(st.input.get()))
                            .on_change(move |v: &SharedString| st.input.set(v.clone()))
                            .on_submit(move |_: &SharedString| {
                                if !st.busy.get_untracked() {
                                    submit_name_dialog(store, st);
                                }
                            }),
                    ),
                )
                .child(
                    wp::dialog_footer()
                        .child(
                            wp::button("确定")
                                .primary()
                                .disabled(move || st.busy.get())
                                .on_press(move || submit_name_dialog(store, st)),
                        )
                        .child(wp::button("取消").secondary().on_press(move || st.close())),
                ),
        )
        .into_element()
}

fn delete_dialog(store: AppStore, st: St) -> AnyElement {
    let target = move || match st.modal.get() {
        Modal::Delete(e) => Some(e),
        _ => None,
    };
    wp::dialog()
        .open(modal_open(st, |m| matches!(m, Modal::Delete(_))))
        .on_open_change(move |o: &bool| {
            if !*o {
                st.close();
            }
        })
        .child(
            wp::dialog_content()
                .child(
                    wp::dialog_header()
                        .child(wp::dialog_title().text("确认删除"))
                        .child(wp::dialog_description().text(move || {
                            target()
                                .map(|e| format!("将永久删除 {}，此操作无法撤销。", e.path))
                                .unwrap_or_default()
                        })),
                )
                .child(
                    wp::dialog_footer()
                        .child(
                            wp::button("删除")
                                .danger()
                                .disabled(move || st.busy.get())
                                .on_press(move || {
                                    if let Some(e) = target() {
                                        submit_delete(store, st, e);
                                    }
                                }),
                        )
                        .child(wp::button("取消").secondary().on_press(move || st.close())),
                ),
        )
        .into_element()
}

fn copy_to_dialog(store: AppStore, st: St) -> AnyElement {
    let src = move || match st.modal.get() {
        Modal::CopyTo(e) => Some(e),
        _ => None,
    };
    let targets = computed(move || {
        let p = src().map(|e| e.path).unwrap_or_default();
        store.status.with(|s| cross_copy_targets(&s.mounts, &p))
    });
    wp::dialog()
        .open(modal_open(st, |m| matches!(m, Modal::CopyTo(_))))
        .on_open_change(move |o: &bool| {
            if !*o {
                st.close();
            }
        })
        .child(
            wp::dialog_content()
                .child(
                    wp::dialog_header()
                        .child(wp::dialog_title().text("复制到其他硬盘"))
                        .child(wp::dialog_description().text(move || {
                            src()
                                .map(|e| {
                                    format!("源: {} (源盘只读时同样可复制到可读写盘)", e.path)
                                })
                                .unwrap_or_default()
                        })),
                )
                .child(wp::caption("目标硬盘 / 卷"))
                .child(each(
                    move || targets.get(),
                    |t: &CopyTarget| t.path.clone(),
                    move |t, _| {
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_2))
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || {
                                if st.input.get().trim_end_matches('/')
                                    == t.get().path.trim_end_matches('/')
                                {
                                    tokens::accent()
                                } else {
                                    tokens::border()
                                }
                            })
                            .child(
                                wp::button(move || {
                                    let t = t.get();
                                    format!("{}  ({})", t.label, t.path)
                                })
                                .ghost()
                                .small()
                                .on_press(move || {
                                    st.input.set(SharedString::from(t.get_untracked().path))
                                }),
                            )
                    },
                ))
                .child(
                    wp::field().label("目标目录").child(
                        wp::input()
                            .value(move || Some(st.input.get()))
                            .on_change(move |v: &SharedString| st.input.set(v.clone())),
                    ),
                )
                .child(
                    wp::field().label("目标文件名").child(
                        wp::input()
                            .value(move || Some(st.input2.get()))
                            .on_change(move |v: &SharedString| st.input2.set(v.clone()))
                            .on_submit(move |_: &SharedString| {
                                if !st.busy.get_untracked()
                                    && let Some(e) = src()
                                {
                                    submit_copy_to(store, st, e);
                                }
                            }),
                    ),
                )
                .child(when(
                    move || st.copy_done.with(Option::is_some),
                    move || {
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_2))
                            .child(wp::body("复制完成"))
                            .child(wp::button("跳转到目标目录").secondary().small().on_press(move || {
                                if let Some(d) = st.copy_done.get_untracked() {
                                    st.close();
                                    store.finder_path.set(SharedString::from(d));
                                }
                            }))
                    },
                ))
                .child(
                    wp::dialog_footer()
                        .child(
                            wp::button("开始复制")
                                .primary()
                                .disabled(move || st.busy.get() || targets.with(Vec::is_empty))
                                .on_press(move || {
                                    if let Some(e) = src() {
                                        submit_copy_to(store, st, e);
                                    }
                                }),
                        )
                        .child(wp::button("关闭").secondary().on_press(move || st.close())),
                ),
        )
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MountedVolumeStatus;
    use nsh_core::{Size as Viewport, platform::Os};
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    fn disk(id: &str, root: &str, ro: bool) -> MountedDiskEntry {
        MountedDiskEntry {
            mount_id: id.into(),
            display_name: id.into(),
            finder_root: root.into(),
            read_only: ro,
            phase: SessionPhase::Mounted,
            ..Default::default()
        }
    }

    #[test]
    fn gate_virtual_root_ro_rw() {
        assert!(write_gate("/", false).is_some());
        assert!(write_gate("/A/x", true).is_some());
        assert!(write_gate("/A/x", false).is_none());

        let multi = vec![disk("A", "/A", false), disk("B", "/B", true)];
        assert!(is_virtual_root_path(&multi, "/"));
        assert!(write_gate_with_mounts(&multi, "/", false).is_some());

        let single_root_rw = vec![disk("root", "/", false)];
        assert!(!is_virtual_root_path(&single_root_rw, "/"));
        assert!(write_gate_with_mounts(&single_root_rw, "/", false).is_none());

        let single_root_ro = vec![disk("root", "/", true)];
        assert!(!is_virtual_root_path(&single_root_ro, "/"));
        assert!(write_gate_with_mounts(&single_root_ro, "/", true).is_some());
    }

    #[test]
    fn copy_names() {
        assert_eq!(copy_name("a.txt"), "a copy.txt");
        assert_eq!(copy_name("a.tar.gz"), "a.tar copy.gz");
        assert_eq!(copy_name(".hidden"), ".hidden copy");
        assert_eq!(copy_name("noext"), "noext copy");
    }

    #[test]
    fn paths_and_hidden() {
        assert_eq!(parent_path("/A/B"), "/A");
        assert_eq!(parent_path("/A"), "/");
        assert_eq!(breadcrumbs("/A/B").len(), 3);
        assert!(is_hidden_name(".DS_Store"));
        assert!(!is_hidden_name("a.txt"));
        assert_eq!(format_time(0), "-");
        assert_eq!(format_time(86_400_000), "1970-01-02 00:00");
    }

    #[test]
    fn cross_copy_filters_targets() {
        let mut b = disk("B", "/B", false);
        b.volumes.push(MountedVolumeStatus {
            name: "Data".into(),
            finder_path: Some("/B/Data".into()),
            ..Default::default()
        });
        let ms = vec![disk("A", "/A", true), b, disk("C", "/C", true)];
        let t = cross_copy_targets(&ms, "/A/file");
        assert_eq!(t.len(), 2);
        assert!(t.iter().all(|x| x.path.starts_with("/B")));
        assert!(target_allows(&t, "/B/Data/x"));
        assert!(!target_allows(&t, "/C"));
        assert!(cross_copy_targets(&ms[..1], "/A/file").is_empty());
        let ro_only = vec![disk("A", "/A", true), disk("C", "/C", true)];
        assert!(cross_copy_targets(&ro_only, "/A/f").is_empty());
        assert_eq!(mount_for_path(&ms, "/A/x").unwrap().mount_id, "A");
    }

    #[test]
    fn finder_view_renders_without_panic() {
        crate::backend::clear_native_backend();
        let mut config = EngineConfig {
            viewport: Viewport::new(px(1060.0), px(680.0)),
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<crate::AnymacfsApp>())
        };
        config.environment.os = Os::Linux;
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app.wait_for("text:插入 Mac 移动硬盘，或选择磁盘镜像文件").unwrap();
    }
}
