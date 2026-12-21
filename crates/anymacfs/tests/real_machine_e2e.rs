use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anymacfs::{serve_ipc_stream, InProcessRequest, IpcEngineClient, NativeEngineHandle, NativeEngineOptions};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn sha256_file(path: &Path) -> String {
    let data = fs::read(path).expect("read file for sha256");
    let digest = Sha256::digest(&data);
    hex::encode(digest)
}

fn sha256_bytes(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn find_repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn find_user_cache_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let p = PathBuf::from(xdg).join("anymacfs");
        if p.join("boot.img").is_file() {
            return Some(p);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home).join(".cache").join("anymacfs");
        if p.join("boot.img").is_file() {
            return Some(p);
        }
    }
    None
}

struct E2eSandbox {
    root: PathBuf,
    client: Option<Arc<IpcEngineClient>>,
    server_thread: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

impl E2eSandbox {
    fn client(&self) -> &Arc<IpcEngineClient> {
        self.client.as_ref().expect("ipc client active")
    }

    fn req_json(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let bytes = body
            .map(|v| serde_json::to_vec(&v).unwrap())
            .unwrap_or_default();
        let rep = self
            .client()
            .call_sync(InProcessRequest {
                method: method.to_string(),
                path_and_query: path.to_string(),
                body: bytes,
            })
            .unwrap_or_else(|e| panic!("{method} {path} ipc failed: {e}"));
        let parsed: Value = serde_json::from_slice(&rep.body).unwrap_or_else(|_| {
            json!({ "_raw": String::from_utf8_lossy(&rep.body).to_string() })
        });
        (rep.status, parsed)
    }

    fn wait_mount_phase(
        &self,
        mount_id: &str,
        expected: &str,
        timeout: Duration,
    ) -> Value {
        let deadline = Instant::now() + timeout;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            let (st, json) = self.req_json("GET", "/api/v1/status", None);
            assert_eq!(st, 200);
            if let Some(m) = json["mounts"]
                .as_array()
                .and_then(|arr| arr.iter().find(|x| x["mount_id"] == mount_id))
            {
                let phase = m["phase"].as_str().unwrap_or("");
                if phase == expected {
                    return m.clone();
                }
                if phase == "error" {
                    panic!(
                        "mount {mount_id} entered error phase while waiting for {expected}: {}",
                        m["error"]
                    );
                }
                last = m.clone();
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        panic!("timed out waiting for mount {mount_id} phase={expected}; last={last}");
    }

    fn wait_target_phase(
        &self,
        target_substr: &str,
        expected_phases: &[&str],
        timeout: Duration,
    ) -> Value {
        let deadline = Instant::now() + timeout;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            let (st, json) = self.req_json("GET", "/api/v1/status", None);
            assert_eq!(st, 200);
            if let Some(m) = json["mounts"].as_array().and_then(|arr| {
                arr.iter().find(|x| {
                    x["target"]
                        .as_str()
                        .is_some_and(|t| t.contains(target_substr))
                })
            }) {
                let phase = m["phase"].as_str().unwrap_or("");
                if expected_phases.contains(&phase) {
                    return m.clone();
                }
                if phase == "error" {
                    panic!("target {target_substr} failed: {}", m["error"]);
                }
                last = m.clone();
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        panic!(
            "timed out waiting for target {target_substr} phase in {expected_phases:?}; last={last}"
        );
    }

    fn wait_any_mounted_for_target(&self, target_substr: &str, timeout: Duration) -> Value {
        self.wait_target_phase(target_substr, &["mounted"], timeout)
    }
}

impl Drop for E2eSandbox {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = client.call_sync(InProcessRequest {
                method: "POST".into(),
                path_and_query: "/api/v1/unmount".into(),
                body: serde_json::to_vec(&json!({ "all": true, "force": true, "stop_vm": true }))
                    .unwrap(),
            });
            let _ = client.shutdown();
        }
        if let Some(th) = self.server_thread.take() {
            let _ = th.join();
        }
        if fs::remove_dir_all(&self.root).is_err() {
            let _ = Command::new("chmod")
                .args(["-R", "u+w", &self.root.to_string_lossy()])
                .status();
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

#[test]
fn real_machine_ipc_vm_fuse_full_lifecycle() {
    let repo_root = find_repo_root();
    let bench_dir = repo_root.join(".tmp").join("bench-disks");
    let plain_src = bench_dir.join("bench_plain.img");
    let fv_src = bench_dir.join("bench_fv.img");
    let fv_key = bench_dir.join("fv.keyfile");
    let Some(user_cache) = find_user_cache_dir() else {
        eprintln!("skipping real_machine_e2e: ~/.cache/anymacfs/boot.img missing");
        return;
    };
    if !Path::new("/dev/kvm").exists()
        || !Path::new("/dev/fuse").exists()
        || !plain_src.is_file()
        || !fv_src.is_file()
        || !fv_key.is_file()
    {
        eprintln!("skipping real_machine_e2e: kvm/fuse/bench-disks prerequisites missing");
        return;
    }

    let fv_pass = fs::read_to_string(&fv_key)
        .expect("read fv keyfile")
        .trim()
        .to_string();

    let sandbox_root = repo_root
        .join(".tmp")
        .join(format!("autotest-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&sandbox_root);
    let cache_dir = sandbox_root.join("cache");
    let run_dir = sandbox_root.join("run");
    let mnt_dir = sandbox_root.join("mnt");
    let work_dir = sandbox_root.join("work");
    for d in [&cache_dir, &run_dir, &mnt_dir, &work_dir] {
        fs::create_dir_all(d).unwrap();
    }

    // CoW-clone cache entries so ~/.cache/anymacfs is never mutated, and symlink read-only runtime.
    for entry in [
        "boot.img",
        "boot.sig",
        "identity.json",
        "sequoia",
        "snapshots",
    ] {
        let src = user_cache.join(entry);
        if src.exists() {
            let dst = cache_dir.join(entry);
            let status = Command::new("cp")
                .args(["-a", "--reflink=auto", src.to_str().unwrap(), dst.to_str().unwrap()])
                .status()
                .expect("cp -a --reflink=auto cache entry");
            assert!(status.success(), "copy failed for {}", src.display());
        }
    }
    let runtime_src = user_cache.join("runtime");
    if runtime_src.exists() {
        std::os::unix::fs::symlink(&runtime_src, cache_dir.join("runtime")).unwrap();
    }

    let plain_img = work_dir.join("plain.img");
    let fv_img = work_dir.join("fv.img");
    for (src, dst) in [(&plain_src, &plain_img), (&fv_src, &fv_img)] {
        let status = Command::new("cp")
            .args(["--reflink=auto", src.to_str().unwrap(), dst.to_str().unwrap()])
            .status()
            .expect("cp --reflink=auto test image");
        assert!(status.success(), "copy failed for {}", src.display());
    }

    let handle = NativeEngineHandle::start_with_options(NativeEngineOptions {
        cache_dir: Some(cache_dir.clone()),
        run_dir: Some(run_dir.clone()),
        mount_point: Some(mnt_dir.clone()),
        assets_dir: None,
        idle_timeout_secs: Some(0),
    })
    .expect("start isolated engine");

    let (server_stream, client_stream) = UnixStream::pair().expect("socketpair");
    let server_thread = std::thread::spawn(move || serve_ipc_stream(handle, server_stream));
    let client = Arc::new(IpcEngineClient::from_stream(client_stream));

    let sb = E2eSandbox {
        root: sandbox_root.clone(),
        client: Some(client),
        server_thread: Some(server_thread),
    };

    // 1. Health, disk scan, and startup logs.
    let (st, health) = sb.req_json("GET", "/api/v1/health", None);
    assert_eq!(st, 200);
    assert_eq!(health["ok"], true);
    let (st, disks) = sb.req_json("GET", "/api/v1/disks", None);
    assert_eq!(st, 200);
    assert!(disks["disks"].is_array());
    let (st, logs) = sb.req_json("GET", "/api/v1/logs?tail=50", None);
    assert_eq!(st, 200);
    assert!(!logs["lines"].as_array().unwrap().is_empty());

    // 2. Mount plain APFS image and exercise Finder end-to-end.
    let (st, m1) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": plain_img.to_string_lossy(),
            "read_only": false,
            "fast_boot": true
        })),
    );
    assert_eq!(st, 202, "mount plain: {m1}");
    let m1_id = m1["mount_id"].as_str().unwrap().to_string();
    let m1_state = sb.wait_mount_phase(&m1_id, "mounted", Duration::from_secs(120));
    let m1_finder_root = m1_state["volumes"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|v| v["finder_path"].as_str())
        .or_else(|| m1_state["finder_root"].as_str())
        .unwrap()
        .to_string();

    let test_dir = format!("{m1_finder_root}/autotest_dir");
    let (st, _) = sb.req_json("POST", "/api/v1/fs/mkdir", Some(json!({ "path": test_dir })));
    assert_eq!(st, 200);

    let local_sample = work_dir.join("测试文件.txt");
    let sample_bytes = b"anymacfs-e2e-payload-0123456789-hello-apfs\n".repeat(128);
    fs::write(&local_sample, &sample_bytes).unwrap();
    let sample_sha = sha256_bytes(&sample_bytes);

    let imported = sb
        .client()
        .import_local_file(&local_sample, &test_dir)
        .expect("import local file");
    let (st, listed) = sb.req_json(
        "GET",
        &format!(
            "/api/v1/fs/list?path={}&show_hidden=false",
            percent_encode(&test_dir)
        ),
        None,
    );
    assert_eq!(st, 200, "fs list: {listed}");
    assert!(listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["name"] == "测试文件.txt"));

    let (st, preview) = sb.req_json(
        "GET",
        &format!("/api/v1/fs/preview?path={}", percent_encode(&imported)),
        None,
    );
    assert_eq!(st, 200, "fs preview: {preview}");
    assert!(preview["text_content"]
        .as_str()
        .unwrap_or("")
        .contains("anymacfs-e2e-payload"));

    let copied_path = format!("{test_dir}/cloned.txt");
    let (st, _) = sb.req_json(
        "POST",
        "/api/v1/fs/copy",
        Some(json!({ "from": imported, "to": copied_path, "overwrite": true })),
    );
    assert_eq!(st, 200);

    let renamed_path = format!("{test_dir}/renamed.txt");
    let (st, _) = sb.req_json(
        "POST",
        "/api/v1/fs/rename",
        Some(json!({ "from": copied_path, "to": renamed_path, "overwrite": true })),
    );
    assert_eq!(st, 200);

    let exported_dest = work_dir.join("exported.txt");
    let n = sb
        .client()
        .export_local_file(&renamed_path, &exported_dest)
        .expect("export local file");
    assert_eq!(n, sample_bytes.len() as u64);
    assert_eq!(sha256_file(&exported_dest), sample_sha);

    // 3. Simultaneous FileVault APFS mount: wrong password rejected, right password unlocks, cross-disk copy.
    let (st, m2) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": fv_img.to_string_lossy(),
            "read_only": false,
            "fast_boot": true
        })),
    );
    assert_eq!(st, 202, "mount fv: {m2}");
    let m2_id = m2["mount_id"].as_str().unwrap().to_string();
    let m2_locked = sb.wait_mount_phase(&m2_id, "locked", Duration::from_secs(60));
    let locked_dev = m2_locked["locked_devices"][0].as_str().unwrap().to_string();

    let (bad_st, _) = sb.req_json(
        "POST",
        "/api/v1/unlock",
        Some(json!({
            "mount_id": m2_id,
            "device": locked_dev,
            "passphrase": "definitely-wrong-password"
        })),
    );
    assert_eq!(bad_st, 401);

    let (ok_st, ok_body) = sb.req_json(
        "POST",
        "/api/v1/unlock",
        Some(json!({
            "mount_id": m2_id,
            "device": locked_dev,
            "passphrase": fv_pass
        })),
    );
    assert_eq!(ok_st, 200, "unlock fv: {ok_body}");
    let m2_state = sb.wait_mount_phase(&m2_id, "mounted", Duration::from_secs(60));
    let m2_finder_root = m2_state["volumes"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|v| v["finder_path"].as_str())
        .or_else(|| m2_state["finder_root"].as_str())
        .unwrap()
        .to_string();

    let fv_dst = format!("{m2_finder_root}/from_plain.txt");
    let (st, cross) = sb.req_json(
        "POST",
        "/api/v1/fs/copy",
        Some(json!({ "from": imported, "to": fv_dst, "overwrite": true })),
    );
    assert_eq!(st, 200, "cross-disk copy: {cross}");
    let exported_fv = work_dir.join("exported_fv.txt");
    sb.client()
        .export_local_file(&fv_dst, &exported_fv)
        .expect("export cross-copied fv file");
    assert_eq!(sha256_file(&exported_fv), sample_sha);

    // 4. Guest + Container terminals concurrently over multiplexed IPC while long-polling.
    let (st, gopen) = sb.req_json(
        "POST",
        "/api/v1/terminal/open",
        Some(json!({ "target": "guest", "cols": 80, "rows": 24 })),
    );
    assert_eq!(st, 200, "guest terminal open: {gopen}");
    let g_sid = gopen["session_id"].as_str().unwrap().to_string();

    let client_poll = Arc::clone(sb.client());
    let g_sid_poll = g_sid.clone();
    let poll_th = std::thread::spawn(move || {
        let mut out = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let rep = client_poll
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: format!(
                        "/api/v1/terminal/poll?session_id={g_sid_poll}&timeout_ms=6000"
                    ),
                    body: Vec::new(),
                })
                .expect("guest poll");
            if rep.status != 200 {
                break;
            }
            let j: Value = serde_json::from_slice(&rep.body).unwrap();
            if let Some(h) = j["data_hex"].as_str() {
                if let Ok(bytes) = hex::decode(h) {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
            if out.contains("APFS Container") {
                break;
            }
        }
        out
    });

    std::thread::sleep(Duration::from_millis(100));
    let t_status = Instant::now();
    let (st, _) = sb.req_json("GET", "/api/v1/status", None);
    assert_eq!(st, 200);
    assert!(
        t_status.elapsed() < Duration::from_millis(500),
        "status blocked during guest terminal long-poll: {:?}",
        t_status.elapsed()
    );
    let (st, _) = sb.req_json(
        "POST",
        "/api/v1/terminal/input",
        Some(json!({
            "session_id": g_sid,
            "data_hex": hex::encode(b"diskutil apfs list\n")
        })),
    );
    assert_eq!(st, 200);
    let g_out = poll_th.join().expect("guest poll thread");
    assert!(
        g_out.contains("APFS Container"),
        "guest terminal output missing APFS Container: {g_out}"
    );
    let (st, _) = sb.req_json(
        "POST",
        "/api/v1/terminal/close",
        Some(json!({ "session_id": g_sid })),
    );
    assert_eq!(st, 200);

    // 5. APFS snapshot create -> delete live -> mount snapshot RO -> verify file returns & RO enforced -> back to RW.
    let plain_dev = m1_state["volumes"][0]["dev"].as_str().unwrap().to_string();
    let (st, snap_c) = sb.req_json(
        "POST",
        "/api/v1/snapshots/create",
        Some(json!({ "device": plain_dev, "snapshot_name": "autotest-snap-1" })),
    );
    assert_eq!(st, 200, "create snapshot: {snap_c}");

    let (st, _) = sb.req_json(
        "POST",
        "/api/v1/fs/delete",
        Some(json!({ "paths": [renamed_path] })),
    );
    assert_eq!(st, 200);

    let (st, sm) = sb.req_json(
        "POST",
        "/api/v1/snapshots/mount",
        Some(json!({ "device": plain_dev, "snapshot_name": "autotest-snap-1" })),
    );
    assert_eq!(st, 202, "mount snapshot: {sm}");
    let snap_m = sb.wait_any_mounted_for_target("plain.img", Duration::from_secs(60));
    assert_eq!(snap_m["read_only"], true);
    let snap_root = snap_m["volumes"][0]["finder_path"]
        .as_str()
        .or_else(|| snap_m["finder_root"].as_str())
        .unwrap()
        .to_string();
    let snap_file = format!("{snap_root}/autotest_dir/renamed.txt");
    let snap_export = work_dir.join("snap_export.txt");
    sb.client()
        .export_local_file(&snap_file, &snap_export)
        .expect("export file from snapshot");
    assert_eq!(sha256_file(&snap_export), sample_sha);
    let (ro_st, _) = sb.req_json(
        "POST",
        "/api/v1/fs/mkdir",
        Some(json!({ "path": format!("{snap_root}/should_fail_ro") })),
    );
    assert!(ro_st >= 400, "mkdir on RO snapshot must fail, got {ro_st}");

    let snap_dev = snap_m["volumes"][0]["dev"].as_str().unwrap().to_string();
    let (st, _) = sb.req_json(
        "POST",
        "/api/v1/snapshots/mount",
        Some(json!({ "device": snap_dev, "snapshot_name": Value::Null })),
    );
    assert_eq!(st, 202);
    let rw_again = sb.wait_any_mounted_for_target("plain.img", Duration::from_secs(60));
    assert_eq!(rw_again["read_only"], false);

    // 6. Busy-process guard on sleep, then clean sleep releasing VM, wake restoring mount, final eject.
    // Spawn a separate child process because detect_mount_busy_processes intentionally ignores self_pid.
    let rw_mp = PathBuf::from(rw_again["mount_point"].as_str().unwrap());
    let mut busy_child = Command::new("sleep")
        .arg("30")
        .current_dir(&rw_mp)
        .spawn()
        .expect("spawn child process holding mount cwd");
    let (busy_st, busy_json) = sb.req_json("POST", "/api/v1/idle/sleep", Some(json!({})));
    let _ = busy_child.kill();
    let _ = busy_child.wait();
    assert_eq!(busy_st, 409, "sleep with busy child cwd must return 409: {busy_json}");
    assert_eq!(busy_json["error"], "mount_busy");

    let (sleep_st, sleep_json) = sb.req_json("POST", "/api/v1/idle/sleep", Some(json!({})));
    assert_eq!(sleep_st, 200, "sleep after closing fd: {sleep_json}");
    let (_, after_sleep) = sb.req_json("GET", "/api/v1/status", None);
    assert_eq!(after_sleep["auto_slept"], true);
    assert_eq!(after_sleep["mounts"].as_array().unwrap().len(), 0);

    let (wake_st, wake_json) = sb.req_json("POST", "/api/v1/wake", Some(json!({})));
    assert_eq!(wake_st, 202, "wake: {wake_json}");
    let woke_plain = sb.wait_target_phase("plain.img", &["mounted"], Duration::from_secs(60));
    assert_eq!(woke_plain["phase"], "mounted");
    let woke_fv = sb.wait_target_phase("fv.img", &["locked", "mounted"], Duration::from_secs(60));
    assert!(matches!(
        woke_fv["phase"].as_str(),
        Some("locked" | "mounted")
    ));

    let (ej_st, ej_json) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "all": true, "force": false, "stop_vm": true })),
    );
    assert_eq!(ej_st, 200, "final unmount: {ej_json}");
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}
