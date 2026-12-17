//! Real `/dev/fuse` mounts (via `fusermount3`, no root needed) against the in-memory mock agent.
//! They verify kernel interaction (negative dentries, directory cache, local FLUSH, async
//! RELEASE) and count cross-VM RPCs. Skipped automatically when FUSE is unavailable.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anymacfs_proto::control::MountedVolume;
use anymacfs_proto::Opcode;

use crate::fuse::mock_agent::{self, MockAgent};
use crate::fuse::{mount_and_serve, FuseMountConfig, FuseSessionHandle};
use crate::net::pool::AgentPool;

struct Mounted {
    agent: MockAgent,
    handle: Option<FuseSessionHandle>,
    mp: PathBuf,
}

fn volume() -> MountedVolume {
    MountedVolume {
        vol_id: 1,
        name: "E2E".into(),
        uuid: "11111111-2222-3333".into(),
        fs_type: "apfs".into(),
        role: "Data".into(),
        dev_id: "disk3s1".into(),
        guest_mount_path: "/Volumes/E2E".into(),
        capacity_bytes: 1_000_000_000,
        free_bytes: 500_000_000,
        block_size: 4096,
        read_only: false,
    }
}

async fn mount(tag: &str, seed: impl FnOnce(&MockAgent)) -> Option<Mounted> {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skip {tag}: no /dev/fuse");
        return None;
    }
    let agent = mock_agent::spawn().await;
    seed(&agent);
    let (pool, _) = AgentPool::wait_and_connect(
        agent.addr,
        agent.token,
        Duration::from_secs(5),
        Duration::from_millis(20),
        || Ok(()),
    )
    .await
    .unwrap();

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/fuse-e2e");
    let mp = root.join(format!("{tag}-{}", std::process::id()));
    fs::create_dir_all(&mp).unwrap();
    let mp = fs::canonicalize(&mp).unwrap_or(mp);
    let cfg = FuseMountConfig {
        mount_point: mp.clone(),
        read_only: false,
        ignore_permissions: true,
        puid: unsafe { libc::geteuid() },
        pgid: unsafe { libc::getegid() },
        worker_count: 8,
        fast_disk_bus: false,
    };
    match mount_and_serve(cfg, Arc::new(pool), &[volume()]).await {
        Ok(handle) => Some(Mounted {
            agent,
            handle: Some(handle),
            mp,
        }),
        Err(e) => {
            eprintln!("skip {tag}: cannot mount FUSE: {e}");
            let _ = fs::remove_dir(&mp);
            None
        }
    }
}

impl Mounted {
    async fn finish(mut self) {
        if let Some(mut h) = self.handle.take() {
            let t = std::time::Instant::now();
            h.unmount().await.unwrap();
            eprintln!("unmount took {:?}", t.elapsed());
        }
        assert!(
            !crate::fuse::session::is_mountpoint_in_mountinfo(&self.mp, true),
            "mountpoint still present in /proc/self/mountinfo after unmount: {}",
            self.mp.display()
        );
        let _ = fs::remove_dir(&self.mp);
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if self.handle.take().is_some() {
            let _ = crate::fuse::unmount_path(&self.mp);
            let _ = fs::remove_dir(&self.mp);
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_file_create_costs_minimal_rpcs_and_stays_consistent() {
    let Some(m) = mount("small", |_| {}).await else {
        return;
    };
    let mp = m.mp.clone();
    m.agent.reset_counts();

    const N: usize = 60;
    let mp2 = mp.clone();
    blocking(move || {
        fs::create_dir(mp2.join("d")).unwrap();
        for i in 0..N {
            let mut f = fs::File::create(mp2.join(format!("d/f{i}"))).unwrap();
            f.write_all(&pattern(100 + i, i as u8)).unwrap();
        }
    })
    .await;

    // A directory created on this mount is known-empty: creating names never needs a LOOKUP,
    // close() never needs a guest FLUSH.
    eprintln!("small-file create rpcs ({N} files): {}", m.agent.dump_counts());
    // Only the single LOOKUP of `d` itself (root is not known-complete) is allowed.
    assert_eq!(m.agent.count(Opcode::Lookup), 1, "create path must not look up");
    assert_eq!(m.agent.count(Opcode::Flush), 0, "FLUSH must be served locally");
    assert_eq!(
        m.agent.count(Opcode::Getxattr),
        0,
        "Linux security.capability probe must not cross the VM boundary"
    );
    assert_eq!(m.agent.count(Opcode::Open), N, "one guest open per create");
    assert_eq!(m.agent.count(Opcode::Write), N);

    // Negative lookups are answered without RPC (known-complete dir + kernel negative dentry).
    let mp2 = mp.clone();
    blocking(move || {
        for _ in 0..5 {
            let e = fs::metadata(mp2.join("d/nope")).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        }
    })
    .await;
    assert_eq!(m.agent.count(Opcode::Lookup), 1);

    // Content and listing are correct.
    let mp2 = mp.clone();
    blocking(move || {
        for i in 0..N {
            let got = fs::read(mp2.join(format!("d/f{i}"))).unwrap();
            assert_eq!(got, pattern(100 + i, i as u8), "file {i}");
        }
        let mut names: Vec<String> = fs::read_dir(mp2.join("d"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.len(), N);
        assert!(names.contains(&"f0".to_string()) && names.contains(&"f59".to_string()));
    })
    .await;

    let handle = m.handle.as_ref().unwrap();
    handle.drain_pending().await;
    assert_eq!(m.agent.count(Opcode::Release), 2 * N, "every close (create + read) reaches the guest (async)");
    assert_eq!(m.agent.count(Opcode::Setattr), N, "write-behind mtime updates all reach the guest");
    // The kernel's mtime and the guest's mtime must agree once drained.
    let mp2 = mp.clone();
    let host_mtimes: Vec<i64> = blocking(move || {
        use std::os::unix::fs::MetadataExt;
        (0..N).map(|i| fs::metadata(mp2.join(format!("d/f{i}"))).unwrap().mtime()).collect()
    })
    .await;
    for (i, hm) in host_mtimes.iter().enumerate() {
        let gm = m.agent.mtime_of(&format!("d/f{i}")).unwrap();
        assert!((hm - gm).abs() <= 1, "mtime mismatch for f{i}: host {hm} guest {gm}");
    }
    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn namespace_mutations_keep_negative_and_complete_state_exact() {
    let Some(m) = mount("ns", |a| {
        a.seed("pre/a.txt", b"A");
        a.seed("pre/b.txt", b"B");
        a.seed("pre/sub/", b"");
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();

    // Pre-existing dir: before listing, a missing name costs one RPC, then is cached.
    m.agent.reset_counts();
    let mp2 = mp.clone();
    blocking(move || {
        assert!(fs::metadata(mp2.join("pre/zzz")).is_err());
        assert!(fs::metadata(mp2.join("pre/zzz")).is_err());
    })
    .await;
    assert_eq!(m.agent.count(Opcode::Lookup), 2, "pre + zzz resolved once each");

    // After a full listing the dir is known complete: other absent names are free.
    let mp2 = mp.clone();
    blocking(move || {
        let n = fs::read_dir(mp2.join("pre")).unwrap().count();
        assert_eq!(n, 3);
    })
    .await;
    m.agent.reset_counts();
    let mp2 = mp.clone();
    blocking(move || {
        assert!(fs::metadata(mp2.join("pre/other1")).is_err());
        assert!(fs::metadata(mp2.join("pre/other2")).is_err());
    })
    .await;
    assert_eq!(m.agent.count(Opcode::Lookup), 0);

    // create -> visible; unlink -> gone; recreate -> visible again (no stale negative).
    let mp2 = mp.clone();
    blocking(move || {
        let p = mp2.join("pre/new.txt");
        assert!(fs::metadata(&p).is_err());
        fs::write(&p, b"x1").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"x1");
        fs::remove_file(&p).unwrap();
        assert!(fs::metadata(&p).is_err());
        fs::write(&p, b"x2").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"x2");
    })
    .await;

    // rename: old name vanishes, new name appears, replaced target takes new content.
    let mp2 = mp.clone();
    blocking(move || {
        fs::rename(mp2.join("pre/a.txt"), mp2.join("pre/a2.txt")).unwrap();
        assert!(fs::metadata(mp2.join("pre/a.txt")).is_err());
        assert_eq!(fs::read(mp2.join("pre/a2.txt")).unwrap(), b"A");
        fs::rename(mp2.join("pre/a2.txt"), mp2.join("pre/b.txt")).unwrap();
        assert_eq!(fs::read(mp2.join("pre/b.txt")).unwrap(), b"A");
        assert!(fs::metadata(mp2.join("pre/a2.txt")).is_err());
        // cross-directory rename of a directory with children
        fs::create_dir(mp2.join("dst")).unwrap();
        fs::rename(mp2.join("pre/sub"), mp2.join("dst/sub")).unwrap();
        assert!(fs::metadata(mp2.join("pre/sub")).is_err());
        assert!(fs::metadata(mp2.join("dst/sub")).unwrap().is_dir());
        let mut names: Vec<_> = fs::read_dir(mp2.join("pre"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["b.txt", "new.txt"]);
    })
    .await;

    // mkdir/rmdir races: rmdir of non-empty fails, empty succeeds, name is reusable.
    let mp2 = mp.clone();
    blocking(move || {
        fs::create_dir(mp2.join("dd")).unwrap();
        fs::write(mp2.join("dd/f"), b"1").unwrap();
        assert!(fs::remove_dir(mp2.join("dd")).is_err());
        fs::remove_file(mp2.join("dd/f")).unwrap();
        fs::remove_dir(mp2.join("dd")).unwrap();
        assert!(fs::metadata(mp2.join("dd")).is_err());
        fs::create_dir(mp2.join("dd")).unwrap();
        assert!(fs::metadata(mp2.join("dd")).unwrap().is_dir());
        assert_eq!(fs::read_dir(mp2.join("dd")).unwrap().count(), 0);
    })
    .await;

    // O_EXCL on an existing name must fail even after negative caching of other names.
    let mp2 = mp.clone();
    blocking(move || {
        let r = fs::OpenOptions::new().write(true).create_new(true).open(mp2.join("pre/b.txt"));
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
    })
    .await;

    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_io_roundtrip_and_repeated_listing() {
    let Some(m) = mount("big", |a| {
        for i in 0..200 {
            a.seed(&format!("many/f{i:03}"), b"z");
        }
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();

    // 9 MiB with odd-sized chunks: exercises writeback coalescing and max_write splitting.
    let mp2 = mp.clone();
    let digest = blocking(move || {
        let data = pattern(9 * 1024 * 1024 + 123, 7);
        let mut f = fs::File::create(mp2.join("big.bin")).unwrap();
        for chunk in data.chunks(77_777) {
            f.write_all(chunk).unwrap();
        }
        f.sync_all().unwrap();
        drop(f);
        let mut back = Vec::new();
        fs::File::open(mp2.join("big.bin")).unwrap().read_to_end(&mut back).unwrap();
        assert_eq!(back.len(), data.len());
        assert!(back == data, "large file corrupted");
        data.len()
    })
    .await;
    assert_eq!(m.agent.file_data("big.bin").unwrap().len(), digest);

    // Repeated listing of a large dir returns identical content; the second is free of RPCs
    // when the kernel directory cache is active.
    m.agent.reset_counts();
    let mp2 = mp.clone();
    let list = move || {
        let mut v: Vec<String> = fs::read_dir(mp2.join("many"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let first = blocking(list.clone()).await;
    assert_eq!(first.len(), 200);
    let readdir_rpcs = m.agent.count(Opcode::Readdirplus);
    assert!(
        readdir_rpcs <= 2,
        "one big guest batch serves all page-sized kernel READDIRs (got {readdir_rpcs}, unbatched would be ~10)"
    );
    let second = blocking(list).await;
    assert_eq!(first, second);
    eprintln!(
        "readdirplus rpcs: first={readdir_rpcs} total_after_second={}",
        m.agent.count(Opcode::Readdirplus)
    );

    // Absent name in the fully listed dir: no RPC.
    m.agent.reset_counts();
    let mp2 = mp.clone();
    blocking(move || assert!(fs::metadata(mp2.join("many/none")).is_err())).await;
    assert_eq!(m.agent.count(Opcode::Lookup), 0);
    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_and_unmount_drains_closes() {
    let Some(m) = mount("conc", |_| {}).await else {
        return;
    };
    m.agent.delay_us.store(300, std::sync::atomic::Ordering::Relaxed);
    let mp = m.mp.clone();
    const THREADS: usize = 16;
    const PER: usize = 25;
    let mp2 = mp.clone();
    blocking(move || {
        let hs: Vec<_> = (0..THREADS)
            .map(|t| {
                let mp = mp2.clone();
                std::thread::spawn(move || {
                    fs::create_dir(mp.join(format!("t{t}"))).unwrap();
                    for i in 0..PER {
                        fs::write(mp.join(format!("t{t}/f{i}")), pattern(64, (t + i) as u8)).unwrap();
                    }
                    for i in 0..PER {
                        assert_eq!(
                            fs::read(mp.join(format!("t{t}/f{i}"))).unwrap(),
                            pattern(64, (t + i) as u8)
                        );
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
    })
    .await;

    // Unmount must wait for every asynchronous guest RELEASE.
    let agent_releases = {
        let mut m = m;
        let mut h = m.handle.take().unwrap();
        h.unmount().await.unwrap();
        let n = m.agent.count(Opcode::Release);
        m.finish().await;
        n
    };
    assert_eq!(agent_releases, THREADS * PER * 2, "writes + reads all released before unmount returns");
}

/// Informational: wall time of sequential small-file creates with 2 ms emulated RPC latency
/// (2 synchronous round trips per file are expected: guest open + write).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sequential_create_latency_with_emulated_rtt() {
    let Some(m) = mount("lat", |_| {}).await else {
        return;
    };
    let delay: u64 = std::env::var("AMFS_TEST_DELAY_US").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    m.agent.delay_us.store(delay, std::sync::atomic::Ordering::Relaxed);
    let mp = m.mp.clone();
    const N: usize = 40;
    let elapsed = blocking(move || {
        fs::create_dir(mp.join("d")).unwrap();
        let t = std::time::Instant::now();
        for i in 0..N {
            fs::write(mp.join(format!("d/f{i}")), b"hello").unwrap();
        }
        t.elapsed()
    })
    .await;
    eprintln!(
        "create latency: {:.2} ms/file ({} RPCs total: {})",
        elapsed.as_secs_f64() * 1000.0 / N as f64,
        N,
        m.agent.dump_counts()
    );
    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn huge_directory_listing_is_batched_and_complete() {
    let Some(m) = mount("huge", |a| {
        for i in 0..4000 {
            a.seed(&format!("h/file-with-a-longish-name-{i:05}"), b"");
        }
    })
    .await
    else {
        return;
    };
    m.agent.reset_counts();
    let mp = m.mp.clone();
    let mp2 = mp.clone();
    let names: Vec<String> = blocking(move || {
        let mut v: Vec<String> = fs::read_dir(mp2.join("h"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    })
    .await;
    assert_eq!(names.len(), 4000);
    assert_eq!(names[0], "file-with-a-longish-name-00000");
    assert_eq!(names[3999], "file-with-a-longish-name-03999");
    let rpcs = m.agent.count(Opcode::Readdirplus);
    eprintln!("4000-entry listing used {rpcs} READDIRPLUS rpcs");
    assert!(rpcs <= 3, "1 MiB guest batch must serve 4000 entries in <=3 RPCs (unbatched ~200): {rpcs}");

    // Known complete now: absent name is free, present name still resolves.
    m.agent.reset_counts();
    let mp2 = mp.clone();
    blocking(move || {
        assert!(fs::metadata(mp2.join("h/absent")).is_err());
        assert!(fs::metadata(mp2.join("h/file-with-a-longish-name-00042")).unwrap().is_file());
    })
    .await;
    assert_eq!(m.agent.count(Opcode::Lookup), 0);
    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sequential_read_prefetch_reduces_rpcs_and_invalidates_on_write_and_truncate() {
    use std::io::{Seek, SeekFrom};

    let data = pattern(4 * 1024 * 1024 + 17 * 1024, 0x3D);
    let data_seed = data.clone();
    let Some(m) = mount("prefetch", move |a| {
        a.seed("stream.bin", &data_seed);
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();
    let is_root = unsafe { libc::geteuid() } == 0;
    if is_root {
        let uring_enabled = fs::read_to_string("/sys/module/fuse/parameters/enable_uring")
            .map(|v| v.trim().eq_ignore_ascii_case("y") || v.trim() == "1")
            .unwrap_or(false);
        if uring_enabled && std::env::var("ANYMACFS_FUSE_IO_URING").ok().as_deref() != Some("0") {
            assert!(
                m.handle.as_ref().unwrap().io_uring_active,
                "root mount with enable_uring=Y must activate FUSE over io_uring"
            );
        }
    }

    // 1. Sequential read of 4 MiB + 17 KiB: in non-root mode Linux kernel chops buffered reads
    // into ~33 x 128 KiB FUSE_READs; user-space 1 MiB prefetch coalesces them into <= 8 RPCs.
    m.agent.reset_counts();
    let mp2 = mp.clone();
    let got = blocking(move || {
        let mut buf = Vec::new();
        fs::File::open(mp2.join("stream.bin"))
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        buf
    })
    .await;
    assert_eq!(got.len(), data.len());
    assert!(got == data, "prefetched sequential read content mismatch");
    let read_rpcs = m.agent.count(Opcode::Read);
    eprintln!(
        "sequential 4MiB+17KiB read: read_rpcs={read_rpcs} io_uring={}",
        m.handle.as_ref().unwrap().io_uring_active
    );
    assert!(
        read_rpcs <= 8,
        "1 MiB sequential read prefetch must coalesce 128 KiB kernel reads into <= 8 RPCs (got {read_rpcs})"
    );

    // 2. Write + truncate invalidation on the real FUSE mount.
    let mp2 = mp.clone();
    let expected_prefix = data[..256 * 1024].to_vec();
    blocking(move || {
        let mut f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(mp2.join("stream.bin"))
            .unwrap();
        f.seek(SeekFrom::Start(256 * 1024)).unwrap();
        let patch = vec![0xC7u8; 32 * 1024];
        f.write_all(&patch).unwrap();
        f.set_len(288 * 1024).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let after = fs::read(mp2.join("stream.bin")).unwrap();
        assert_eq!(after.len(), 288 * 1024);
        assert_eq!(&after[..256 * 1024], &expected_prefix[..]);
        assert_eq!(&after[256 * 1024..], &patch[..]);
    })
    .await;

    m.finish().await;
}
