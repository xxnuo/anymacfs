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

fn clone_file_range_cow(src_path: &Path, src_off: u64, len: u64, dst_path: &Path, dst_off: u64) {
    let script = r#"
import fcntl, os, struct, sys
src_path, src_off, length, dst_path, dst_off = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4], int(sys.argv[5])
FICLONERANGE = 0x4020940D
with open(src_path, "rb") as sf, open(dst_path, "r+b") as df:
    try:
        fcntl.ioctl(df.fileno(), FICLONERANGE, struct.pack("qQQQ", sf.fileno(), src_off, length, dst_off))
        sys.exit(0)
    except OSError:
        pass
    sf.seek(src_off)
    df.seek(dst_off)
    rem = length
    buf_sz = 4 * 1024 * 1024
    while rem > 0:
        chunk = sf.read(min(buf_sz, rem))
        if not chunk:
            break
        df.write(chunk)
        rem -= len(chunk)
"#;
    let status = Command::new("uv")
        .args([
            "run",
            "python",
            "-c",
            script,
            src_path.to_str().unwrap(),
            &src_off.to_string(),
            &len.to_string(),
            dst_path.to_str().unwrap(),
            &dst_off.to_string(),
        ])
        .status()
        .expect("clone_file_range_cow via uv run python");
    assert!(
        status.success(),
        "clone_file_range_cow failed for {} -> {}",
        src_path.display(),
        dst_path.display()
    );
}

fn parse_apfs_gpt_slice(img_path: &Path) -> (u64, u64) {
    let out = Command::new("sfdisk")
        .args(["-J", img_path.to_str().unwrap()])
        .output()
        .expect("sfdisk -J");
    assert!(
        out.status.success(),
        "sfdisk -J failed on {}: {}",
        img_path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let j: Value = serde_json::from_slice(&out.stdout).expect("parse sfdisk json");
    let parts = j["partitiontable"]["partitions"]
        .as_array()
        .expect("gpt partitions");
    let apfs = parts
        .iter()
        .find(|p| {
            p["type"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case("7C3457EF-0000-11AA-AA11-00306543ECAC"))
        })
        .unwrap_or_else(|| panic!("no APFS partition found in {}", img_path.display()));
    (apfs["start"].as_u64().unwrap(), apfs["size"].as_u64().unwrap())
}

#[test]
fn real_machine_multi_container_gpt_plain_and_filevault_e2e() {
    let repo_root = find_repo_root();
    let bench_dir = repo_root.join(".tmp").join("bench-disks");
    let plain_src = bench_dir.join("bench_plain.img");
    let fv_src = bench_dir.join("bench_fv.img");
    let fv_key = bench_dir.join("fv.keyfile");
    let Some(user_cache) = find_user_cache_dir() else {
        eprintln!("skipping multi_container E2E: ~/.cache/anymacfs/boot.img missing");
        return;
    };
    if !Path::new("/dev/kvm").exists()
        || !Path::new("/dev/fuse").exists()
        || !plain_src.is_file()
        || !fv_src.is_file()
        || !fv_key.is_file()
    {
        eprintln!("skipping multi_container E2E: prerequisites missing");
        return;
    }

    let fv_pass = fs::read_to_string(&fv_key)
        .expect("read fv keyfile")
        .trim()
        .to_string();
    let (p1_start_src, p1_size) = parse_apfs_gpt_slice(&plain_src);
    let (p2_start_src, p2_size) = parse_apfs_gpt_slice(&fv_src);

    let sandbox_root = repo_root
        .join(".tmp")
        .join(format!("autotest-multi-{}", std::process::id()));
    let _ = fs::remove_dir_all(&sandbox_root);
    let cache_dir = sandbox_root.join("cache");
    let run_dir = sandbox_root.join("run");
    let mnt_dir = sandbox_root.join("mnt");
    let work_dir = sandbox_root.join("work");
    for d in [&cache_dir, &run_dir, &mnt_dir, &work_dir] {
        fs::create_dir_all(d).unwrap();
    }

    for entry in [
        "boot.img",
        "boot.sig",
        "identity.json",
        "sequoia",
        "snapshots",
    ] {
        let src = user_cache.join(entry);
        if src.exists() {
            let status = Command::new("cp")
                .args([
                    "-a",
                    "--reflink=auto",
                    src.to_str().unwrap(),
                    cache_dir.join(entry).to_str().unwrap(),
                ])
                .status()
                .expect("cp -a --reflink=auto cache entry");
            assert!(status.success(), "copy failed for {}", src.display());
        }
    }
    let runtime_src = user_cache.join("runtime");
    if runtime_src.exists() {
        std::os::unix::fs::symlink(&runtime_src, cache_dir.join("runtime")).unwrap();
    }

    let multi_img = work_dir.join("multi_apfs.img");
    let align_up_8 = |s: u64| (s + 7) & !7;
    let dst_p1_start = 409640u64;
    let dst_p2_start = align_up_8(dst_p1_start + p1_size + 2048);
    let total_sectors = align_up_8(dst_p2_start + p2_size + 2048);
    let f = fs::File::create(&multi_img).unwrap();
    f.set_len(total_sectors * 512).unwrap();
    drop(f);

    let sfdisk_spec = format!(
        "label: gpt\n\
         first-lba: 34\n\
         unit: sectors\n\
         start={dst_p1_start}, size={p1_size}, type=7C3457EF-0000-11AA-AA11-00306543ECAC, name=\"PlainAPFS\"\n\
         start={dst_p2_start}, size={p2_size}, type=7C3457EF-0000-11AA-AA11-00306543ECAC, name=\"VaultAPFS\"\n"
    );
    let mut sf_child = Command::new("sfdisk")
        .args(["--no-reread", multi_img.to_str().unwrap()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sfdisk");
    {
        use std::io::Write;
        sf_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(sfdisk_spec.as_bytes())
            .unwrap();
    }
    let sf_out = sf_child.wait_with_output().expect("wait sfdisk");
    assert!(
        sf_out.status.success(),
        "sfdisk failed: {}",
        String::from_utf8_lossy(&sf_out.stderr)
    );

    clone_file_range_cow(
        &plain_src,
        p1_start_src * 512,
        p1_size * 512,
        &multi_img,
        dst_p1_start * 512,
    );
    clone_file_range_cow(
        &fv_src,
        p2_start_src * 512,
        p2_size * 512,
        &multi_img,
        dst_p2_start * 512,
    );

    let handle = NativeEngineHandle::start_with_options(NativeEngineOptions {
        cache_dir: Some(cache_dir),
        run_dir: Some(run_dir),
        mount_point: Some(mnt_dir),
        assets_dir: None,
        idle_timeout_secs: Some(0),
    })
    .expect("start isolated engine for multi-container test");

    let (server_stream, client_stream) = UnixStream::pair().expect("socketpair");
    let server_thread = std::thread::spawn(move || serve_ipc_stream(handle, server_stream));
    let client = Arc::new(IpcEngineClient::from_stream(client_stream));
    let sb = E2eSandbox {
        root: sandbox_root,
        client: Some(client),
        server_thread: Some(server_thread),
    };

    // (a) Verify canceling while locked exits cleanly to idle without hanging.
    let (st_c, m_c) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": multi_img.to_string_lossy(),
            "read_only": false,
            "fast_boot": true
        })),
    );
    assert_eq!(st_c, 202, "mount multi_apfs.img for cancel check: {m_c}");
    let mid_c = m_c["mount_id"].as_str().unwrap().to_string();
    let locked_c = sb.wait_mount_phase(&mid_c, "locked", Duration::from_secs(120));
    assert_eq!(
        locked_c["locked_devices"].as_array().map(|a| a.len()),
        Some(1),
        "expected 1 locked volume before cancel: {locked_c}"
    );
    let preview_vols_c = locked_c["volumes"].as_array().expect("preview volumes");
    assert!(
        preview_vols_c.iter().any(|v| v["locked"] == true)
            && preview_vols_c.iter().any(|v| v["locked"] == false),
        "expected both locked and unlocked volumes listed in locked state: {locked_c}"
    );
    let cancel_start = std::time::Instant::now();
    let (cst, cbody) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "mount_id": mid_c, "all": false, "force": false, "stop_vm": true })),
    );
    assert_eq!(cst, 200, "cancel locked mount failed: {cbody}");
    assert_eq!(cbody["message"].as_str(), Some("已取消挂载"));
    assert!(
        cancel_start.elapsed() < Duration::from_secs(15),
        "cancel while locked took too long: {:?}",
        cancel_start.elapsed()
    );
    let (_, status_after_cancel) = sb.req_json("GET", "/api/v1/status", None);
    assert!(
        status_after_cancel["mounts"]
            .as_array()
            .is_none_or(|a| a.is_empty()),
        "expected empty mounts after cancel: {status_after_cancel}"
    );

    // (b) Verify skip_locked mounts only the unencrypted APFS volume with full R/W FUSE access.
    let (st_s, m_s) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": multi_img.to_string_lossy(),
            "read_only": false,
            "fast_boot": true
        })),
    );
    assert_eq!(st_s, 202, "mount multi_apfs.img for skip_locked check: {m_s}");
    let mid_s = m_s["mount_id"].as_str().unwrap().to_string();
    let _locked_s = sb.wait_mount_phase(&mid_s, "locked", Duration::from_secs(120));
    let (skst, skbody) = sb.req_json(
        "POST",
        "/api/v1/unlock",
        Some(json!({ "mount_id": mid_s, "skip_locked": true })),
    );
    assert_eq!(skst, 200, "skip_locked unlock request failed: {skbody}");
    assert_eq!(skbody["skipped"].as_bool(), Some(true));
    let mounted_s = sb.wait_mount_phase(&mid_s, "mounted", Duration::from_secs(60));
    let vols_s = mounted_s["volumes"].as_array().expect("skip_locked volumes");
    assert_eq!(
        vols_s.len(),
        1,
        "expected only 1 unencrypted volume mounted with skip_locked: {mounted_s}"
    );
    let froot_s = vols_s[0]["finder_path"].as_str().expect("finder_path");
    let mp_s = PathBuf::from(mounted_s["mount_point"].as_str().unwrap());
    let sample_s = work_dir.join("skip_locked_sample.txt");
    let payload_s = "skip-locked-plain-only-".repeat(32);
    fs::write(&sample_s, payload_s.as_bytes()).unwrap();
    let expected_sha_s = sha256_bytes(payload_s.as_bytes());
    let imported_s = sb
        .client()
        .import_local_file(&sample_s, froot_s)
        .expect("import into plain volume under skip_locked");
    let subpath_s = vols_s[0]["mount_subpath"]
        .as_str()
        .unwrap_or("/")
        .trim_start_matches('/');
    let fuse_file_s = mp_s.join(subpath_s).join("skip_locked_sample.txt");
    assert_eq!(sha256_file(&fuse_file_s), expected_sha_s);
    let _ = imported_s;
    let (est_s, ebody_s) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "all": true, "force": false, "stop_vm": true })),
    );
    assert_eq!(est_s, 200, "unmount after skip_locked failed: {ebody_s}");

    // (c) Full unlock with passphrase still mounts BOTH APFS containers.
    let (st, m) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": multi_img.to_string_lossy(),
            "read_only": false,
            "fast_boot": true
        })),
    );
    assert_eq!(st, 202, "mount multi_apfs.img: {m}");
    let mid = m["mount_id"].as_str().unwrap().to_string();

    // Must detect the FileVault container on the second APFS partition and prompt for unlock.
    let locked = sb.wait_mount_phase(&mid, "locked", Duration::from_secs(120));
    let locked_devs = locked["locked_devices"].as_array().expect("locked_devices");
    assert_eq!(
        locked_devs.len(),
        1,
        "expected exactly 1 locked FileVault volume on dual-APFS GPT disk: {locked}"
    );
    let locked_dev = locked_devs[0].as_str().unwrap().to_string();

    let (ust, ubody) = sb.req_json(
        "POST",
        "/api/v1/unlock",
        Some(json!({
            "mount_id": mid,
            "device": locked_dev,
            "passphrase": fv_pass
        })),
    );
    assert_eq!(ust, 200, "unlock second APFS container: {ubody}");

    let mounted = sb.wait_mount_phase(&mid, "mounted", Duration::from_secs(60));
    let vols = mounted["volumes"].as_array().expect("volumes array");
    assert_eq!(
        vols.len(),
        2,
        "expected BOTH APFS containers mounted from multi_apfs.img, got: {mounted}"
    );
    let mp = PathBuf::from(mounted["mount_point"].as_str().unwrap());

    for (idx, vol) in vols.iter().enumerate() {
        let froot = vol["finder_path"].as_str().expect("finder_path");
        let subpath = vol["mount_subpath"]
            .as_str()
            .unwrap_or("/")
            .trim_start_matches('/');
        let sample = work_dir.join(format!("multi_sample_{idx}.txt"));
        let payload = format!("multi-container-vol-{idx}-payload-").repeat(64);
        fs::write(&sample, payload.as_bytes()).unwrap();
        let expected_sha = sha256_bytes(payload.as_bytes());

        let imported = sb
            .client()
            .import_local_file(&sample, froot)
            .unwrap_or_else(|e| panic!("import into vol {idx} ({froot}) failed: {e}"));
        let exported = work_dir.join(format!("multi_export_{idx}.txt"));
        sb.client()
            .export_local_file(&imported, &exported)
            .unwrap_or_else(|e| panic!("export from vol {idx} failed: {e}"));
        assert_eq!(sha256_file(&exported), expected_sha);

        let fuse_file = mp.join(subpath).join(format!("multi_sample_{idx}.txt"));
        assert_eq!(
            sha256_file(&fuse_file),
            expected_sha,
            "FUSE path sha256 mismatch at {}",
            fuse_file.display()
        );
    }

    let (est, ebody) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "all": true, "force": false, "stop_vm": true })),
    );
    assert_eq!(est, 200, "unmount multi_apfs.img: {ebody}");
}

#[test]
fn real_machine_sudo_split_process_ipc_e2e() {
    use std::os::unix::io::FromRawFd;

    const ROLE_ENV: &str = "ANYMACFS_SUDO_TEST_ROLE";
    const FD_ENV: &str = "ANYMACFS_TEST_IPC_FD";

    match std::env::var(ROLE_ENV).ok().as_deref() {
        Some("child") => {
            let euid = unsafe { libc::geteuid() };
            assert_ne!(euid, 0, "split UI child must drop privileges to non-root");
            let fd: i32 = std::env::var(FD_ENV)
                .expect("ipc fd env")
                .parse()
                .expect("parse ipc fd");
            let client = Arc::new(unsafe { IpcEngineClient::from_raw_fd(fd) });

            let rep = client
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: "/api/v1/status".into(),
                    body: Vec::new(),
                })
                .expect("status over split IPC");
            assert_eq!(rep.status, 200);
            let status: Value = serde_json::from_slice(&rep.body).unwrap();
            assert_eq!(status["effective_uid"], 0);
            assert_eq!(status["can_elevate"], false);

            let drep = client
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: "/api/v1/disks".into(),
                    body: Vec::new(),
                })
                .expect("disks over split IPC");
            assert_eq!(drep.status, 200);
            let disks: Value = serde_json::from_slice(&drep.body).unwrap();
            let list = disks["disks"].as_array().expect("disks array");
            if let Some(sdb) = list.iter().find(|d| d["path"] == "/dev/sdb") {
                assert_eq!(sdb["access_denied"], false, "root scan must read /dev/sdb");
                let model = sdb["model"].as_str().unwrap_or("");
                assert!(
                    model.contains("NVME USB") && model.contains("3.2"),
                    "unexpected /dev/sdb model: {model}"
                );
                if let Some(p2) = sdb["partitions"]
                    .as_array()
                    .and_then(|arr| arr.iter().find(|p| p["index"] == 2))
                {
                    assert_eq!(p2["fs_type"], "exFAT");
                    assert_eq!(p2["name"], "UNIXNU_XFER");
                }
            }
            if let Some(sda) = list.iter().find(|d| d["path"] == "/dev/sda") {
                let model = sda["model"].as_str().unwrap_or("");
                assert!(
                    !model.starts_with("ATA "),
                    "generic ATA prefix should be stripped from model: {model}"
                );
            }

            // Concurrent container terminal long-poll must not block /api/v1/status.
            let orep = client
                .call_sync(InProcessRequest {
                    method: "POST".into(),
                    path_and_query: "/api/v1/terminal/open".into(),
                    body: serde_json::to_vec(&json!({ "target": "container", "cols": 80, "rows": 24 }))
                        .unwrap(),
                })
                .expect("terminal open");
            assert_eq!(orep.status, 200);
            let opened: Value = serde_json::from_slice(&orep.body).unwrap();
            let sid = opened["session_id"].as_str().unwrap().to_string();
            let client_poll = Arc::clone(&client);
            let sid_poll = sid.clone();
            let poll_th = std::thread::spawn(move || {
                let _ = client_poll.call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: format!(
                        "/api/v1/terminal/poll?session_id={sid_poll}&timeout_ms=2500"
                    ),
                    body: Vec::new(),
                });
            });
            std::thread::sleep(Duration::from_millis(120));
            let t0 = Instant::now();
            let srep = client
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: "/api/v1/status".into(),
                    body: Vec::new(),
                })
                .expect("concurrent status");
            assert_eq!(srep.status, 200);
            assert!(
                t0.elapsed() < Duration::from_millis(500),
                "status blocked during terminal long-poll: {:?}",
                t0.elapsed()
            );
            let _ = client.call_sync(InProcessRequest {
                method: "POST".into(),
                path_and_query: "/api/v1/terminal/close".into(),
                body: serde_json::to_vec(&json!({ "session_id": sid })).unwrap(),
            });
            let _ = poll_th.join();
            let _ = client.shutdown();
        }
        Some("parent") => {
            assert_eq!(unsafe { libc::geteuid() }, 0, "parent role must run as root");
            let repo_root = find_repo_root();
            let sandbox_root = repo_root
                .join(".tmp")
                .join(format!("autotest-sudo-{}", std::process::id()));
            let _ = fs::remove_dir_all(&sandbox_root);
            let cache_dir = sandbox_root.join("cache");
            let run_dir = sandbox_root.join("run");
            let mnt_dir = sandbox_root.join("mnt");
            for d in [&cache_dir, &run_dir, &mnt_dir] {
                fs::create_dir_all(d).unwrap();
            }

            let session = anymacfs::desktop::should_split_sudo_desktop_session()
                .expect("expected sudo desktop session under sudo");
            let handle = NativeEngineHandle::start_with_options(NativeEngineOptions {
                cache_dir: Some(cache_dir),
                run_dir: Some(run_dir),
                mount_point: Some(mnt_dir),
                assets_dir: None,
                idle_timeout_secs: Some(0),
            })
            .expect("start root engine handle");
            let exe = std::env::current_exe().expect("current test exe");
            unsafe {
                std::env::set_var(ROLE_ENV, "child");
            }
            let child_args = vec![
                "--exact".to_string(),
                "real_machine_sudo_split_process_ipc_e2e".to_string(),
                "--nocapture".to_string(),
            ];
            let (mut child, parent_stream) =
                anymacfs::spawn_sudo_ui_child(&session, &exe, &child_args, FD_ENV)
                    .expect("spawn_sudo_ui_child");
            let _ = serve_ipc_stream(handle, parent_stream);
            let status = child.wait().expect("wait split child");
            let _ = fs::remove_dir_all(&sandbox_root);
            assert!(status.success(), "split child failed: {status}");
        }
        _ => {
            let passwordless = Command::new("sudo")
                .args(["-n", "true"])
                .status()
                .is_ok_and(|s| s.success());
            let sudo_pass = std::env::var("ANYMACFS_TEST_SUDO_PASS").ok();
            if !passwordless && sudo_pass.is_none() {
                eprintln!(
                    "skipping real_machine_sudo_split_process_ipc_e2e: neither passwordless sudo nor ANYMACFS_TEST_SUDO_PASS available"
                );
                return;
            }
            let exe = std::env::current_exe().expect("current test exe");
            let mut cmd = Command::new("sudo");
            if !passwordless {
                cmd.arg("-S");
            }
            cmd.args([
                "env",
                &format!("{ROLE_ENV}=parent"),
                exe.to_str().unwrap(),
                "--exact",
                "real_machine_sudo_split_process_ipc_e2e",
                "--nocapture",
            ]);
            if !passwordless {
                cmd.stdin(std::process::Stdio::piped());
            }
            let mut child = cmd.spawn().expect("spawn sudo parent test");
            if let Some(pass) = sudo_pass {
                if !passwordless {
                    use std::io::Write;
                    child
                        .stdin
                        .as_mut()
                        .unwrap()
                        .write_all(format!("{pass}\n").as_bytes())
                        .unwrap();
                    drop(child.stdin.take());
                }
            }
            let status = child.wait().expect("wait sudo parent test");
            assert!(status.success(), "sudo split-process E2E failed: {status}");
        }
    }
}

#[test]
fn real_machine_sudo_auto_unmount_host_conflict_e2e() {
    const ROLE_ENV: &str = "ANYMACFS_AUTO_UMOUNT_TEST_ROLE";

    if std::env::var(ROLE_ENV).ok().as_deref() == Some("root") {
        assert_eq!(unsafe { libc::geteuid() }, 0, "must run as root");
        let repo_root = find_repo_root();
        let root_dir = repo_root
            .join(".tmp")
            .join(format!("autotest-host-conflict-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root_dir);
        let host_mnt = root_dir.join("host_mnt");
        fs::create_dir_all(&host_mnt).unwrap();
        let img = root_dir.join("conflict.img");
        let f = fs::File::create(&img).unwrap();
        f.set_len(32 * 1024 * 1024).unwrap();
        drop(f);

        struct LoopCleanup {
            root_dir: PathBuf,
            host_mnt: PathBuf,
            loop_dev: Option<String>,
        }
        impl Drop for LoopCleanup {
            fn drop(&mut self) {
                let _ = Command::new("umount").arg(&self.host_mnt).status();
                if let Some(ref ld) = self.loop_dev {
                    let _ = Command::new("losetup").args(["-d", ld]).status();
                }
                let _ = fs::remove_dir_all(&self.root_dir);
            }
        }
        let mut guard = LoopCleanup {
            root_dir: root_dir.clone(),
            host_mnt: host_mnt.clone(),
            loop_dev: None,
        };

        let mut sf = Command::new("sfdisk")
            .args(["--no-reread", img.to_str().unwrap()])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn sfdisk");
        {
            use std::io::Write;
            sf.stdin
                .as_mut()
                .unwrap()
                .write_all(b"label: gpt\nunit: sectors\nstart=2048, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"XFER\"\n")
                .unwrap();
        }
        let sf_out = sf.wait_with_output().expect("wait sfdisk");
        assert!(sf_out.status.success(), "sfdisk failed: {}", String::from_utf8_lossy(&sf_out.stderr));

        let lo_out = Command::new("losetup")
            .args(["-fP", "--show", img.to_str().unwrap()])
            .output()
            .expect("losetup -fP --show");
        assert!(lo_out.status.success(), "losetup failed: {}", String::from_utf8_lossy(&lo_out.stderr));
        let loop_dev = String::from_utf8_lossy(&lo_out.stdout).trim().to_string();
        let part_dev = format!("{loop_dev}p1");
        guard.loop_dev = Some(loop_dev.clone());

        for _ in 0..20 {
            if Path::new(&part_dev).exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(Path::new(&part_dev).exists(), "partition node missing: {part_dev}");

        let mkfs_out = Command::new("mkfs.vfat")
            .args(["-n", "TESTXFER", &part_dev])
            .output()
            .expect("mkfs.vfat");
        assert!(mkfs_out.status.success(), "mkfs.vfat failed: {}", String::from_utf8_lossy(&mkfs_out.stderr));

        let mnt_out = Command::new("mount")
            .args([&part_dev, host_mnt.to_str().unwrap()])
            .output()
            .expect("mount loop partition");
        assert!(mnt_out.status.success(), "mount failed: {}", String::from_utf8_lossy(&mnt_out.stderr));

        // 1. API pre-flight without confirmation MUST return 409 host_mount_conflict and keep mounted.
        let cache_dir = root_dir.join("cache");
        let run_dir = root_dir.join("run");
        let mnt_dir = root_dir.join("mnt");
        for d in [&cache_dir, &run_dir, &mnt_dir] {
            fs::create_dir_all(d).unwrap();
        }
        if let Some(user_cache) = find_user_cache_dir() {
            let runtime_src = user_cache.join("runtime");
            if runtime_src.exists() {
                let _ = std::os::unix::fs::symlink(&runtime_src, cache_dir.join("runtime"));
            }
        }
        let handle = NativeEngineHandle::start_with_options(NativeEngineOptions {
            cache_dir: Some(cache_dir),
            run_dir: Some(run_dir),
            mount_point: Some(mnt_dir),
            assets_dir: None,
            idle_timeout_secs: Some(0),
        })
        .expect("start NativeEngineHandle in root host-conflict test");

        let rep_conflict = handle.call_in_process_sync(InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/mount".into(),
            body: serde_json::to_vec(&json!({
                "target": loop_dev,
                "read_only": false,
                "fast_boot": false
            }))
            .unwrap(),
        });
        assert_eq!(
            rep_conflict.status,
            409,
            "expected 409 host_mount_conflict, got {}: {}",
            rep_conflict.status,
            String::from_utf8_lossy(&rep_conflict.body)
        );
        let conflict_json: Value = serde_json::from_slice(&rep_conflict.body).unwrap();
        assert_eq!(conflict_json["error"].as_str(), Some("host_mount_conflict"));
        assert_eq!(conflict_json["can_auto_unmount"].as_bool(), Some(true));
        assert!(
            anymacfs::check_host_mount_conflicts(&loop_dev, false, false).is_err(),
            "mount must remain active when confirmation flag is false"
        );

        // 2. Busy process holding cwd inside host_mnt must fail safely without unmounting.
        let mut busy = Command::new("sleep")
            .arg("30")
            .current_dir(&host_mnt)
            .spawn()
            .expect("spawn busy sleep");
        let rep_busy = handle.call_in_process_sync(InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/mount".into(),
            body: serde_json::to_vec(&json!({
                "target": loop_dev,
                "read_only": false,
                "fast_boot": false,
                "auto_unmount_host_conflicts": true
            }))
            .unwrap(),
        });
        let busy_res = anymacfs::resolve_host_mount_conflicts(&loop_dev, false, false);
        let _ = busy.kill();
        let _ = busy.wait();
        assert_eq!(
            rep_busy.status,
            409,
            "expected 409 mount_busy from API, got {}: {}",
            rep_busy.status,
            String::from_utf8_lossy(&rep_busy.body)
        );
        let busy_json: Value = serde_json::from_slice(&rep_busy.body).unwrap();
        assert_eq!(busy_json["error"].as_str(), Some("mount_busy"));
        assert!(
            busy_json["busy_processes"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|p| p["comm"].as_str().is_some_and(|c| c.contains("sleep")))),
            "expected sleep in API busy_processes: {busy_json}"
        );
        match busy_res {
            Err(anymacfs::DiskSafetyError::HostMountBusy { busy_processes, .. }) => {
                assert!(
                    busy_processes.iter().any(|p| p.comm.contains("sleep")),
                    "expected sleep in busy_processes, got {busy_processes:?}"
                );
            }
            other => panic!("expected HostMountBusy, got {other:?}"),
        }
        assert!(
            anymacfs::check_host_mount_conflicts(&loop_dev, false, false).is_err(),
            "mount must remain active when busy"
        );

        // 3. Once idle, confirmed auto-unmount cleanly removes the conflicting host partition mount.
        // Pass an invalid macos_version so the background mount_with_id fails fast in build_mount_cfg
        // after post_mount completes conflict resolution, without downloading BaseSystem.dmg.
        let rep_ok = handle.call_in_process_sync(InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/mount".into(),
            body: serde_json::to_vec(&json!({
                "target": loop_dev,
                "read_only": false,
                "fast_boot": false,
                "macos_version": "skip-vm-boot",
                "auto_unmount_host_conflicts": true
            }))
            .unwrap(),
        });
        assert_eq!(
            rep_ok.status,
            202,
            "expected 202 after confirmed auto-unmount, got {}: {}",
            rep_ok.status,
            String::from_utf8_lossy(&rep_ok.body)
        );
        assert!(
            anymacfs::check_host_mount_conflicts(&loop_dev, false, false).is_ok(),
            "conflict check must pass after confirmed auto-unmount"
        );
        // Wait briefly for build_mount_cfg to reject the sentinel macos_version cleanly.
        let ok_json: Value = serde_json::from_slice(&rep_ok.body).unwrap();
        let mid_ok = ok_json["mount_id"].as_str().unwrap_or_default().to_string();
        for _ in 0..40 {
            let st_rep = handle.call_in_process_sync(InProcessRequest {
                method: "GET".into(),
                path_and_query: "/api/v1/status".into(),
                body: Vec::new(),
            });
            let st_json: Value = serde_json::from_slice(&st_rep.body).unwrap_or_default();
            let done = st_json["mounts"].as_array().is_none_or(|arr| {
                arr.iter()
                    .find(|m| m["mount_id"].as_str() == Some(mid_ok.as_str()))
                    .is_none_or(|m| m["phase"].as_str() == Some("error"))
            });
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        handle.shutdown();
        return;
    }

    let passwordless = Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    let sudo_pass = std::env::var("ANYMACFS_TEST_SUDO_PASS").ok();
    if !passwordless && sudo_pass.is_none() {
        eprintln!(
            "skipping real_machine_sudo_auto_unmount_host_conflict_e2e: neither passwordless sudo nor ANYMACFS_TEST_SUDO_PASS available"
        );
        return;
    }
    let exe = std::env::current_exe().expect("current test exe");
    let mut cmd = Command::new("sudo");
    if !passwordless {
        cmd.arg("-S");
    }
    cmd.args([
        "env",
        &format!("{ROLE_ENV}=root"),
        exe.to_str().unwrap(),
        "--exact",
        "real_machine_sudo_auto_unmount_host_conflict_e2e",
        "--nocapture",
    ]);
    if !passwordless {
        cmd.stdin(std::process::Stdio::piped());
    }
    let mut child = cmd.spawn().expect("spawn sudo auto-unmount test");
    if let Some(pass) = sudo_pass {
        if !passwordless {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(format!("{pass}\n").as_bytes())
                .unwrap();
            drop(child.stdin.take());
        }
    }
    let status = child.wait().expect("wait sudo auto-unmount test");
    assert!(status.success(), "sudo auto-unmount E2E failed: {status}");
}

#[test]
fn real_machine_mixed_apfs_and_exfat_e2e() {
    let repo_root = find_repo_root();
    let bench_dir = repo_root.join(".tmp").join("bench-disks");
    let plain_src = bench_dir.join("bench_plain.img");
    let Some(user_cache) = find_user_cache_dir() else {
        eprintln!("skipping mixed_apfs_and_exfat E2E: ~/.cache/anymacfs/boot.img missing");
        return;
    };
    if !Path::new("/dev/kvm").exists()
        || !Path::new("/dev/fuse").exists()
        || !plain_src.is_file()
    {
        eprintln!("skipping mixed_apfs_and_exfat E2E: prerequisites missing");
        return;
    }

    let (apfs_start_src, apfs_size) = parse_apfs_gpt_slice(&plain_src);
    let sandbox_root = repo_root
        .join(".tmp")
        .join(format!("autotest-mixed-exfat-{}", std::process::id()));
    let _ = fs::remove_dir_all(&sandbox_root);
    let cache_dir = sandbox_root.join("cache");
    let run_dir = sandbox_root.join("run");
    let mnt_dir = sandbox_root.join("mnt");
    let work_dir = sandbox_root.join("work");
    for d in [&cache_dir, &run_dir, &mnt_dir, &work_dir] {
        fs::create_dir_all(d).unwrap();
    }

    for entry in ["boot.img", "boot.sig", "identity.json", "sequoia"] {
        let src = user_cache.join(entry);
        if src.exists() {
            let status = Command::new("cp")
                .args([
                    "-a",
                    "--reflink=auto",
                    src.to_str().unwrap(),
                    cache_dir.join(entry).to_str().unwrap(),
                ])
                .status()
                .expect("cp -a --reflink=auto cache entry");
            assert!(status.success(), "copy failed for {}", src.display());
        }
    }

    let efi_part_img = work_dir.join("efi_part.img");
    let efi_sectors: u64 = 40 * 2048; // 40 MiB FAT32 EFI
    let f = fs::File::create(&efi_part_img).unwrap();
    f.set_len(efi_sectors * 512).unwrap();
    drop(f);
    let efi_out = Command::new("mkfs.vfat")
        .args(["-F", "32", "-n", "EFI", efi_part_img.to_str().unwrap()])
        .output()
        .expect("mkfs.vfat EFI");
    assert!(
        efi_out.status.success(),
        "mkfs.vfat EFI failed: {}",
        String::from_utf8_lossy(&efi_out.stderr)
    );

    let exfat_part_img = work_dir.join("exfat_part.img");
    let exfat_sectors: u64 = 32 * 2048; // 32 MiB exFAT
    let f = fs::File::create(&exfat_part_img).unwrap();
    f.set_len(exfat_sectors * 512).unwrap();
    drop(f);
    let exfat_out = Command::new("mkfs.exfat")
        .args(["-L", "EXFAT_XFER", exfat_part_img.to_str().unwrap()])
        .output()
        .expect("mkfs.exfat EXFAT_XFER");
    assert!(
        exfat_out.status.success(),
        "mkfs.exfat failed: {}",
        String::from_utf8_lossy(&exfat_out.stderr)
    );

    let mixed_img = work_dir.join("mixed_apfs_exfat.img");
    let align_up_8 = |s: u64| (s + 7) & !7;
    let dst_efi_start = 2048u64;
    let dst_exfat_start = align_up_8(dst_efi_start + efi_sectors + 2048);
    let dst_apfs_start = align_up_8(dst_exfat_start + exfat_sectors + 2048);
    let total_sectors = align_up_8(dst_apfs_start + apfs_size + 2048);
    let f = fs::File::create(&mixed_img).unwrap();
    f.set_len(total_sectors * 512).unwrap();
    drop(f);

    let sfdisk_spec = format!(
        "label: gpt\n\
         first-lba: 34\n\
         unit: sectors\n\
         start={dst_efi_start}, size={efi_sectors}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"EFI System Partition\"\n\
         start={dst_exfat_start}, size={exfat_sectors}, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"EXFAT_XFER\"\n\
         start={dst_apfs_start}, size={apfs_size}, type=7C3457EF-0000-11AA-AA11-00306543ECAC, name=\"PlainAPFS\"\n"
    );
    let mut sf_child = Command::new("sfdisk")
        .args(["--no-reread", mixed_img.to_str().unwrap()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sfdisk");
    {
        use std::io::Write;
        sf_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(sfdisk_spec.as_bytes())
            .unwrap();
    }
    let sf_out = sf_child.wait_with_output().expect("wait sfdisk");
    assert!(
        sf_out.status.success(),
        "sfdisk failed: {}",
        String::from_utf8_lossy(&sf_out.stderr)
    );

    clone_file_range_cow(
        &efi_part_img,
        0,
        efi_sectors * 512,
        &mixed_img,
        dst_efi_start * 512,
    );
    clone_file_range_cow(
        &exfat_part_img,
        0,
        exfat_sectors * 512,
        &mixed_img,
        dst_exfat_start * 512,
    );
    clone_file_range_cow(
        &plain_src,
        apfs_start_src * 512,
        apfs_size * 512,
        &mixed_img,
        dst_apfs_start * 512,
    );

    let handle = NativeEngineHandle::start_with_options(NativeEngineOptions {
        cache_dir: Some(cache_dir),
        run_dir: Some(run_dir),
        mount_point: Some(mnt_dir),
        assets_dir: None,
        idle_timeout_secs: Some(0),
    })
    .expect("start isolated engine for mixed APFS+exFAT test");

    let (server_stream, client_stream) = UnixStream::pair().expect("socketpair");
    let server_thread = std::thread::spawn(move || serve_ipc_stream(handle, server_stream));
    let client = Arc::new(IpcEngineClient::from_stream(client_stream));
    let sb = E2eSandbox {
        root: sandbox_root,
        client: Some(client),
        server_thread: Some(server_thread),
    };

    let (st, m) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": mixed_img.to_string_lossy(),
            "read_only": false,
            "fast_boot": true
        })),
    );
    assert_eq!(st, 202, "mount mixed_apfs_exfat.img: {m}");
    let mid = m["mount_id"].as_str().unwrap().to_string();

    let mounted = sb.wait_mount_phase(&mid, "mounted", Duration::from_secs(240));
    let display_name = mounted["display_name"].as_str().unwrap_or("");
    assert!(
        !display_name.contains("ANYMACFS-S"),
        "display_name must not expose synthetic slot name: {mounted}"
    );

    let vols = mounted["volumes"].as_array().expect("volumes array");
    assert_eq!(
        vols.len(),
        2,
        "expected exactly 2 mounted volumes (APFS + exFAT, skipping EFI), got: {mounted}"
    );
    assert!(
        vols.iter().any(|v| v["fs_type"] == "apfs"),
        "expected an APFS volume in {vols:?}"
    );
    assert!(
        vols.iter().any(|v| v["fs_type"] == "exfat"),
        "expected an exFAT volume in {vols:?}"
    );
    assert!(
        vols.iter()
            .all(|v| !v["name"].as_str().unwrap_or("").eq_ignore_ascii_case("EFI")),
        "EFI partition must not be mounted: {vols:?}"
    );

    let mp0 = vols[0]["mount_point"].as_str().unwrap_or("");
    let mp1 = vols[1]["mount_point"].as_str().unwrap_or("");
    assert_ne!(mp0, mp1, "multi-volume cards must expose distinct subpaths: {vols:?}");

    for (idx, vol) in vols.iter().enumerate() {
        let froot = vol["finder_path"].as_str().expect("finder_path");
        let vol_mp = PathBuf::from(vol["mount_point"].as_str().expect("vol mount_point"));
        let fs_tag = vol["fs_type"].as_str().unwrap_or("fs");
        let fname = format!("mixed_{fs_tag}_{idx}.txt");
        let sample = work_dir.join(&fname);
        let payload = format!("mixed-payload-{fs_tag}-{idx}-").repeat(32);
        fs::write(&sample, payload.as_bytes()).unwrap();
        let expected_sha = sha256_bytes(payload.as_bytes());

        let imported = sb
            .client()
            .import_local_file(&sample, froot)
            .unwrap_or_else(|e| panic!("import into {fs_tag} ({froot}) failed: {e}"));
        let exported = work_dir.join(format!("export_{fname}"));
        sb.client()
            .export_local_file(&imported, &exported)
            .unwrap_or_else(|e| panic!("export from {fs_tag} failed: {e}"));
        assert_eq!(sha256_file(&exported), expected_sha);

        let fuse_file = vol_mp.join(&fname);
        assert_eq!(
            sha256_file(&fuse_file),
            expected_sha,
            "FUSE path sha256 mismatch at {}",
            fuse_file.display()
        );
    }

    let (est, ebody) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "all": true, "force": false, "stop_vm": true })),
    );
    assert_eq!(est, 200, "unmount mixed_apfs_exfat.img: {ebody}");
}
