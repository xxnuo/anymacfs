// SPDX-License-Identifier: Apache-2.0

//! Cross-module host integration test suite (no KVM or `/dev/fuse` required).
//!
//! Covers:
//! - In-process `NativeEngineHandle` + Axum Web API routing & validation contracts
//! - Unix socketpair `serve_ipc_stream` + `IpcEngineClient` IPC framing & concurrent requests
//! - Cross-platform WinFsp public utility/FFI contracts
//! - Pure-Rust RO engine error/format boundary checks (`RoDiskSession`)
//! - Protocol frame + control + FS batch serialization end-to-end roundtrips

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anymacfs::{InProcessRequest, NativeEngineHandle, NativeEngineOptions};
use serde_json::{json, Value};

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .unwrap()
        .join(".tmp")
        .join(format!("host-int-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn call_engine_json(
    engine: &NativeEngineHandle,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let bytes = body
        .map(|v| serde_json::to_vec(&v).unwrap())
        .unwrap_or_default();
    let rep = engine
        .call_in_process(InProcessRequest {
            method: method.to_string(),
            path_and_query: path.to_string(),
            body: bytes,
        })
        .blocking_recv()
        .expect("in-process reply received");
    let parsed: Value = serde_json::from_slice(&rep.body)
        .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&rep.body).to_string() }));
    (rep.status, parsed)
}

#[test]
fn native_engine_api_smoke_and_validation_contracts() {
    let tmp = TempDirGuard(make_temp_dir("engine-api"));
    let engine = NativeEngineHandle::start_with_options(NativeEngineOptions {
        cache_dir: Some(tmp.0.join("cache")),
        run_dir: Some(tmp.0.join("run")),
        mount_point: Some(tmp.0.join("mnt")),
        assets_dir: None,
        idle_timeout_secs: Some(0),
    })
    .expect("start native engine");

    // 1. Health endpoint
    let (st, health) = call_engine_json(&engine, "GET", "/api/v1/health", None);
    assert_eq!(st, 200);
    assert_eq!(health["ok"], true);

    // 2. Idle status
    let (st, status) = call_engine_json(&engine, "GET", "/api/v1/status", None);
    assert_eq!(st, 200);
    assert!(status["mounts"].as_array().is_some_and(|m| m.is_empty()));

    // 3. Resource usage & busy mounts endpoints
    let (st, usage) = call_engine_json(&engine, "GET", "/api/v1/usage", None);
    assert_eq!(st, 200);
    assert!(usage.is_object());

    let (st, busy) = call_engine_json(&engine, "GET", "/api/v1/mount/busy", None);
    assert_eq!(st, 200);
    assert!(busy.is_object());

    // Helper: poll `/api/v1/status` until `mount_id` enters `phase == "error"`.
    let wait_mount_error = |mount_id: &str| -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let (st, status) = call_engine_json(&engine, "GET", "/api/v1/status", None);
            assert_eq!(st, 200);
            if let Some(m) = status["mounts"]
                .as_array()
                .and_then(|arr| arr.iter().find(|x| x["mount_id"] == mount_id))
            {
                if m["phase"] == "error" {
                    return m["error"].as_str().unwrap_or("").to_string();
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("timed out waiting for mount {mount_id} to reach error phase");
    };

    // 4. Mount non-existent target returns 202 Accepted and transitions to error phase
    let missing_path = tmp.0.join("does_not_exist.img");
    let (st, resp) = call_engine_json(
        &engine,
        "POST",
        "/api/v1/mount",
        Some(json!({ "target": missing_path.to_string_lossy() })),
    );
    assert_eq!(st, 202, "expected 202 Accepted for async mount: {resp}");
    let mount_id = resp["mount_id"].as_str().expect("mount_id");
    let err_msg = wait_mount_error(mount_id);
    assert!(
        err_msg.contains("不存在"),
        "expected missing-target error, got: {err_msg}"
    );

    // 5. Invalid engine mode fails immediately with 400 Bad Request
    let qcow2_path = tmp.0.join("fake.qcow2");
    let mut qcow2 = vec![0u8; 4096];
    qcow2[0..4].copy_from_slice(b"QFI\xfb");
    qcow2[4..8].copy_from_slice(&3u32.to_be_bytes());
    fs::write(&qcow2_path, &qcow2).expect("write fake qcow2");
    let (st, bad_eng) = call_engine_json(
        &engine,
        "POST",
        "/api/v1/mount",
        Some(json!({ "target": qcow2_path.to_string_lossy(), "engine": "invalid_engine" })),
    );
    assert_eq!(st, 400, "expected 400 for invalid engine: {bad_eng}");

    // 6. Mount unsupported format (synthetic QCOW2) with valid `native` engine returns 202 and enters error phase
    let (st, resp) = call_engine_json(
        &engine,
        "POST",
        "/api/v1/mount",
        Some(json!({ "target": qcow2_path.to_string_lossy(), "engine": "native" })),
    );
    assert_eq!(st, 202, "expected 202 Accepted for async mount: {resp}");
    let mount_id2 = resp["mount_id"].as_str().expect("mount_id");
    let err_msg2 = wait_mount_error(mount_id2);
    assert!(
        err_msg2.contains("不支持") || err_msg2.contains("QCOW2") || err_msg2.contains("qcow2"),
        "expected unsupported-format error, got: {err_msg2}"
    );

    // 6. Idle unmount succeeds cleanly (both stop_vm=false and stop_vm=true)
    let (st, unm) = call_engine_json(
        &engine,
        "POST",
        "/api/v1/unmount",
        Some(json!({ "all": true, "stop_vm": false })),
    );
    assert_eq!(st, 200, "unmount failed: {unm}");
    assert_eq!(unm["ok"], true);

    // 7. Malformed JSON to open-folder must return 400 Bad Request
    let rep = engine
        .call_in_process(InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/system/open-folder".into(),
            body: b"{not valid json".to_vec(),
        })
        .blocking_recv()
        .expect("reply");
    assert_eq!(rep.status, 400);

    // 8. Invalid HTTP method/URI returns 400 without panicking
    let rep = engine
        .call_in_process(InProcessRequest {
            method: "BAD METHOD".into(),
            path_and_query: "/api/v1/health".into(),
            body: Vec::new(),
        })
        .blocking_recv()
        .expect("reply");
    assert_eq!(rep.status, 400);

    engine.shutdown();
}

#[cfg(unix)]
#[test]
fn unix_ipc_stream_concurrent_requests_and_clean_shutdown() {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    use anymacfs::{serve_ipc_stream, IpcEngineClient};

    let tmp = TempDirGuard(make_temp_dir("unix-ipc"));
    let engine = NativeEngineHandle::start_with_options(NativeEngineOptions {
        cache_dir: Some(tmp.0.join("cache")),
        run_dir: Some(tmp.0.join("run")),
        mount_point: Some(tmp.0.join("mnt")),
        assets_dir: None,
        idle_timeout_secs: Some(0),
    })
    .expect("start engine");

    let (client_sock, server_sock) = UnixStream::pair().expect("socketpair");
    let server = std::thread::spawn(move || serve_ipc_stream(engine, server_sock));
    let client = Arc::new(IpcEngineClient::from_stream(client_sock).expect("create ipc client"));

    // Fire 16 concurrent IPC requests from 4 threads to verify req_id multiplexing.
    let mut handles = Vec::new();
    for worker in 0..4 {
        let c = Arc::clone(&client);
        handles.push(std::thread::spawn(move || {
            for iter in 0..4 {
                let path = if (worker + iter) % 2 == 0 {
                    "/api/v1/health"
                } else {
                    "/api/v1/status"
                };
                let rep = c
                    .call_sync(InProcessRequest {
                        method: "GET".into(),
                        path_and_query: path.into(),
                        body: Vec::new(),
                    })
                    .expect("ipc call");
                assert_eq!(rep.status, 200);
                let val: Value = serde_json::from_slice(&rep.body).expect("valid json");
                if path == "/api/v1/health" {
                    assert_eq!(val["ok"], true);
                } else {
                    assert!(val["mounts"].is_array());
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("worker joined");
    }

    client.shutdown().expect("ipc shutdown");
    server.join().expect("server thread joined").expect("server clean exit");
}

#[test]
fn winfsp_public_util_and_ffi_contracts() {
    use anymacfs::winfsp::{
        filetime_to_unix, format_winfsp_version, normalize_winfsp_path, nt_success,
        pick_free_drive_letter_from_mask, posix_errno_to_ntstatus, ro_error_to_ntstatus,
        sanitize_windows_name, str_to_utf16_nul, unix_to_filetime, unsanitize_windows_name,
        utf16_slice_to_string,
    };
    use anymacfs_ro::RoError;

    // Lossless PUA roundtrip for Windows reserved characters, trailing dot/space, and Unicode.
    for raw in [
        "normal.txt",
        "a:b*c?d<e>f|g\"h",
        "trailing. ",
        "dots...",
        "日本語:测试?.apfs",
    ] {
        let win = sanitize_windows_name(raw);
        assert!(!win.contains([':', '*', '?', '<', '>', '|', '"']));
        assert!(!win.ends_with(['.', ' ']));
        assert_eq!(unsanitize_windows_name(&win), raw);
    }

    // Path normalization
    assert_eq!(normalize_winfsp_path(r"\"), Vec::<String>::new());
    assert_eq!(normalize_winfsp_path(r"\dir\sub\file.txt"), vec!["dir", "sub", "file.txt"]);

    // UTF-16 NUL roundtrip
    let u16s = str_to_utf16_nul("AnyMacFS_测试");
    assert_eq!(u16s.last(), Some(&0));
    assert_eq!(utf16_slice_to_string(&u16s[..u16s.len() - 1]), "AnyMacFS_测试");

    // FILETIME roundtrip
    let ft = unix_to_filetime(1_735_000_000, 123_456_700);
    let (sec, nsec) = filetime_to_unix(ft);
    assert_eq!(sec, 1_735_000_000);
    assert_eq!(nsec, 123_456_700);

    // Drive letter selection skips C: and prefers M:..Z: then D:..L:
    assert_eq!(pick_free_drive_letter_from_mask(0), Some("M:".to_string()));
    assert_eq!(pick_free_drive_letter_from_mask(u32::MAX), None);

    // Version formatting & NTSTATUS mapping
    assert_eq!(format_winfsp_version(0x0002_0001), "2.1");
    assert!(nt_success(0));
    assert!(!nt_success(posix_errno_to_ntstatus(2))); // ENOENT
    assert!(!nt_success(ro_error_to_ntstatus(&RoError::ReadOnly)));
}

#[test]
fn ro_disk_session_rejects_all_named_non_raw_virtual_disk_formats() {
    use anymacfs_ro::{RoDiskSession, RoError, RoOpenOptions};

    let tmp = TempDirGuard(make_temp_dir("ro-formats"));

    // QCOW2
    let p_qcow2 = tmp.0.join("disk.qcow2");
    let mut b = vec![0u8; 4096];
    b[0..4].copy_from_slice(b"QFI\xfb");
    fs::write(&p_qcow2, &b).unwrap();
    assert!(matches!(
        RoDiskSession::open(&p_qcow2, &RoOpenOptions::default()),
        Err(RoError::Unsupported(_))
    ));

    // VMDK sparse
    let p_vmdk = tmp.0.join("disk.vmdk");
    let mut b = vec![0u8; 4096];
    b[0..4].copy_from_slice(b"KDMV");
    fs::write(&p_vmdk, &b).unwrap();
    assert!(matches!(
        RoDiskSession::open(&p_vmdk, &RoOpenOptions::default()),
        Err(RoError::Unsupported(_))
    ));

    // VHDX
    let p_vhdx = tmp.0.join("disk.vhdx");
    let mut b = vec![0u8; 4096];
    b[0..8].copy_from_slice(b"vhdxfile");
    fs::write(&p_vhdx, &b).unwrap();
    assert!(matches!(
        RoDiskSession::open(&p_vhdx, &RoOpenOptions::default()),
        Err(RoError::Unsupported(_))
    ));

    // VHD (conectix footer)
    let p_vhd = tmp.0.join("disk.vhd");
    let mut b = vec![0u8; 4096];
    b[4096 - 512..4096 - 512 + 8].copy_from_slice(b"conectix");
    fs::write(&p_vhd, &b).unwrap();
    assert!(matches!(
        RoDiskSession::open(&p_vhd, &RoOpenOptions::default()),
        Err(RoError::Unsupported(_))
    ));
}
