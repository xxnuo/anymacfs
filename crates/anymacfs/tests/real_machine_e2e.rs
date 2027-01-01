#![cfg(target_os = "linux")]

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
            if !status.success() {
                if entry == "snapshots" {
                    let _ = fs::remove_dir_all(&dst);
                    eprintln!(
                        "[e2e] warning: skipping unreadable snapshots dir {}; will cold-boot VM",
                        src.display()
                    );
                } else {
                    panic!("copy failed for {}", src.display());
                }
            }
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
    let client = Arc::new(IpcEngineClient::from_stream(client_stream).expect("create ipc client"));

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
    let m1_vol_mp = PathBuf::from(
        m1_state["volumes"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v["mount_point"].as_str())
            .or_else(|| m1_state["mount_point"].as_str())
            .unwrap(),
    );

    let test_dir = m1_vol_mp.join("autotest_dir");
    fs::create_dir_all(&test_dir).expect("mkdir autotest_dir");

    let sample_bytes = b"anymacfs-e2e-payload-0123456789-hello-apfs\n".repeat(128);
    let sample_sha = sha256_bytes(&sample_bytes);
    let imported = test_dir.join("测试文件.txt");
    fs::write(&imported, &sample_bytes).expect("write sample to FUSE");
    let listed_names: Vec<String> = fs::read_dir(&test_dir)
        .expect("read_dir autotest_dir")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    assert!(listed_names.iter().any(|n| n == "测试文件.txt"));

    let copied_path = test_dir.join("cloned.txt");
    fs::copy(&imported, &copied_path).expect("copy inside FUSE");
    let renamed_path = test_dir.join("renamed.txt");
    fs::rename(&copied_path, &renamed_path).expect("rename inside FUSE");
    assert_eq!(sha256_file(&renamed_path), sample_sha);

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
    let m2_vol_mp = PathBuf::from(
        m2_state["volumes"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v["mount_point"].as_str())
            .or_else(|| m2_state["mount_point"].as_str())
            .unwrap(),
    );

    let fv_dst = m2_vol_mp.join("from_plain.txt");
    fs::copy(&imported, &fv_dst).expect("cross-disk copy via FUSE");
    assert_eq!(sha256_file(&fv_dst), sample_sha);

    // 4. APFS snapshot create -> delete live -> mount snapshot RO -> verify file returns & RO enforced -> back to RW.
    let plain_dev = m1_state["volumes"][0]["dev"].as_str().unwrap().to_string();
    let (st, snap_c) = sb.req_json(
        "POST",
        "/api/v1/snapshots/create",
        Some(json!({ "device": plain_dev, "snapshot_name": "autotest-snap-1" })),
    );
    assert_eq!(st, 200, "create snapshot: {snap_c}");

    fs::remove_file(&renamed_path).expect("delete live renamed.txt");

    let (st, sm) = sb.req_json(
        "POST",
        "/api/v1/snapshots/mount",
        Some(json!({ "device": plain_dev, "snapshot_name": "autotest-snap-1" })),
    );
    assert_eq!(st, 202, "mount snapshot: {sm}");
    let snap_m = sb.wait_any_mounted_for_target("plain.img", Duration::from_secs(60));
    assert_eq!(snap_m["read_only"], true);
    let snap_mp = PathBuf::from(
        snap_m["volumes"][0]["mount_point"]
            .as_str()
            .or_else(|| snap_m["mount_point"].as_str())
            .unwrap(),
    );
    let snap_file = snap_mp.join("autotest_dir/renamed.txt");
    assert_eq!(sha256_file(&snap_file), sample_sha);
    assert!(
        fs::create_dir(snap_mp.join("should_fail_ro")).is_err(),
        "mkdir on RO snapshot must fail"
    );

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
            let dst = cache_dir.join(entry);
            let status = Command::new("cp")
                .args([
                    "-a",
                    "--reflink=auto",
                    src.to_str().unwrap(),
                    dst.to_str().unwrap(),
                ])
                .status()
                .expect("cp -a --reflink=auto cache entry");
            if !status.success() {
                if entry == "snapshots" {
                    let _ = fs::remove_dir_all(&dst);
                    eprintln!(
                        "[e2e] warning: skipping unreadable snapshots dir {}; will cold-boot VM",
                        src.display()
                    );
                } else {
                    panic!("copy failed for {}", src.display());
                }
            }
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
    let client = Arc::new(IpcEngineClient::from_stream(client_stream).expect("create ipc client"));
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
    let mp_s = PathBuf::from(mounted_s["mount_point"].as_str().unwrap());
    let payload_s = "skip-locked-plain-only-".repeat(32);
    let expected_sha_s = sha256_bytes(payload_s.as_bytes());
    let subpath_s = vols_s[0]["mount_subpath"]
        .as_str()
        .unwrap_or("/")
        .trim_start_matches('/');
    let fuse_file_s = mp_s.join(subpath_s).join("skip_locked_sample.txt");
    fs::write(&fuse_file_s, payload_s.as_bytes()).expect("write plain volume under skip_locked");
    assert_eq!(sha256_file(&fuse_file_s), expected_sha_s);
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
        let subpath = vol["mount_subpath"]
            .as_str()
            .unwrap_or("/")
            .trim_start_matches('/');
        let payload = format!("multi-container-vol-{idx}-payload-").repeat(64);
        let expected_sha = sha256_bytes(payload.as_bytes());

        let fuse_file = mp.join(subpath).join(format!("multi_sample_{idx}.txt"));
        fs::write(&fuse_file, payload.as_bytes())
            .unwrap_or_else(|e| panic!("write vol {idx} ({}) failed: {e}", fuse_file.display()));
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
    use std::os::unix::process::CommandExt;
    use anymacfs::{DaemonIpcClient, RunningDaemonServer};

    const ROLE_ENV: &str = "ANYMACFS_SUDO_TEST_ROLE";
    const SOCK_ENV: &str = "ANYMACFS_TEST_DAEMON_SOCK";

    match std::env::var(ROLE_ENV).ok().as_deref() {
        Some("child") => {
            let euid = unsafe { libc::geteuid() };
            assert_ne!(euid, 0, "unprivileged UI client must run as non-root");
            let sock = std::env::var(SOCK_ENV).expect("daemon sock env");
            let client = DaemonIpcClient::connect_endpoint(&sock).expect("connect daemon IPC");

            let rep = client
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: "/api/v1/status".into(),
                    body: Vec::new(),
                })
                .expect("status over daemon IPC");
            assert_eq!(rep.status, 200);
            let status: Value = serde_json::from_slice(&rep.body).unwrap();
            assert_eq!(status["effective_uid"], 0);

            let drep = client
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: "/api/v1/disks".into(),
                    body: Vec::new(),
                })
                .expect("disks over daemon IPC");
            assert_eq!(drep.status, 200);
            let disks: Value = serde_json::from_slice(&drep.body).unwrap();
            let list = disks["disks"].as_array().expect("disks array");
            if let Some(sdb) = list.iter().find(|d| d["path"] == "/dev/sdb") {
                assert_eq!(sdb["access_denied"], false, "daemon root scan must read /dev/sdb");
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
        }
        Some("parent") => {
            assert_eq!(unsafe { libc::geteuid() }, 0, "parent daemon role must run as root");
            let sudo_uid: u32 = std::env::var("SUDO_UID")
                .expect("SUDO_UID")
                .trim()
                .parse()
                .expect("parse SUDO_UID");
            let sudo_gid: u32 = std::env::var("SUDO_GID")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(sudo_uid);
            assert_ne!(sudo_uid, 0, "SUDO_UID must be non-root");

            let repo_root = find_repo_root();
            let sandbox_root = repo_root
                .join(".tmp")
                .join(format!("autotest-daemon-{}", std::process::id()));
            let _ = fs::remove_dir_all(&sandbox_root);
            let cache_dir = sandbox_root.join("cache");
            let run_dir = sandbox_root.join("run");
            let mnt_dir = sandbox_root.join("mnt");
            for d in [&cache_dir, &run_dir, &mnt_dir] {
                fs::create_dir_all(d).unwrap();
            }
            let sock_path = format!("/tmp/amfs-e2e-daemon-{}.sock", std::process::id());
            let _ = fs::remove_file(&sock_path);

            let handle = NativeEngineHandle::start_daemon_with_options(NativeEngineOptions {
                cache_dir: Some(cache_dir),
                run_dir: Some(run_dir),
                mount_point: Some(mnt_dir),
                assets_dir: None,
                idle_timeout_secs: Some(0),
            })
            .expect("start root daemon engine handle");
            let mut daemon = RunningDaemonServer::start_with_engine(sock_path.clone(), handle)
                .expect("start RunningDaemonServer");

            let exe = std::env::current_exe().expect("current test exe");
            let mut cmd = Command::new(&exe);
            cmd.args([
                "--exact",
                "real_machine_sudo_split_process_ipc_e2e",
                "--nocapture",
            ])
            .env(ROLE_ENV, "child")
            .env(SOCK_ENV, &sock_path);
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setgid(sudo_gid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::setuid(sudo_uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let status = cmd.status().expect("run unprivileged client child");
            assert!(status.success(), "unprivileged daemon client child failed: {status}");

            // Daemon must remain alive after unprivileged client process exits.
            let verify_client =
                DaemonIpcClient::connect_endpoint(&sock_path).expect("daemon still alive");
            let hrep = verify_client
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: "/api/v1/health".into(),
                    body: Vec::new(),
                })
                .expect("health after client exit");
            assert_eq!(hrep.status, 200);
            drop(verify_client);

            daemon.shutdown();
            let _ = fs::remove_dir_all(&sandbox_root);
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
            let dst = cache_dir.join(entry);
            let status = Command::new("cp")
                .args([
                    "-a",
                    "--reflink=auto",
                    src.to_str().unwrap(),
                    dst.to_str().unwrap(),
                ])
                .status()
                .expect("cp -a --reflink=auto cache entry");
            if !status.success() {
                if entry == "snapshots" {
                    let _ = fs::remove_dir_all(&dst);
                    eprintln!(
                        "[e2e] warning: skipping unreadable snapshots dir {}; will cold-boot VM",
                        src.display()
                    );
                } else {
                    panic!("copy failed for {}", src.display());
                }
            }
        }
    }
    let runtime_src = user_cache.join("runtime");
    if runtime_src.exists() {
        std::os::unix::fs::symlink(&runtime_src, cache_dir.join("runtime")).unwrap();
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
    let client = Arc::new(IpcEngineClient::from_stream(client_stream).expect("create ipc client"));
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
        let vol_mp = PathBuf::from(vol["mount_point"].as_str().expect("vol mount_point"));
        let fs_tag = vol["fs_type"].as_str().unwrap_or("fs");
        let fname = format!("mixed_{fs_tag}_{idx}.txt");
        let payload = format!("mixed-payload-{fs_tag}-{idx}-").repeat(32);
        let expected_sha = sha256_bytes(payload.as_bytes());

        let fuse_file = vol_mp.join(&fname);
        fs::write(&fuse_file, payload.as_bytes())
            .unwrap_or_else(|e| panic!("write {fs_tag} ({}) failed: {e}", fuse_file.display()));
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

fn skip_or_fail_matrix_prereq(reason: &str) {
    if std::env::var("ANYMACFS_STRICT_FIXTURES")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
    {
        panic!("ANYMACFS_STRICT_FIXTURES=1: required fixture/prereq missing ({reason})");
    }
    eprintln!("skipping real_machine_full_feature_matrix_e2e: {reason}");
}

fn extract_mount_root(mount_state: &Value) -> PathBuf {
    PathBuf::from(
        mount_state["mount_point"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                mount_state["volumes"]
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(|v| v["mount_point"].as_str())
            })
            .unwrap_or_else(|| panic!("missing mount_point in mount state: {mount_state}")),
    )
}

fn extract_first_vol_mp(mount_state: &Value) -> PathBuf {
    PathBuf::from(
        mount_state["volumes"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v["mount_point"].as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| mount_state["mount_point"].as_str())
            .unwrap_or_else(|| panic!("missing volume mount_point in mount state: {mount_state}")),
    )
}

fn assert_write_rejected(dir: &Path, probe_name: &str, ctx: &str) {
    let probe = dir.join(probe_name);
    let err = fs::write(&probe, b"ro-probe")
        .expect_err(&format!("{ctx}: write to {} must be rejected", probe.display()));
    assert!(
        err.raw_os_error() == Some(libc::EROFS)
            || err.kind() == std::io::ErrorKind::PermissionDenied,
        "{ctx}: expected EROFS or PermissionDenied writing {}, got: {err:?} (errno={:?})",
        probe.display(),
        err.raw_os_error()
    );
}

struct OwnedFdGuard(libc::c_int);
impl Drop for OwnedFdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

fn verify_parent_dotdot(dir: &Path, expected_parent: &Path, ctx: &str) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let expected_meta = fs::metadata(expected_parent).unwrap_or_else(|e| {
        panic!(
            "{ctx}: metadata on expected parent {} failed: {e}",
            expected_parent.display()
        )
    });
    let dotdot_path = dir.join("..");
    let dotdot_meta = fs::metadata(&dotdot_path).unwrap_or_else(|e| {
        panic!(
            "{ctx}: metadata on {} failed: {e}",
            dotdot_path.display()
        )
    });
    assert_eq!(
        (dotdot_meta.dev(), dotdot_meta.ino()),
        (expected_meta.dev(), expected_meta.ino()),
        "{ctx}: metadata({}/..) != metadata({})",
        dir.display(),
        expected_parent.display()
    );

    let canon_dotdot = dotdot_path.canonicalize().unwrap_or_else(|e| {
        panic!(
            "{ctx}: canonicalize({}) failed: {e}",
            dotdot_path.display()
        )
    });
    let canon_expected = expected_parent.canonicalize().unwrap_or_else(|e| {
        panic!(
            "{ctx}: canonicalize({}) failed: {e}",
            expected_parent.display()
        )
    });
    assert_eq!(
        canon_dotdot,
        canon_expected,
        "{ctx}: canonicalize({}/..) mismatch",
        dir.display()
    );

    // Exercise openat(dir_fd, "..") + fstat to verify kernel/FUSE lookup("..") directly.
    let c_dir = CString::new(dir.as_os_str().as_bytes()).expect("dir path CString");
    let c_dotdot = CString::new("..").unwrap();
    let dir_fd = unsafe { libc::open(c_dir.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(
        dir_fd >= 0,
        "{ctx}: open({}) failed: {}",
        dir.display(),
        std::io::Error::last_os_error()
    );
    let _dir_guard = OwnedFdGuard(dir_fd);

    let parent_fd =
        unsafe { libc::openat(dir_fd, c_dotdot.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(
        parent_fd >= 0,
        "{ctx}: openat({}, \"..\") failed: {}",
        dir.display(),
        std::io::Error::last_os_error()
    );
    let _parent_guard = OwnedFdGuard(parent_fd);

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(parent_fd, &mut st) };
    assert_eq!(
        rc,
        0,
        "{ctx}: fstat on openat({}, \"..\") failed: {}",
        dir.display(),
        std::io::Error::last_os_error()
    );
    assert_eq!(
        (st.st_dev as u64, st.st_ino as u64),
        (expected_meta.dev(), expected_meta.ino()),
        "{ctx}: openat({}, \"..\") returned wrong parent inode",
        dir.display()
    );
}

fn verify_tree_dotdot(root: &Path, max_dirs: usize, ctx: &str) -> usize {
    use std::collections::VecDeque;

    let mut checked = 0usize;
    let mut queue = VecDeque::new();
    queue.push_back(root.to_path_buf());

    while let Some(parent) = queue.pop_front() {
        let Ok(rd) = fs::read_dir(&parent) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                let child = entry.path();
                verify_parent_dotdot(&child, &parent, ctx);
                checked += 1;
                if checked >= max_dirs {
                    return checked;
                }
                queue.push_back(child);
            }
        }
    }
    checked
}

fn read_sample_regular_files(root: &Path, max_files: usize, ctx: &str) -> usize {
    use std::collections::VecDeque;

    let mut read_count = 0usize;
    let mut queue = VecDeque::new();
    queue.push_back(root.to_path_buf());

    while let Some(dir) = queue.pop_front() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let p = entry.path();
            if ft.is_dir() {
                queue.push_back(p);
            } else if ft.is_file() {
                let meta = fs::metadata(&p)
                    .unwrap_or_else(|e| panic!("{ctx}: metadata({}) failed: {e}", p.display()));
                if meta.len() <= 8 * 1024 * 1024 {
                    let data = fs::read(&p)
                        .unwrap_or_else(|e| panic!("{ctx}: read({}) failed: {e}", p.display()));
                    assert_eq!(
                        data.len() as u64,
                        meta.len(),
                        "{ctx}: read length mismatch for {}",
                        p.display()
                    );
                    read_count += 1;
                    if read_count >= max_files {
                        return read_count;
                    }
                }
            }
        }
    }
    read_count
}

fn linux_setxattr(path: &Path, name: &str, value: &[u8]) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).expect("path CString");
    let c_name = CString::new(name).expect("xattr name CString");
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            value.as_ptr().cast::<libc::c_void>(),
            value.len(),
            0,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn linux_getxattr(path: &Path, name: &str) -> std::io::Result<Vec<u8>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).expect("path CString");
    let c_name = CString::new(name).expect("xattr name CString");
    let len = unsafe { libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0) };
    if len < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = vec![0u8; len as usize];
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

fn linux_listxattr(path: &Path) -> std::io::Result<Vec<String>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).expect("path CString");
    let len = unsafe { libc::listxattr(c_path.as_ptr(), std::ptr::null_mut(), 0) };
    if len < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; len as usize];
    let n = unsafe {
        libc::listxattr(
            c_path.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    let names = buf
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    Ok(names)
}

fn linux_removexattr(path: &Path, name: &str) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).expect("path CString");
    let c_name = CString::new(name).expect("xattr name CString");
    let rc = unsafe { libc::removexattr(c_path.as_ptr(), c_name.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn linux_set_mtime(path: &Path, mtime_secs: i64) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).expect("path CString");
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: mtime_secs as libc::time_t,
            tv_nsec: 0,
        },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[test]
fn real_machine_full_feature_matrix_e2e() {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Barrier;

    let repo_root = find_repo_root();
    let test_disks_dir = repo_root.join(".tmp").join("test-disks");
    let apfs_plain_src = test_disks_dir.join("apfs_plain.img");
    let apfs_multivol_src = test_disks_dir.join("apfs_multivol.img");
    let hfs_plain_src = test_disks_dir.join("hfs_plain.img");
    let apfs_fv_src = test_disks_dir.join("apfs_fv.img");
    let fv_keyfile = test_disks_dir.join("fv.keyfile");

    let Some(user_cache) = find_user_cache_dir() else {
        skip_or_fail_matrix_prereq("~/.cache/anymacfs/boot.img missing");
        return;
    };
    if !Path::new("/dev/kvm").exists() {
        skip_or_fail_matrix_prereq("/dev/kvm missing");
        return;
    }
    if !Path::new("/dev/fuse").exists() {
        skip_or_fail_matrix_prereq("/dev/fuse missing");
        return;
    }
    if !apfs_plain_src.is_file() || !apfs_multivol_src.is_file() {
        skip_or_fail_matrix_prereq(&format!(
            "missing required fixtures in {} (need apfs_plain.img and apfs_multivol.img)",
            test_disks_dir.display()
        ));
        return;
    }

    let sandbox_root = repo_root
        .join(".tmp")
        .join(format!("autotest-full-matrix-{}", std::process::id()));
    let _ = fs::remove_dir_all(&sandbox_root);
    let cache_dir = sandbox_root.join("cache");
    let run_dir = sandbox_root.join("run");
    let mnt_dir = sandbox_root.join("mnt");
    let work_dir = sandbox_root.join("work");
    for d in [&cache_dir, &run_dir, &mnt_dir, &work_dir] {
        fs::create_dir_all(d).expect("create sandbox subdirs");
    }

    // CoW-clone user cache once so ~/.cache/anymacfs is never mutated.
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
                .args([
                    "-a",
                    "--reflink=auto",
                    src.to_str().unwrap(),
                    dst.to_str().unwrap(),
                ])
                .status()
                .expect("cp -a --reflink=auto cache entry");
            if !status.success() {
                if entry == "snapshots" {
                    // Older sudo/root runs may have left 0600 root-owned snapshot files in
                    // ~/.cache/anymacfs/snapshots. Remove partial copy and allow clean cold boot.
                    let _ = fs::remove_dir_all(&dst);
                    eprintln!(
                        "[matrix-e2e] warning: skipping unreadable snapshots dir {}; will cold-boot VM",
                        src.display()
                    );
                } else {
                    panic!("copy failed for {}", src.display());
                }
            }
        }
    }
    let runtime_src = user_cache.join("runtime");
    if runtime_src.exists() {
        std::os::unix::fs::symlink(&runtime_src, cache_dir.join("runtime"))
            .expect("symlink runtime dir");
    }

    // Copy apfs_plain.img into sandbox for RW VM mutations so original fixture is untouched.
    let vm_plain_img = work_dir.join("matrix_plain.img");
    let cp_status = Command::new("cp")
        .args([
            "--reflink=auto",
            apfs_plain_src.to_str().unwrap(),
            vm_plain_img.to_str().unwrap(),
        ])
        .status()
        .expect("cp --reflink=auto apfs_plain.img");
    assert!(
        cp_status.success(),
        "copy apfs_plain.img to sandbox failed"
    );

    let handle = NativeEngineHandle::start_with_options(NativeEngineOptions {
        cache_dir: Some(cache_dir),
        run_dir: Some(run_dir),
        mount_point: Some(mnt_dir),
        assets_dir: None,
        idle_timeout_secs: Some(0),
    })
    .expect("start isolated engine for full feature matrix");

    let (server_stream, client_stream) = UnixStream::pair().expect("socketpair");
    let server_thread = std::thread::spawn(move || serve_ipc_stream(handle, server_stream));
    let client = Arc::new(IpcEngineClient::from_stream(client_stream).expect("create ipc client"));
    let sb = E2eSandbox {
        root: sandbox_root,
        client: Some(client),
        server_thread: Some(server_thread),
    };

    // =========================================================================
    // 1. Native Read-Only Engine (`anymacfs-ro` + Linux FUSE)
    // =========================================================================

    // 1a. apfs_plain.img (native RO): directory read, lookup(".."), RO write rejection, unmount.
    let (st, m_np) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": apfs_plain_src.to_string_lossy(),
            "engine": "native",
            "read_only": true
        })),
    );
    assert_eq!(st, 202, "native RO mount apfs_plain.img failed: {m_np}");
    let np_id = m_np["mount_id"].as_str().expect("native plain mount_id").to_string();
    let np_state = sb.wait_mount_phase(&np_id, "mounted", Duration::from_secs(30));
    assert_eq!(
        np_state["engine"].as_str(),
        Some("native"),
        "expected engine=native for apfs_plain.img: {np_state}"
    );
    assert_eq!(
        np_state["read_only"], true,
        "expected read_only=true for native apfs_plain.img: {np_state}"
    );
    let np_mp = extract_first_vol_mp(&np_state);
    let _np_entries: Vec<_> = fs::read_dir(&np_mp)
        .unwrap_or_else(|e| panic!("native apfs_plain read_dir({}) failed: {e}", np_mp.display()))
        .collect::<Result<Vec<_>, _>>()
        .expect("collect native apfs_plain root entries");
    verify_tree_dotdot(&np_mp, 32, "native apfs_plain");
    read_sample_regular_files(&np_mp, 5, "native apfs_plain");
    assert_write_rejected(&np_mp, "native_ro_probe.txt", "native apfs_plain");

    let (ust, ubody) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "mount_id": np_id, "all": false, "force": false, "stop_vm": false })),
    );
    assert_eq!(ust, 200, "unmount native apfs_plain failed: {ubody}");

    // 1b. apfs_multivol.img (native RO): multi-volume subdirs, lookup(".."), content read, unmount.
    let (st, m_nmv) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": apfs_multivol_src.to_string_lossy(),
            "engine": "native",
            "read_only": true
        })),
    );
    assert_eq!(st, 202, "native RO mount apfs_multivol.img failed: {m_nmv}");
    let nmv_id = m_nmv["mount_id"].as_str().expect("native multivol mount_id").to_string();
    let nmv_state = sb.wait_mount_phase(&nmv_id, "mounted", Duration::from_secs(30));
    assert_eq!(nmv_state["engine"].as_str(), Some("native"));
    assert_eq!(nmv_state["read_only"], true);
    let nmv_vols = nmv_state["volumes"]
        .as_array()
        .expect("native apfs_multivol volumes array");
    assert!(
        nmv_vols.len() >= 2,
        "expected >=2 volumes in apfs_multivol.img, got: {nmv_state}"
    );
    let nmv_root = extract_mount_root(&nmv_state);
    let mut checked_vol_dirs = 0usize;
    for vol in nmv_vols {
        let vol_mp = PathBuf::from(
            vol["mount_point"]
                .as_str()
                .unwrap_or_else(|| panic!("missing mount_point in multivol entry: {vol}")),
        );
        assert!(
            vol_mp.is_dir(),
            "expected multivol volume directory {} to exist",
            vol_mp.display()
        );
        let _entries: Vec<_> = fs::read_dir(&vol_mp)
            .unwrap_or_else(|e| panic!("read_dir({}) failed: {e}", vol_mp.display()))
            .collect::<Result<Vec<_>, _>>()
            .expect("collect multivol entries");
        if vol_mp != nmv_root {
            verify_parent_dotdot(&vol_mp, &nmv_root, "native apfs_multivol volume subdir");
            checked_vol_dirs += 1;
        }
        verify_tree_dotdot(&vol_mp, 16, "native apfs_multivol inner");
        read_sample_regular_files(&vol_mp, 5, "native apfs_multivol");
        assert_write_rejected(&vol_mp, "multivol_ro_probe.txt", "native apfs_multivol");
    }
    assert!(
        checked_vol_dirs >= 2,
        "expected >=2 distinct multi-volume subdirs verified under {}",
        nmv_root.display()
    );
    let (ust, ubody) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "mount_id": nmv_id, "all": false, "force": false, "stop_vm": false })),
    );
    assert_eq!(ust, 200, "unmount native apfs_multivol failed: {ubody}");

    // 1c. Optional hfs_plain.img (native RO): directory readable, RO write rejection, unmount.
    if hfs_plain_src.is_file() {
        let (st, m_nhfs) = sb.req_json(
            "POST",
            "/api/v1/mount",
            Some(json!({
                "target": hfs_plain_src.to_string_lossy(),
                "engine": "native",
                "read_only": true
            })),
        );
        assert_eq!(st, 202, "native RO mount hfs_plain.img failed: {m_nhfs}");
        let nhfs_id = m_nhfs["mount_id"].as_str().expect("native hfs mount_id").to_string();
        let nhfs_state = sb.wait_mount_phase(&nhfs_id, "mounted", Duration::from_secs(30));
        assert_eq!(nhfs_state["engine"].as_str(), Some("native"));
        assert_eq!(nhfs_state["read_only"], true);
        let nhfs_mp = extract_first_vol_mp(&nhfs_state);
        let _hfs_entries: Vec<_> = fs::read_dir(&nhfs_mp)
            .unwrap_or_else(|e| panic!("native HFS+ read_dir({}) failed: {e}", nhfs_mp.display()))
            .collect::<Result<Vec<_>, _>>()
            .expect("collect native HFS+ root entries");
        verify_tree_dotdot(&nhfs_mp, 16, "native hfs_plain");
        read_sample_regular_files(&nhfs_mp, 5, "native hfs_plain");
        assert_write_rejected(&nhfs_mp, "hfs_ro_probe.txt", "native hfs_plain");

        let (ust, ubody) = sb.req_json(
            "POST",
            "/api/v1/unmount",
            Some(json!({ "mount_id": nhfs_id, "all": false, "force": false, "stop_vm": false })),
        );
        assert_eq!(ust, 200, "unmount native hfs_plain failed: {ubody}");
    }

    // 1d. Optional apfs_fv.img + fv.keyfile (native RO): locked -> bad passphrase -> good passphrase -> mounted.
    if apfs_fv_src.is_file() && fv_keyfile.is_file() {
        let fv_pass = fs::read_to_string(&fv_keyfile)
            .expect("read test-disks/fv.keyfile")
            .trim()
            .to_string();
        let (st, m_nfv) = sb.req_json(
            "POST",
            "/api/v1/mount",
            Some(json!({
                "target": apfs_fv_src.to_string_lossy(),
                "engine": "native",
                "read_only": true
            })),
        );
        assert_eq!(st, 202, "native RO mount apfs_fv.img failed: {m_nfv}");
        let nfv_id = m_nfv["mount_id"].as_str().expect("native fv mount_id").to_string();
        let nfv_locked = sb.wait_mount_phase(&nfv_id, "locked", Duration::from_secs(30));
        let locked_dev = nfv_locked["locked_devices"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("expected locked device for native apfs_fv: {nfv_locked}"))
            .to_string();

        let (bad_st, bad_body) = sb.req_json(
            "POST",
            "/api/v1/unlock",
            Some(json!({
                "mount_id": nfv_id,
                "device": locked_dev,
                "passphrase": "wrong-native-ro-passphrase"
            })),
        );
        assert_ne!(bad_st, 200, "wrong passphrase must not return 200: {bad_body}");
        assert_eq!(
            bad_st, 401,
            "expected 401 for wrong native RO FileVault passphrase: {bad_body}"
        );

        let (ok_st, ok_body) = sb.req_json(
            "POST",
            "/api/v1/unlock",
            Some(json!({
                "mount_id": nfv_id,
                "device": locked_dev,
                "passphrase": fv_pass
            })),
        );
        assert_eq!(ok_st, 200, "valid native RO FileVault unlock failed: {ok_body}");
        assert_eq!(ok_body["unlocked"], true);

        let nfv_state = sb.wait_mount_phase(&nfv_id, "mounted", Duration::from_secs(30));
        assert_eq!(nfv_state["engine"].as_str(), Some("native"));
        assert_eq!(nfv_state["read_only"], true);
        let nfv_mp = extract_first_vol_mp(&nfv_state);
        let _fv_entries: Vec<_> = fs::read_dir(&nfv_mp)
            .unwrap_or_else(|e| panic!("native FV read_dir({}) failed: {e}", nfv_mp.display()))
            .collect::<Result<Vec<_>, _>>()
            .expect("collect native FV root entries");
        read_sample_regular_files(&nfv_mp, 5, "native apfs_fv");
        assert_write_rejected(&nfv_mp, "fv_ro_probe.txt", "native apfs_fv");

        let (ust, ubody) = sb.req_json(
            "POST",
            "/api/v1/unmount",
            Some(json!({ "mount_id": nfv_id, "all": false, "force": false, "stop_vm": false })),
        );
        assert_eq!(ust, 200, "unmount native apfs_fv failed: {ubody}");
    }

    // Confirm pure-Rust native RO tests never booted QEMU.
    let (st, pre_vm_status) = sb.req_json("GET", "/api/v1/status", None);
    assert_eq!(st, 200);
    assert_eq!(
        pre_vm_status["resources"]["vm_running"], false,
        "native RO suite must not boot shared VM: {pre_vm_status}"
    );

    // =========================================================================
    // 2. VM Read/Write Engine (`QEMU + KVM + FUSE3`) Full Feature Matrix
    // =========================================================================

    let (st, m_vm) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": vm_plain_img.to_string_lossy(),
            "engine": "vm",
            "read_only": false,
            "fast_boot": true
        })),
    );
    assert_eq!(st, 202, "VM RW mount matrix_plain.img failed: {m_vm}");
    let vm_mid = m_vm["mount_id"].as_str().expect("vm mount_id").to_string();
    let vm_state = sb.wait_mount_phase(&vm_mid, "mounted", Duration::from_secs(180));
    assert_eq!(vm_state["read_only"], false, "expected RW mount: {vm_state}");
    let vol_mp = extract_first_vol_mp(&vm_state);
    let vol_dev = vm_state["volumes"][0]["dev"]
        .as_str()
        .unwrap_or_else(|| panic!("missing volumes[0].dev in VM mount state: {vm_state}"))
        .to_string();

    let suite_dir = vol_mp.join("matrix_suite");
    fs::create_dir_all(&suite_dir).expect("mkdir matrix_suite");

    // 2a. Basic I/O, nested dirs, Unicode filename, 8 MiB random write + SHA-256, truncate/append.
    let deep_dir = suite_dir.join("parent_nav").join("level1").join("level2");
    fs::create_dir_all(&deep_dir).expect("mkdir nested parent_nav/level1/level2");
    let deep_file = deep_dir.join("deep.txt");
    let deep_payload = b"nested-directory-dotdot-verification-payload\n";
    fs::write(&deep_file, deep_payload).expect("write deep.txt");
    verify_parent_dotdot(&deep_dir, &suite_dir.join("parent_nav").join("level1"), "vm deep level2");
    verify_parent_dotdot(
        &suite_dir.join("parent_nav").join("level1"),
        &suite_dir.join("parent_nav"),
        "vm deep level1",
    );

    let small_file = suite_dir.join("small.txt");
    fs::write(&small_file, b"hello-anymacfs-matrix").expect("write small.txt");
    assert_eq!(fs::read(&small_file).expect("read small.txt"), b"hello-anymacfs-matrix");

    let unicode_name = "中文文件_测试_αβγ.txt";
    let unicode_file = suite_dir.join(unicode_name);
    let unicode_payload = "你好世界 — AnyMacFS Unicode E2E 校验内容\n";
    fs::write(&unicode_file, unicode_payload.as_bytes()).expect("write unicode file");
    let dir_names: Vec<String> = fs::read_dir(&suite_dir)
        .expect("read_dir matrix_suite")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    assert!(
        dir_names.iter().any(|n| n == unicode_name),
        "unicode filename {unicode_name} missing from readdir: {dir_names:?}"
    );
    assert_eq!(
        fs::read_to_string(&unicode_file).expect("read unicode file"),
        unicode_payload
    );

    // Deterministic high-entropy 8 MiB buffer (xorshift64*).
    let mut big_buf = vec![0u8; 8 * 1024 * 1024];
    let mut rng_state: u64 = 0x9E37_79B9_7F4A_7C15;
    for chunk in big_buf.chunks_exact_mut(8) {
        rng_state ^= rng_state >> 12;
        rng_state ^= rng_state << 25;
        rng_state ^= rng_state >> 27;
        let v = rng_state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        chunk.copy_from_slice(&v.to_le_bytes());
    }
    let big_sha = sha256_bytes(&big_buf);
    let big_file = suite_dir.join("big_8m.bin");
    fs::write(&big_file, &big_buf).expect("write 8 MiB file");
    assert_eq!(
        sha256_file(&big_file),
        big_sha,
        "8 MiB file SHA-256 mismatch after write"
    );

    // Truncate to 123,456 bytes then append 4,096 bytes and verify metadata + readdir size + SHA-256.
    let trunc_len = 123_456usize;
    {
        let f = fs::OpenOptions::new()
            .write(true)
            .open(&big_file)
            .expect("open big_8m.bin for truncate");
        f.set_len(trunc_len as u64).expect("truncate big_8m.bin");
    }
    assert_eq!(
        fs::metadata(&big_file).expect("stat after truncate").len(),
        trunc_len as u64,
        "file size mismatch immediately after truncate"
    );
    let append_bytes: Vec<u8> = (0..4096u32).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
    {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&big_file)
            .expect("open big_8m.bin for append");
        f.write_all(&append_bytes).expect("append 4096 bytes");
        f.flush().expect("flush append");
    }
    let expected_final_len = (trunc_len + append_bytes.len()) as u64;
    let mut expected_final_bytes = big_buf[..trunc_len].to_vec();
    expected_final_bytes.extend_from_slice(&append_bytes);
    let expected_final_sha = sha256_bytes(&expected_final_bytes);

    assert_eq!(
        fs::metadata(&big_file).expect("stat after append").len(),
        expected_final_len,
        "stat size mismatch after truncate+append"
    );
    let readdir_big_len = fs::read_dir(&suite_dir)
        .expect("read_dir after truncate+append")
        .filter_map(Result::ok)
        .find(|e| e.file_name() == "big_8m.bin")
        .expect("big_8m.bin present in readdir")
        .metadata()
        .expect("readdir entry metadata")
        .len();
    assert_eq!(
        readdir_big_len, expected_final_len,
        "readdir entry size mismatch after truncate+append"
    );
    assert_eq!(
        sha256_file(&big_file),
        expected_final_sha,
        "SHA-256 mismatch after truncate+append"
    );

    // 2b. Same-inode hardlink `rename(a, b)` POSIX no-op regression.
    let hl_src = suite_dir.join("hl_src.txt");
    let hl_dst = suite_dir.join("hl_dst.txt");
    let hl_payload = b"same-inode-hardlink-rename-posix-noop-check\n";
    fs::write(&hl_src, hl_payload).expect("write hl_src.txt");
    fs::hard_link(&hl_src, &hl_dst).expect("hard_link hl_src -> hl_dst");

    let src_meta_before = fs::metadata(&hl_src).expect("stat hl_src before rename");
    let dst_meta_before = fs::metadata(&hl_dst).expect("stat hl_dst before rename");
    assert_eq!(
        src_meta_before.ino(),
        dst_meta_before.ino(),
        "hardlinks must share identical inode"
    );
    assert_eq!(
        src_meta_before.nlink(),
        2,
        "expected nlink==2 on hl_src before rename"
    );
    assert_eq!(
        dst_meta_before.nlink(),
        2,
        "expected nlink==2 on hl_dst before rename"
    );

    fs::rename(&hl_src, &hl_dst).expect("rename(hl_src, hl_dst) on same inode must succeed");

    assert!(
        hl_src.exists(),
        "POSIX regression: hl_src disappeared after same-inode rename(hl_src, hl_dst)"
    );
    assert!(
        hl_dst.exists(),
        "POSIX regression: hl_dst disappeared after same-inode rename(hl_src, hl_dst)"
    );
    let src_meta_after = fs::metadata(&hl_src).expect("stat hl_src after rename");
    let dst_meta_after = fs::metadata(&hl_dst).expect("stat hl_dst after rename");
    assert_eq!(
        src_meta_after.ino(),
        dst_meta_after.ino(),
        "hardlink inodes diverged after rename"
    );
    assert_eq!(
        src_meta_after.ino(),
        src_meta_before.ino(),
        "inode changed after same-inode rename"
    );
    assert_eq!(
        src_meta_after.nlink(),
        2,
        "expected nlink==2 preserved after same-inode rename"
    );
    assert_eq!(
        fs::read(&hl_src).expect("read hl_src after rename"),
        hl_payload
    );
    assert_eq!(
        fs::read(&hl_dst).expect("read hl_dst after rename"),
        hl_payload
    );

    // 2c. Symlink semantics: file symlink, directory symlink, dangling symlink.
    let sym_target = suite_dir.join("sym_target.txt");
    fs::write(&sym_target, b"symlink-target-body").expect("write sym_target.txt");
    let sym_file = suite_dir.join("sym_to_file");
    std::os::unix::fs::symlink("sym_target.txt", &sym_file).expect("create file symlink");
    assert_eq!(
        fs::read_link(&sym_file).expect("read_link file symlink"),
        Path::new("sym_target.txt")
    );
    assert_eq!(
        fs::read(&sym_file).expect("read through file symlink"),
        b"symlink-target-body"
    );

    let sym_dir_real = suite_dir.join("sym_dir_real");
    fs::create_dir(&sym_dir_real).expect("mkdir sym_dir_real");
    fs::write(sym_dir_real.join("inside.txt"), b"inside-dir-symlink").expect("write inside.txt");
    let sym_dir_link = suite_dir.join("sym_to_dir");
    std::os::unix::fs::symlink("sym_dir_real", &sym_dir_link).expect("create dir symlink");
    let sym_dir_entries: Vec<String> = fs::read_dir(&sym_dir_link)
        .expect("read_dir through directory symlink")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    assert!(
        sym_dir_entries.iter().any(|n| n == "inside.txt"),
        "expected inside.txt via directory symlink, got: {sym_dir_entries:?}"
    );
    assert_eq!(
        fs::read(sym_dir_link.join("inside.txt")).expect("read file via dir symlink"),
        b"inside-dir-symlink"
    );

    let sym_dangling = suite_dir.join("sym_dangling");
    std::os::unix::fs::symlink("does/not/exist/target", &sym_dangling)
        .expect("create dangling symlink");
    assert!(
        fs::symlink_metadata(&sym_dangling)
            .expect("lstat dangling symlink")
            .file_type()
            .is_symlink(),
        "dangling symlink lstat must report symlink"
    );
    assert!(
        !sym_dangling.exists(),
        "dangling symlink target must not exist"
    );
    assert_eq!(
        fs::read_link(&sym_dangling).expect("read_link dangling symlink"),
        Path::new("does/not/exist/target")
    );

    // 2d. xattr (`user.anymacfs.test`), chmod permissions, and historical mtime preservation.
    let meta_probe = suite_dir.join("meta_probe.txt");
    fs::write(&meta_probe, b"xattr-chmod-mtime-probe").expect("write meta_probe.txt");

    let xattr_key = "user.anymacfs.test";
    let xattr_val = b"anymacfs-xattr-roundtrip-value-42";
    linux_setxattr(&meta_probe, xattr_key, xattr_val)
        .unwrap_or_else(|e| panic!("setxattr {xattr_key} failed: {e}"));
    let got_xattr = linux_getxattr(&meta_probe, xattr_key)
        .unwrap_or_else(|e| panic!("getxattr {xattr_key} failed: {e}"));
    assert_eq!(got_xattr, xattr_val, "getxattr value mismatch");

    let listed_xattrs = linux_listxattr(&meta_probe)
        .unwrap_or_else(|e| panic!("listxattr failed: {e}"));
    assert!(
        listed_xattrs.iter().any(|n| n == xattr_key),
        "listxattr missing {xattr_key}: {listed_xattrs:?}"
    );

    linux_removexattr(&meta_probe, xattr_key)
        .unwrap_or_else(|e| panic!("removexattr {xattr_key} failed: {e}"));
    let after_rm = linux_getxattr(&meta_probe, xattr_key);
    assert!(
        after_rm.is_err(),
        "getxattr after removexattr must fail, got: {after_rm:?}"
    );
    let listed_after_rm = linux_listxattr(&meta_probe).expect("listxattr after remove");
    assert!(
        !listed_after_rm.iter().any(|n| n == xattr_key),
        "removed xattr {xattr_key} still present in listxattr: {listed_after_rm:?}"
    );

    fs::set_permissions(&meta_probe, fs::Permissions::from_mode(0o750))
        .expect("chmod 0750 meta_probe.txt");
    assert_eq!(
        fs::metadata(&meta_probe).expect("stat after chmod 0750").mode() & 0o777,
        0o750,
        "chmod 0750 mode not preserved"
    );
    fs::set_permissions(&meta_probe, fs::Permissions::from_mode(0o640))
        .expect("chmod 0640 meta_probe.txt");
    assert_eq!(
        fs::metadata(&meta_probe).expect("stat after chmod 0640").mode() & 0o777,
        0o640,
        "chmod 0640 mode not preserved"
    );

    let historical_mtime: i64 = 1_600_000_000; // 2020-09-13T12:26:40Z
    linux_set_mtime(&meta_probe, historical_mtime)
        .unwrap_or_else(|e| panic!("utimensat historical mtime failed: {e}"));
    assert_eq!(
        fs::metadata(&meta_probe).expect("stat after utimensat").mtime(),
        historical_mtime,
        "historical mtime not preserved"
    );

    // 2e. Concurrent multi-threaded create/write/verify/delete stress test (4 threads x 20 files).
    let conc_dir = suite_dir.join("conc_stress");
    fs::create_dir(&conc_dir).expect("mkdir conc_stress");
    let mut workers = Vec::new();
    for tid in 0..4usize {
        let dir = conc_dir.clone();
        workers.push(std::thread::spawn(move || {
            for idx in 0..20usize {
                let p = dir.join(format!("t{tid}_f{idx:02}.dat"));
                let payload = format!("thread={tid};file={idx};payload=").repeat(128);
                fs::write(&p, payload.as_bytes()).unwrap_or_else(|e| {
                    panic!("concurrent write failed for {}: {e}", p.display())
                });
                let read_back = fs::read(&p).unwrap_or_else(|e| {
                    panic!("concurrent read failed for {}: {e}", p.display())
                });
                assert_eq!(
                    read_back,
                    payload.as_bytes(),
                    "concurrent data corruption on {}",
                    p.display()
                );
                fs::remove_file(&p).unwrap_or_else(|e| {
                    panic!("concurrent remove failed for {}: {e}", p.display())
                });
            }
        }));
    }
    for w in workers {
        w.join().expect("concurrent worker thread panicked");
    }
    let remaining_conc: Vec<_> = fs::read_dir(&conc_dir)
        .expect("read_dir conc_stress after completion")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect conc_stress remaining entries");
    assert!(
        remaining_conc.is_empty(),
        "expected conc_stress directory empty after 80 file cycles, found {} entries",
        remaining_conc.len()
    );

    // 2f. APFS Snapshot full pipeline + RO-return preservation regression.
    let snap_name = "matrix-snap-v1";
    let snap_probe = suite_dir.join("snap_probe.txt");
    fs::write(&snap_probe, b"v1-before-snap").expect("write snap_probe v1");

    let (st, snap_c) = sb.req_json(
        "POST",
        "/api/v1/snapshots/create",
        Some(json!({ "device": vol_dev, "snapshot_name": snap_name })),
    );
    assert_eq!(st, 200, "POST /api/v1/snapshots/create failed: {snap_c}");
    assert_eq!(snap_c["created"], true, "snapshot not created: {snap_c}");

    fs::write(&snap_probe, b"v2-after-snap").expect("overwrite snap_probe v2");

    let (st, snap_list) = sb.req_json(
        "GET",
        &format!("/api/v1/snapshots?device={}", percent_encode(&vol_dev)),
        None,
    );
    assert_eq!(st, 200, "GET /api/v1/snapshots failed: {snap_list}");
    let listed_snaps = snap_list["snapshots"]
        .as_array()
        .unwrap_or_else(|| panic!("missing snapshots array in {snap_list}"));
    assert!(
        listed_snaps.iter().any(|s| s["name"].as_str() == Some(snap_name)),
        "expected snapshot '{snap_name}' in list: {snap_list}"
    );

    // Mount snapshot (must be RO and return v1-before-snap).
    let (st, sm_resp) = sb.req_json(
        "POST",
        "/api/v1/snapshots/mount",
        Some(json!({ "device": vol_dev, "snapshot_name": snap_name })),
    );
    assert_eq!(st, 202, "mount snapshot '{snap_name}' failed: {sm_resp}");
    let snap_mid = sm_resp["mount_id"].as_str().expect("snapshot mount_id").to_string();
    let snap_state = sb.wait_mount_phase(&snap_mid, "mounted", Duration::from_secs(90));
    assert_eq!(snap_state["read_only"], true, "snapshot mount must be RO: {snap_state}");
    assert_eq!(
        snap_state["active_snapshot"].as_str(),
        Some(snap_name),
        "active_snapshot mismatch: {snap_state}"
    );
    let snap_mp = extract_first_vol_mp(&snap_state);
    assert_eq!(
        fs::read_to_string(snap_mp.join("matrix_suite/snap_probe.txt"))
            .expect("read snap_probe from snapshot"),
        "v1-before-snap"
    );
    assert_write_rejected(&snap_mp, "snap_ro_probe.txt", "VM APFS snapshot mount");

    // Switch back to live RW volume (`snapshot_name: null`).
    let snap_dev = snap_state["volumes"][0]["dev"]
        .as_str()
        .expect("snapshot volumes[0].dev")
        .to_string();
    let (st, live_resp) = sb.req_json(
        "POST",
        "/api/v1/snapshots/mount",
        Some(json!({ "device": snap_dev, "snapshot_name": Value::Null })),
    );
    assert_eq!(st, 202, "switch back to live RW volume failed: {live_resp}");
    let live_mid = live_resp["mount_id"].as_str().expect("live mount_id").to_string();
    let live_state = sb.wait_mount_phase(&live_mid, "mounted", Duration::from_secs(90));
    assert_eq!(
        live_state["read_only"], false,
        "live return from RW session must restore read_only=false: {live_state}"
    );
    assert!(
        live_state["active_snapshot"].is_null(),
        "active_snapshot must be null on live volume: {live_state}"
    );
    let live_mp = extract_first_vol_mp(&live_state);
    assert_eq!(
        fs::read_to_string(live_mp.join("matrix_suite/snap_probe.txt"))
            .expect("read snap_probe on live RW"),
        "v2-after-snap"
    );
    let after_snap_file = live_mp.join("matrix_suite/after_snap_rw.txt");
    fs::write(&after_snap_file, b"writable-again-after-snapshot")
        .expect("volume must be writable after switching back from snapshot");

    // Regression: unmount, remount with `read_only: true, engine: "vm"`, mount snapshot,
    // then switch back to live (`snapshot_name: null`) -> MUST preserve `read_only == true`!
    let (ust, ubody) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "mount_id": live_mid, "all": false, "force": false, "stop_vm": false })),
    );
    assert_eq!(ust, 200, "unmount before RO snapshot-return regression failed: {ubody}");

    let (st, ro_remount) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": vm_plain_img.to_string_lossy(),
            "engine": "vm",
            "read_only": true,
            "fast_boot": true
        })),
    );
    assert_eq!(st, 202, "RO VM remount failed: {ro_remount}");
    let ro_mid = ro_remount["mount_id"].as_str().expect("ro_mid").to_string();
    let ro_state = sb.wait_mount_phase(&ro_mid, "mounted", Duration::from_secs(90));
    assert_eq!(ro_state["read_only"], true, "expected RO VM mount: {ro_state}");
    let ro_dev = ro_state["volumes"][0]["dev"]
        .as_str()
        .expect("ro_state volumes[0].dev")
        .to_string();

    let (st, ro_snap_resp) = sb.req_json(
        "POST",
        "/api/v1/snapshots/mount",
        Some(json!({ "device": ro_dev, "snapshot_name": snap_name })),
    );
    assert_eq!(st, 202, "RO session -> snapshot mount failed: {ro_snap_resp}");
    let ro_snap_mid = ro_snap_resp["mount_id"].as_str().expect("ro_snap_mid").to_string();
    let ro_snap_state = sb.wait_mount_phase(&ro_snap_mid, "mounted", Duration::from_secs(90));
    let ro_snap_mp = extract_first_vol_mp(&ro_snap_state);
    assert_eq!(
        fs::read_to_string(ro_snap_mp.join("matrix_suite/snap_probe.txt"))
            .expect("read snap_probe from RO->snapshot"),
        "v1-before-snap"
    );
    let ro_snap_dev = ro_snap_state["volumes"][0]["dev"]
        .as_str()
        .expect("ro_snap_state volumes[0].dev")
        .to_string();

    let (st, ro_back_resp) = sb.req_json(
        "POST",
        "/api/v1/snapshots/mount",
        Some(json!({ "device": ro_snap_dev, "snapshot_name": Value::Null })),
    );
    assert_eq!(st, 202, "RO session snapshot -> live return failed: {ro_back_resp}");
    let ro_back_mid = ro_back_resp["mount_id"].as_str().expect("ro_back_mid").to_string();
    let ro_back_state = sb.wait_mount_phase(&ro_back_mid, "mounted", Duration::from_secs(90));
    assert_eq!(
        ro_back_state["read_only"], true,
        "regression: switching from snapshot back to live upgraded originally RO session to RW: {ro_back_state}"
    );
    assert!(
        ro_back_state["active_snapshot"].is_null(),
        "active_snapshot should be null after returning to live RO volume: {ro_back_state}"
    );
    let ro_back_mp = extract_first_vol_mp(&ro_back_state);
    assert_eq!(
        fs::read_to_string(ro_back_mp.join("matrix_suite/snap_probe.txt"))
            .expect("read live v2 from RO return"),
        "v2-after-snap"
    );
    assert_write_rejected(
        &ro_back_mp,
        "ro_return_should_fail.txt",
        "RO session returned from snapshot to live volume",
    );

    // 2g. Multi-disk hotplug on shared VM + resource monitoring + API contract checks.
    let (st, hp_mv) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": apfs_multivol_src.to_string_lossy(),
            "engine": "vm",
            "read_only": true,
            "fast_boot": true
        })),
    );
    assert_eq!(st, 202, "hotplug apfs_multivol.img (VM RO) failed: {hp_mv}");
    let hp_mv_id = hp_mv["mount_id"].as_str().expect("hp_mv_id").to_string();
    let hp_mv_state = sb.wait_mount_phase(&hp_mv_id, "mounted", Duration::from_secs(90));
    assert!(
        hp_mv_state["volumes"].as_array().is_some_and(|a| a.len() >= 2),
        "expected >=2 volumes on hotplugged apfs_multivol.img: {hp_mv_state}"
    );

    let mut expected_online_count = 2usize;
    let mut has_vm_hfs = false;
    if hfs_plain_src.is_file() {
        let (st, hp_hfs) = sb.req_json(
            "POST",
            "/api/v1/mount",
            Some(json!({
                "target": hfs_plain_src.to_string_lossy(),
                "engine": "vm",
                "read_only": true,
                "fast_boot": true
            })),
        );
        assert_eq!(st, 202, "hotplug hfs_plain.img (VM RO) failed: {hp_hfs}");
        let hp_hfs_id = hp_hfs["mount_id"].as_str().expect("hp_hfs_id").to_string();
        let hp_hfs_state = sb.wait_mount_phase(&hp_hfs_id, "mounted", Duration::from_secs(90));
        let hp_hfs_mp = extract_first_vol_mp(&hp_hfs_state);
        assert!(
            fs::read_dir(&hp_hfs_mp).is_ok(),
            "hotplugged HFS+ mount point {} should be readable",
            hp_hfs_mp.display()
        );
        expected_online_count += 1;
        has_vm_hfs = true;
    }

    // Resource sampler has a 400ms minimum interval; poll briefly if memory sample is still warming.
    let mut status_json = Value::Null;
    for _ in 0..5 {
        let (st, s) = sb.req_json("GET", "/api/v1/status", None);
        assert_eq!(st, 200, "GET /api/v1/status failed: {s}");
        status_json = s;
        if status_json["resources"]["vm_running"] == true
            && status_json["resources"]["memory_rss_bytes"]
                .as_u64()
                .unwrap_or(0)
                > 0
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(450));
    }
    let online_mounts = status_json["mounts"]
        .as_array()
        .expect("status mounts array");
    assert_eq!(
        online_mounts.len(),
        expected_online_count,
        "expected {expected_online_count} concurrent mounted disks on shared VM: {status_json}"
    );
    assert!(
        online_mounts.iter().all(|m| m["phase"].as_str() == Some("mounted")),
        "all hotplugged mounts must be in mounted phase: {status_json}"
    );
    assert_eq!(
        status_json["resources"]["vm_running"], true,
        "expected resources.vm_running == true while VM is active: {status_json}"
    );
    assert!(
        status_json["resources"]["memory_rss_bytes"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "expected resources.memory_rss_bytes > 0: {status_json}"
    );

    // API contract checks: usage, logs, mount/busy, settings/idle GET+POST.
    let (st, usage) = sb.req_json("GET", "/api/v1/usage", None);
    assert_eq!(st, 200, "GET /api/v1/usage failed: {usage}");
    assert!(
        usage["mount_point"].as_str().is_some_and(|s| !s.is_empty()),
        "usage.mount_point missing: {usage}"
    );
    assert!(
        usage["commands"].as_array().is_some_and(|a| !a.is_empty()),
        "usage.commands missing or empty: {usage}"
    );

    let (st, logs) = sb.req_json("GET", "/api/v1/logs?tail=50", None);
    assert_eq!(st, 200, "GET /api/v1/logs?tail=50 failed: {logs}");
    assert!(
        logs["lines"].as_array().is_some_and(|a| !a.is_empty()),
        "logs.lines missing or empty: {logs}"
    );

    let (st, busy) = sb.req_json("GET", "/api/v1/mount/busy", None);
    assert_eq!(st, 200, "GET /api/v1/mount/busy failed: {busy}");
    assert_eq!(busy["ok"], true, "mount/busy ok!=true: {busy}");
    assert!(busy["busy"].is_boolean(), "mount/busy.busy must be bool: {busy}");
    assert!(
        busy["busy_processes"].is_array(),
        "mount/busy.busy_processes must be array: {busy}"
    );

    let (st, idle_get) = sb.req_json("GET", "/api/v1/settings/idle", None);
    assert_eq!(st, 200, "GET /api/v1/settings/idle failed: {idle_get}");
    assert_eq!(idle_get["ok"], true);
    assert!(
        idle_get["idle_timeout_secs"].is_u64(),
        "settings/idle missing idle_timeout_secs: {idle_get}"
    );

    let (st, idle_set) = sb.req_json(
        "POST",
        "/api/v1/settings/idle",
        Some(json!({ "idle_timeout_secs": 300 })),
    );
    assert_eq!(st, 200, "POST /api/v1/settings/idle(300) failed: {idle_set}");
    assert_eq!(idle_set["idle_timeout_secs"], 300);

    let (st, idle_verify) = sb.req_json("GET", "/api/v1/settings/idle", None);
    assert_eq!(st, 200);
    assert_eq!(
        idle_verify["idle_timeout_secs"], 300,
        "updated idle_timeout_secs not reflected: {idle_verify}"
    );

    let (st, idle_reset) = sb.req_json(
        "POST",
        "/api/v1/settings/idle",
        Some(json!({ "idle_timeout_secs": 0 })),
    );
    assert_eq!(st, 200, "reset idle_timeout_secs to 0 failed: {idle_reset}");

    // 2h. Idle sleep + concurrent `/api/v1/wake` re-entrancy guard regression.
    let (sleep_st, sleep_body) = sb.req_json("POST", "/api/v1/idle/sleep", Some(json!({})));
    assert_eq!(sleep_st, 200, "POST /api/v1/idle/sleep failed: {sleep_body}");
    let (st, slept_status) = sb.req_json("GET", "/api/v1/status", None);
    assert_eq!(st, 200);
    assert_eq!(
        slept_status["auto_slept"], true,
        "expected auto_slept == true after idle/sleep: {slept_status}"
    );
    assert!(
        slept_status["mounts"]
            .as_array()
            .is_some_and(|a| a.is_empty()),
        "expected all mounts unmounted after idle/sleep: {slept_status}"
    );

    // Fire two concurrent POST /api/v1/wake calls via shared IpcEngineClient.
    let barrier = Arc::new(Barrier::new(2));
    let mut wake_handles = Vec::new();
    for _ in 0..2 {
        let c = Arc::clone(sb.client());
        let b = Arc::clone(&barrier);
        wake_handles.push(std::thread::spawn(move || {
            b.wait();
            let rep = c
                .call_sync(InProcessRequest {
                    method: "POST".into(),
                    path_and_query: "/api/v1/wake".into(),
                    body: b"{}".to_vec(),
                })
                .expect("concurrent POST /api/v1/wake IPC call");
            let body_str = String::from_utf8_lossy(&rep.body).into_owned();
            (rep.status, body_str)
        }));
    }
    let wake_results: Vec<(u16, String)> = wake_handles
        .into_iter()
        .map(|h| h.join().expect("wake thread joined"))
        .collect();
    let mut wake_statuses: Vec<u16> = wake_results.iter().map(|(s, _)| *s).collect();
    wake_statuses.sort_unstable();
    assert_eq!(
        wake_statuses.len(),
        2,
        "expected 2 wake responses: {wake_results:?}"
    );
    assert!(
        matches!(wake_statuses[0], 200 | 202) && wake_statuses[1] == 409,
        "concurrent wake regression: expected exactly one 200/202 and one 409 conflict, got: {wake_results:?}"
    );

    // Wait for all previously mounted targets to return to `mounted` phase cleanly.
    let woke_plain = sb.wait_target_phase("matrix_plain.img", &["mounted"], Duration::from_secs(120));
    let _woke_mv = sb.wait_target_phase("apfs_multivol.img", &["mounted"], Duration::from_secs(120));
    if has_vm_hfs {
        let _woke_hfs = sb.wait_target_phase("hfs_plain.img", &["mounted"], Duration::from_secs(120));
    }

    // Verify data persisted across snapshot switches, remounts, idle sleep, and wake.
    let woke_mp = extract_first_vol_mp(&woke_plain);
    assert_eq!(
        fs::read_to_string(woke_mp.join("matrix_suite/snap_probe.txt"))
            .expect("read persisted snap_probe.txt after wake"),
        "v2-after-snap"
    );
    assert_eq!(
        fs::read_to_string(woke_mp.join("matrix_suite/after_snap_rw.txt"))
            .expect("read persisted after_snap_rw.txt after wake"),
        "writable-again-after-snapshot"
    );
    assert_eq!(
        fs::read_to_string(woke_mp.join("matrix_suite").join(unicode_name))
            .expect("read persisted unicode file after wake"),
        unicode_payload
    );
    assert_eq!(
        fs::read(woke_mp.join("matrix_suite/hl_src.txt"))
            .expect("read persisted hl_src.txt after wake"),
        hl_payload
    );
    assert_eq!(
        fs::read(woke_mp.join("matrix_suite/hl_dst.txt"))
            .expect("read persisted hl_dst.txt after wake"),
        hl_payload
    );
    assert_eq!(
        sha256_file(&woke_mp.join("matrix_suite/big_8m.bin")),
        expected_final_sha,
        "persisted big_8m.bin SHA-256 mismatch after wake"
    );
    assert_eq!(
        fs::read(woke_mp.join("matrix_suite/parent_nav/level1/level2/deep.txt"))
            .expect("read persisted deep.txt after wake"),
        deep_payload
    );

    // Final clean unmount + stop VM.
    let (ej_st, ej_body) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "all": true, "force": false, "stop_vm": true })),
    );
    assert_eq!(ej_st, 200, "final unmount + stop_vm failed: {ej_body}");

    // Deterministic multi-level `lookup("..")` check on the native RO engine using the nested
    // directory tree (`matrix_suite/parent_nav/level1/level2`) just written by macOS.
    let (st, m_dotdot) = sb.req_json(
        "POST",
        "/api/v1/mount",
        Some(json!({
            "target": vm_plain_img.to_string_lossy(),
            "engine": "native",
            "read_only": true
        })),
    );
    assert_eq!(st, 202, "native RO mount matrix_plain.img for multi-level .. check failed: {m_dotdot}");
    let dd_id = m_dotdot["mount_id"].as_str().expect("dotdot mount_id").to_string();
    let dd_state = sb.wait_mount_phase(&dd_id, "mounted", Duration::from_secs(30));
    assert_eq!(dd_state["engine"].as_str(), Some("native"));
    let dd_mp = extract_first_vol_mp(&dd_state);
    let dd_suite = dd_mp.join("matrix_suite");
    let dd_pnav = dd_suite.join("parent_nav");
    let dd_l1 = dd_pnav.join("level1");
    let dd_l2 = dd_l1.join("level2");
    verify_parent_dotdot(&dd_l2, &dd_l1, "native RO nested level2->level1");
    verify_parent_dotdot(&dd_l1, &dd_pnav, "native RO nested level1->parent_nav");
    verify_parent_dotdot(&dd_pnav, &dd_suite, "native RO nested parent_nav->matrix_suite");
    verify_parent_dotdot(&dd_suite, &dd_mp, "native RO nested matrix_suite->root");
    assert_eq!(
        fs::read(dd_l2.join("deep.txt")).expect("native RO read deep.txt"),
        deep_payload
    );
    assert_write_rejected(&dd_l2, "native_nested_ro.txt", "native RO nested dir");

    let (final_st, final_body) = sb.req_json(
        "POST",
        "/api/v1/unmount",
        Some(json!({ "all": true, "force": false, "stop_vm": true })),
    );
    assert_eq!(final_st, 200, "cleanup unmount after native nested .. check failed: {final_body}");
}
