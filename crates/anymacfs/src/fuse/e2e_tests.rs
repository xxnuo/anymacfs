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
    mount_with_bus(tag, false, seed).await
}

async fn mount_with_bus(
    tag: &str,
    fast_disk_bus: bool,
    seed: impl FnOnce(&MockAgent),
) -> Option<Mounted> {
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
        fast_disk_bus,
        initial_ro_vol_ids: Default::default(),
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
        if let Some(handle) = self.handle.take() {
            // Unmount on an OS thread while FUSE workers are still alive so panic-unwinding on a
            // Tokio worker thread cannot self-deadlock on the mountpoint, then drop the handle to
            // close `/dev/fuse`.
            let mp = self.mp.clone();
            let _ = std::thread::spawn(move || {
                let _ = crate::fuse::unmount_path(&mp);
            })
            .join();
            drop(handle);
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
    // Creating files inside `d/` must trigger zero guest LOOKUP RPCs (desktop file monitors may
    // concurrently probe hidden root dotfiles like `.Trash-1000` or `.xdg-volume-info`, so assert
    // strictly on paths under `d/` plus the single `d` lookup).
    let d_lookups: Vec<String> = m
        .agent
        .lookup_paths()
        .into_iter()
        .filter(|p| p == "d" || p.starts_with("d/"))
        .collect();
    assert_eq!(
        d_lookups,
        vec!["d".to_string()],
        "create path inside known-empty dir must not look up children"
    );
    assert_eq!(m.agent.count(Opcode::Flush), 0, "FLUSH must be served locally");
    assert_eq!(
        m.agent.count(Opcode::Getxattr),
        0,
        "Linux security.capability probe must not cross the VM boundary"
    );
    assert_eq!(
        m.agent.count(Opcode::Open),
        0,
        "deferred create in known-empty dir must use 0 foreground OP_OPEN"
    );
    assert_eq!(
        m.agent.count(Opcode::Write),
        0,
        "small contiguous creates must buffer in RAM and flush via OP_BATCH_CREATE_WRITE_CLOSE"
    );
    assert!(
        !m.handle.as_ref().unwrap().io_uring_active,
        "FUSE-over-io_uring must remain OFF by default"
    );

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
    let total_write_closes = m.agent.count(Opcode::WriteClose)
        + m.agent.batch_write_close_items()
        + m.agent.batch_create_write_close_items();
    assert_eq!(
        total_write_closes,
        N,
        "every created small file must flush via fused OP_BATCH_CREATE_WRITE_CLOSE / OP_WRITE_CLOSE"
    );
    assert_eq!(
        total_write_closes + m.agent.batch_released_handles() + m.agent.count(Opcode::Release),
        2 * N,
        "every close (create + read) reaches the guest (async)"
    );
    assert_eq!(
        m.agent.count(Opcode::Setattr),
        0,
        "write-behind mtime updates on buffered small writes fold into OP_WRITE_CLOSE"
    );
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

    // Unmount must wait for every asynchronous guest WRITE_CLOSE / BATCH_RELEASE / RELEASE.
    let (
        write_closes,
        batch_wc_rpcs,
        batch_release_rpcs,
        batch_released_handles,
        legacy_releases,
        open_left,
    ) = {
        let mut m = m;
        let mut h = m.handle.take().unwrap();
        h.unmount().await.unwrap();
        let wc = m.agent.count(Opcode::WriteClose)
            + m.agent.batch_write_close_items()
            + m.agent.batch_create_write_close_items();
        let bwc_rpcs =
            m.agent.count(Opcode::BatchWriteClose) + m.agent.count(Opcode::BatchCreateWriteClose);
        let br_rpcs = m.agent.count(Opcode::BatchRelease);
        let br_handles = m.agent.batch_released_handles();
        let rel = m.agent.count(Opcode::Release);
        let open = m.agent.open_file_count();
        m.finish().await;
        (wc, bwc_rpcs, br_rpcs, br_handles, rel, open)
    };
    assert_eq!(open_left, 0, "all guest file handles must be closed before unmount returns");
    assert!(
        write_closes >= THREADS * PER - 32 && write_closes <= THREADS * PER,
        "almost all created small files must flush via fused OP_BATCH_CREATE_WRITE_CLOSE / OP_WRITE_CLOSE (got {write_closes})"
    );
    assert!(
        batch_wc_rpcs > 0 && batch_wc_rpcs < THREADS * PER,
        "small creates/write-closes must coalesce into fewer batch RPCs (got {batch_wc_rpcs})"
    );
    assert!(
        batch_release_rpcs > 0 && batch_release_rpcs < THREADS * PER,
        "read closes must coalesce into fewer OP_BATCH_RELEASE RPCs (got {batch_release_rpcs})"
    );
    assert_eq!(
        write_closes + batch_released_handles + legacy_releases,
        THREADS * PER * 2,
        "writes + reads all released before unmount returns"
    );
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
    // FUSE over io_uring must remain strictly opt-in (off by default, even as root).
    // WARNING: NEVER run `fuse_uring` in-process inside test binaries or run `sudo cargo test`
    // with `/sys/module/fuse/parameters/enable_uring=Y` — Linux 7.3.x `fs/fuse/dev_uring.c` can
    // wedge `FRRS_FUSE_REQ (state=3)` in an unabortable D-state kernel deadlock until reboot.
    assert!(
        !m.handle.as_ref().unwrap().io_uring_active,
        "FUSE over io_uring must remain inactive by default"
    );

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opendir_piggyback_lists_small_dir_with_zero_readdirplus_rpcs() {
    let Some(m) = mount("opendir_piggyback", |a| {
        for i in 0..120 {
            a.seed(&format!("small/entry_{i:03}.txt"), b"ok");
        }
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();
    m.agent.reset_counts();

    let names: Vec<String> = blocking(move || {
        let mut v: Vec<String> = fs::read_dir(mp.join("small"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    })
    .await;
    assert_eq!(names.len(), 120);
    assert_eq!(names[0], "entry_000.txt");
    assert_eq!(names[119], "entry_119.txt");
    assert_eq!(m.agent.count(Opcode::Opendir), 1);
    assert_eq!(
        m.agent.count(Opcode::Readdirplus),
        0,
        "small directory (<= 256 KiB) must execute with 0 OP_READDIRPLUS RPCs"
    );

    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copy_file_range_clone_partial_and_prefetch_invalidation_e2e() {
    use std::os::fd::AsRawFd;

    let src_data = pattern(2 * 1024 * 1024 + 13_337, 0x51);
    let src_seed = src_data.clone();
    let Some(m) = mount("cfr", move |a| {
        a.seed("src.bin", &src_seed);
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();

    // 1. Whole-file copy_file_range triggers Opcode::CopyFileRange clone path in one shot.
    m.agent.reset_counts();
    let mp2 = mp.clone();
    let expected_len = src_data.len();
    let expected_clone = src_data.clone();
    blocking(move || {
        let src = fs::File::open(mp2.join("src.bin")).unwrap();
        let dst = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(mp2.join("clone.bin"))
            .unwrap();
        let mut off_in: libc::loff_t = 0;
        let mut off_out: libc::loff_t = 0;
        let n = unsafe {
            libc::copy_file_range(
                src.as_raw_fd(),
                &mut off_in,
                dst.as_raw_fd(),
                &mut off_out,
                expected_len,
                0,
            )
        };
        assert_eq!(
            n,
            expected_len as isize,
            "copy_file_range failed: {}",
            std::io::Error::last_os_error()
        );
        drop(dst);
        drop(src);
        let got = fs::read(mp2.join("clone.bin")).unwrap();
        assert_eq!(got, expected_clone);
    })
    .await;
    assert_eq!(
        m.agent.count(Opcode::CopyFileRange),
        1,
        "whole-file copy_file_range must execute in 1 guest CopyFileRange RPC"
    );

    // 2. Partial unaligned copy_file_range into a pre-read file invalidates read prefetch & cache.
    let mp2 = mp.clone();
    let src_ref = src_data.clone();
    blocking(move || {
        // Seed dst_part.bin with 2 MiB of 0xAA, read sequentially to warm prefetch/cache.
        let mut init = vec![0xAAu8; 2 * 1024 * 1024];
        fs::write(mp2.join("dst_part.bin"), &init).unwrap();
        let pre = fs::read(mp2.join("dst_part.bin")).unwrap();
        assert_eq!(pre, init);

        let src = fs::File::open(mp2.join("src.bin")).unwrap();
        let dst = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(mp2.join("dst_part.bin"))
            .unwrap();
        let mut off_in: libc::loff_t = 12_345;
        let mut off_out: libc::loff_t = 256 * 1024;
        let copy_len = 512 * 1024usize;
        let n = unsafe {
            libc::copy_file_range(
                src.as_raw_fd(),
                &mut off_in,
                dst.as_raw_fd(),
                &mut off_out,
                copy_len,
                0,
            )
        };
        assert_eq!(
            n,
            copy_len as isize,
            "partial copy_file_range failed: {}",
            std::io::Error::last_os_error()
        );
        drop(dst);
        drop(src);

        init[256 * 1024..256 * 1024 + copy_len]
            .copy_from_slice(&src_ref[12_345..12_345 + copy_len]);
        let after = fs::read(mp2.join("dst_part.bin")).unwrap();
        assert_eq!(after, init, "partial copy_file_range content mismatch");
    })
    .await;
    assert!(m.agent.count(Opcode::CopyFileRange) >= 2);

    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn virtual_apple_xattrs_e2e() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Some(m) = mount("apple_xattr", |a| {
        a.seed("tagged.bin", b"apple-meta");
        a.set_apple_meta("tagged.bin", 1_720_000_000, 987_654_321, 0x8002);
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();

    blocking(move || {
        let p = mp.join("tagged.bin");
        let c_path = CString::new(p.as_os_str().as_bytes()).unwrap();

        let get_xattr = |attr_name: &str| -> String {
            let c_name = CString::new(attr_name).unwrap();
            let len = unsafe { libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0) };
            assert!(
                len > 0,
                "getxattr({attr_name}) size probe failed: {}",
                std::io::Error::last_os_error()
            );
            let mut buf = vec![0u8; len as usize];
            let got = unsafe {
                libc::getxattr(
                    c_path.as_ptr(),
                    c_name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            assert_eq!(got, len);
            String::from_utf8(buf).unwrap()
        };

        assert_eq!(get_xattr("user.apple.crtime_ns"), "1720000000987654321");
        assert_eq!(get_xattr("user.apple.bsd_flags"), "0x8002");

        // Writing a read-only virtual xattr must fail with EOPNOTSUPP.
        let c_name = CString::new("user.apple.crtime_ns").unwrap();
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                b"0".as_ptr().cast(),
                1,
                0,
            )
        };
        assert_eq!(rc, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EOPNOTSUPP)
        );
    })
    .await;
    assert_eq!(
        m.agent.count(Opcode::Getxattr),
        0,
        "virtual Apple xattrs must be served from StatAttr without OP_GETXATTR RPCs"
    );

    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proactive_n_plus_1_prefetch_fast_bus_e2e_and_clean_unmount() {
    let data = pattern(6 * 1024 * 1024 + 32 * 1024, 0x2B);
    let data_seed = data.clone();
    let Some(m) = mount_with_bus("prefetch_n1", true, move |a| {
        a.seed("big_stream.bin", &data_seed);
    })
    .await
    else {
        return;
    };
    m.agent
        .delay_us
        .store(1500, std::sync::atomic::Ordering::Relaxed);
    let mp = m.mp.clone();
    m.agent.reset_counts();

    let got = blocking(move || {
        let mut buf = Vec::new();
        fs::File::open(mp.join("big_stream.bin"))
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        buf
    })
    .await;
    assert_eq!(got.len(), data.len());
    assert!(got == data, "proactive N+1 prefetched stream mismatch");
    let read_rpcs = m.agent.count(Opcode::Read);
    eprintln!("proactive N+1 6MiB+32KiB read: read_rpcs={read_rpcs}");
    assert!(
        read_rpcs <= 9,
        "proactive N+1 1 MiB prefetch must coalesce ~49 128 KiB reads into <= 9 RPCs (got {read_rpcs})"
    );

    // Unmount cleanly awaits all background N+1 prefetch tasks via ActiveTasks::wait_idle.
    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round4_small_write_barriers_write_close_batch_release_and_unmount_drain() {
    let Some(mut m) = mount("r4_swb", |a| {
        for i in 0..40 {
            a.seed(&format!("ro/f{i}.txt"), b"readonly-seed");
        }
    })
    .await
    else {
        return;
    };
    assert!(
        !m.handle.as_ref().unwrap().io_uring_active,
        "io_uring_active must remain false"
    );
    let mp = m.mp.clone();
    m.agent.reset_counts();

    // 1. Small create + contiguous write + close -> 0 foreground Write, 1 WriteClose.
    let mp1 = mp.clone();
    blocking(move || {
        fs::write(mp1.join("small.txt"), b"hello-write-close").unwrap();
    })
    .await;
    assert_eq!(m.agent.count(Opcode::Write), 0);

    // 2. Read-after-write BEFORE close triggers flush barrier and returns exact bytes.
    let mp2 = mp.clone();
    blocking(move || {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(mp2.join("raw.txt"))
            .unwrap();
        f.write_all(b"buffered-before-read").unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        let mut got = String::new();
        f.read_to_string(&mut got).unwrap();
        assert_eq!(got, "buffered-before-read");
    })
    .await;

    // 3. fsync before close triggers flush barrier (Opcode::Write + Opcode::Fsync).
    let mp3 = mp.clone();
    blocking(move || {
        let mut f = fs::File::create(mp3.join("synced.txt")).unwrap();
        f.write_all(b"must-flush-before-fsync").unwrap();
        f.sync_all().unwrap();
    })
    .await;
    assert!(m.agent.count(Opcode::Fsync) >= 1);

    // 4. >64 KiB overflow write flushes buffered prefix and writes full payload intact.
    let big = pattern(96 * 1024, 0x77);
    let big_c = big.clone();
    let mp4 = mp.clone();
    blocking(move || {
        let mut f = fs::File::create(mp4.join("over64k.bin")).unwrap();
        f.write_all(&big_c[..32 * 1024]).unwrap();
        f.write_all(&big_c[32 * 1024..]).unwrap();
    })
    .await;

    // 5. 40 clean read opens+closes coalesce into OP_BATCH_RELEASE.
    let mp5 = mp.clone();
    blocking(move || {
        for i in 0..40 {
            let got = fs::read(mp5.join(format!("ro/f{i}.txt"))).unwrap();
            assert_eq!(got, b"readonly-seed");
        }
    })
    .await;

    // Unmount must drain 100% of pending WriteClose + BatchRelease handles before returning.
    let mut h = m.handle.take().unwrap();
    h.unmount().await.unwrap();
    assert_eq!(m.agent.open_file_count(), 0);
    assert_eq!(
        m.agent.file_data("small.txt").as_deref(),
        Some(b"hello-write-close".as_slice())
    );
    assert_eq!(
        m.agent.file_data("raw.txt").as_deref(),
        Some(b"buffered-before-read".as_slice())
    );
    assert_eq!(
        m.agent.file_data("synced.txt").as_deref(),
        Some(b"must-flush-before-fsync".as_slice())
    );
    assert_eq!(m.agent.file_data("over64k.bin").as_deref(), Some(big.as_slice()));
    assert!(m.agent.count(Opcode::WriteClose) + m.agent.batch_write_close_items() >= 1);
    assert!(m.agent.count(Opcode::BatchWriteClose) >= 1);
    assert!(m.agent.count(Opcode::BatchRelease) >= 1);
    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round4_hot_opendir_stateless_eof_invalidation_and_sibling_lookahead() {
    let Some(m) = mount("r4_dir", |a| {
        for i in 0..10 {
            a.seed(&format!("tree/d{i:02}/item.txt"), b"x");
        }
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();
    m.agent.reset_counts();

    // Enumerate parent `tree`, then walk all 10 sibling subdirs.
    let mp1 = mp.clone();
    blocking(move || {
        let mut dirs: Vec<String> = fs::read_dir(mp1.join("tree"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        dirs.sort();
        assert_eq!(dirs.len(), 10);
        for d in &dirs {
            let names: Vec<String> = fs::read_dir(mp1.join("tree").join(d))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, vec!["item.txt".to_string()]);
        }
    })
    .await;

    // Every directory fit in a single piggybacked EOF batch -> 0 RELEASEDIR RPCs and 0 open dirs on guest!
    assert_eq!(
        m.agent.count(Opcode::Releasedir),
        0,
        "stateless EOF dir handles must incur 0 OP_RELEASEDIR RPCs"
    );
    assert_eq!(m.agent.open_dir_count(), 0);

    // Mutation inside `tree/d00` must invalidate its DirSnapshotCache so the new file is visible immediately.
    let mp2 = mp.clone();
    blocking(move || {
        fs::write(mp2.join("tree/d00/new.txt"), b"fresh").unwrap();
        let mut names: Vec<String> = fs::read_dir(mp2.join("tree/d00"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["item.txt".to_string(), "new.txt".to_string()]);
    })
    .await;

    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round4_opendir_then_rename_then_readdir_does_not_poison_dir_cache() {
    let Some(m) = mount("r4_dir_race", |a| {
        a.seed("src/new.txt", b"hello");
        a.seed("dst/old.txt", b"world");
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();
    let mp1 = mp.clone();
    blocking(move || {
        use std::ffi::{CStr, CString};
        let dst = mp1.join("dst");
        let dst_c = CString::new(dst.to_str().unwrap()).unwrap();
        // 1. Open `dst` (triggers FUSE_OPENDIR without VFS inode_lock).
        let dirp = unsafe { libc::opendir(dst_c.as_ptr()) };
        assert!(!dirp.is_null(), "opendir(dst) failed");

        // 2. Rename `src/new.txt` -> `dst/new.txt` BEFORE calling readdir(offset=0) on `dirp`.
        fs::rename(mp1.join("src/new.txt"), dst.join("new.txt")).unwrap();

        // 3. Read `dirp` from offset 0: must refresh stale OpenDir snapshot and see `new.txt`,
        //    never poisoning Linux's FOPEN_CACHE_DIR page cache.
        let mut names = Vec::new();
        loop {
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            if name != "." && name != ".." {
                names.push(name);
            }
        }
        unsafe {
            libc::closedir(dirp);
        }
        names.sort();
        assert_eq!(
            names,
            vec!["new.txt".to_string(), "old.txt".to_string()],
            "readdir(offset=0) after concurrent rename must include newly renamed file"
        );

        // 4. Subsequent remove_dir_all must succeed without ENOTEMPTY.
        fs::remove_dir_all(&dst).unwrap();
    })
    .await;

    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round5_fuse_batch_opendir_and_write_close_batcher_coherence() {
    let Some(m) = mount("r5_batch", |a| {
        for i in 0..20 {
            a.seed(&format!("rev/d{i:02}/item.txt"), b"ok");
        }
    })
    .await
    else {
        return;
    };
    let mp = m.mp.clone();
    m.agent.reset_counts();

    // 1. Reverse-order DFS walk over `rev/d19..=d00` triggers BatchOpendir with 0 Releasedir.
    let mp1 = mp.clone();
    blocking(move || {
        let mut dirs: Vec<String> = fs::read_dir(mp1.join("rev"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        dirs.sort();
        dirs.reverse();
        assert_eq!(dirs.len(), 20);
        for d in &dirs {
            let entries: Vec<String> = fs::read_dir(mp1.join("rev").join(d))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(entries, vec!["item.txt".to_string()]);
        }
    })
    .await;
    assert!(
        m.agent.count(Opcode::BatchOpendir) >= 1,
        "sibling directory walk must use OP_BATCH_OPENDIR"
    );
    assert_eq!(m.agent.count(Opcode::Releasedir), 0);

    // 2. WriteCloseBatcher instant per-inode coherence: create + write + close + immediate read/rename/unlink.
    m.agent.reset_counts();
    let mp2 = mp.clone();
    blocking(move || {
        for i in 0..16 {
            let p = mp2.join(format!("wc_{i}.txt"));
            let body = format!("payload-{i:02}");
            fs::write(&p, body.as_bytes()).unwrap();
            // Immediate read-after-close must never wait 1.5 ms or read stale/empty data.
            assert_eq!(fs::read_to_string(&p).unwrap(), body);
        }
        // Immediate rename + read on freshly closed small file.
        let src = mp2.join("ren_src.txt");
        let dst = mp2.join("ren_dst.txt");
        fs::write(&src, b"rename-coherence").unwrap();
        fs::rename(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"rename-coherence");
        // Immediate unlink on freshly closed small file.
        let del = mp2.join("del_me.txt");
        fs::write(&del, b"bye").unwrap();
        fs::remove_file(&del).unwrap();
        assert!(!del.exists());
    })
    .await;

    let handle = m.handle.as_ref().unwrap();
    handle.drain_pending().await;
    assert!(
        m.agent.count(Opcode::BatchWriteClose) >= 1,
        "small writes must flush via OP_BATCH_WRITE_CLOSE"
    );
    assert_eq!(
        m.agent.file_data("ren_dst.txt").as_deref(),
        Some(b"rename-coherence".as_slice())
    );
    assert_eq!(m.agent.file_data("del_me.txt"), None);
    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round6_deferred_create_unlink_coherence_barriers_and_16thread_chaos() {
    let Some(m) = mount("r6_def", |_| {}).await else {
        return;
    };
    let mp = m.mp.clone();
    m.agent.reset_counts();

    // 1. Deferred Create -> Write -> Close (0 foreground OP_OPEN), immediate Open/Read,
    //    double O_CREAT|O_EXCL -> EEXIST, Create("d/sub/f") -> Rename("d", "d2") -> Rmtree("d2").
    let mp1 = mp.clone();
    blocking(move || {
        use std::io::{Read, Seek, SeekFrom, Write};
        let work = mp1.join("work");
        fs::create_dir(&work).unwrap();

        // Create 24 files in known-empty dir, write small payloads, close, then immediately read back.
        for i in 0..24 {
            let p = work.join(format!("f{i:02}.txt"));
            let body = format!("r6-body-{i:02}");
            fs::write(&p, body.as_bytes()).unwrap();
            assert_eq!(fs::read_to_string(&p).unwrap(), body);
        }

        // Double O_CREAT|O_EXCL -> EEXIST.
        let excl_path = work.join("excl.txt");
        let mut f1 = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&excl_path)
            .unwrap();
        let err = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&excl_path)
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        f1.write_all(b"excl-ok").unwrap();
        drop(f1);
        assert_eq!(fs::read(&excl_path).unwrap(), b"excl-ok");

        // Create("d/sub/f") -> Rename("d", "d2") -> Rmtree("d2").
        let d_sub = mp1.join("d/sub");
        fs::create_dir_all(&d_sub).unwrap();
        fs::write(d_sub.join("f"), b"nested-deferred").unwrap();
        fs::rename(mp1.join("d"), mp1.join("d2")).unwrap();
        assert_eq!(fs::read(mp1.join("d2/sub/f")).unwrap(), b"nested-deferred");
        fs::remove_dir_all(mp1.join("d2")).unwrap();
        assert!(!mp1.join("d2").exists());

        // Unlinked-while-open FD must remain readable via the open FD (never deferred unlink).
        let open_del = work.join("open_del.txt");
        fs::write(&open_del, b"keep-until-close").unwrap();
        let mut fd = fs::File::open(&open_del).unwrap();
        fs::remove_file(&open_del).unwrap();
        assert!(!open_del.exists());
        fd.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = Vec::new();
        fd.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"keep-until-close");
        drop(fd);

        // Hardlink nlink == 2 unlink must NOT corrupt or remove the surviving link.
        let hl1 = work.join("hl1.txt");
        let hl2 = work.join("hl2.txt");
        fs::write(&hl1, b"hardlink-payload").unwrap();
        fs::hard_link(&hl1, &hl2).unwrap();
        fs::remove_file(&hl1).unwrap();
        assert!(!hl1.exists());
        assert_eq!(fs::read(&hl2).unwrap(), b"hardlink-payload");

        // Bulk unlink of closed nlink == 1 files coalesces into OP_BATCH_UNLINK.
        for i in 0..24 {
            fs::remove_file(work.join(format!("f{i:02}.txt"))).unwrap();
        }
    })
    .await;

    let handle = m.handle.as_ref().unwrap();
    handle.drain_pending().await;
    assert!(
        m.agent.count(Opcode::BatchCreateWriteClose) >= 1,
        "deferred creates must coalesce into OP_BATCH_CREATE_WRITE_CLOSE"
    );
    assert!(
        m.agent.count(Opcode::BatchUnlink) >= 1,
        "deferred unlinks must coalesce into OP_BATCH_UNLINK"
    );
    assert_eq!(m.agent.file_data("d2/sub/f"), None);
    assert_eq!(
        m.agent.file_data("work/hl2.txt").as_deref(),
        Some(b"hardlink-payload".as_slice())
    );

    // 2. 16-thread chaos stress: concurrent create/write/read/rename/unlink/rmdir.
    let mp2 = mp.clone();
    blocking(move || {
        let chaos = mp2.join("chaos");
        fs::create_dir(&chaos).unwrap();
        let mut threads = Vec::new();
        for t in 0..16usize {
            let root = chaos.join(format!("t{t:02}"));
            threads.push(std::thread::spawn(move || {
                fs::create_dir(&root).unwrap();
                for i in 0..12usize {
                    let a = root.join(format!("a_{i}.txt"));
                    let b = root.join(format!("b_{i}.txt"));
                    let payload = format!("t{t}-i{i}-data");
                    fs::write(&a, payload.as_bytes()).unwrap();
                    assert_eq!(fs::read_to_string(&a).unwrap(), payload);
                    fs::rename(&a, &b).unwrap();
                    assert_eq!(fs::read_to_string(&b).unwrap(), payload);
                    fs::remove_file(&b).unwrap();
                }
                fs::remove_dir(&root).unwrap();
            }));
        }
        for th in threads {
            th.join().unwrap();
        }
        fs::remove_dir(&chaos).unwrap();
    })
    .await;

    m.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round6_opendir_then_deferred_unlink_then_readdir_and_rmtree_has_no_enoent() {
    let Some(m) = mount("r6_opendir_race", |_| {}).await else {
        return;
    };
    let mp = m.mp.clone();

    // Repeat several rounds to deterministically exercise the exact
    // OPENDIR(dir) -> deferred UNLINK(dir/f) -> READDIR(offset=0) -> RMDIR sequence.
    let mp1 = mp.clone();
    blocking(move || {
        use std::ffi::{CStr, CString};

        for round in 0..8usize {
            let dir = mp1.join(format!("burst_{round}"));
            fs::create_dir(&dir).unwrap();
            for i in 0..8usize {
                fs::write(dir.join(format!("f_{i}.txt")), b"payload").unwrap();
            }
            // Populate dentry cache so subsequent unlinks take the deferred UnlinkBatcher path.
            for i in 0..8usize {
                let _ = fs::metadata(dir.join(format!("f_{i}.txt"))).unwrap();
            }

            // 1. OPENDIR(dir) before unlinking (captures pre-mutation listing_token).
            let c_dir = CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
            let dirp = unsafe { libc::opendir(c_dir.as_ptr()) };
            assert!(!dirp.is_null(), "opendir failed: {}", std::io::Error::last_os_error());

            // 2. Deferred UNLINK(dir/f_0..f_3) while DIR* is open and before first READDIR.
            for i in 0..4usize {
                fs::remove_file(dir.join(format!("f_{i}.txt"))).unwrap();
            }

            // 3. READDIR(offset=0) on the stale DIR*: must flush pending dir ops before
            //    refreshing via Opcode::Opendir so f_0..f_3 are NEVER returned.
            let mut seen = Vec::new();
            loop {
                unsafe {
                    *libc::__errno_location() = 0;
                    let ent = libc::readdir(dirp);
                    if ent.is_null() {
                        let err = *libc::__errno_location();
                        assert_eq!(err, 0, "readdir failed with errno {err}");
                        break;
                    }
                    let name = CStr::from_ptr((*ent).d_name.as_ptr())
                        .to_string_lossy()
                        .into_owned();
                    if name != "." && name != ".." {
                        seen.push(name);
                    }
                }
            }
            unsafe {
                assert_eq!(libc::closedir(dirp), 0);
            }

            seen.sort();
            let expected: Vec<String> = (4..8usize).map(|i| format!("f_{i}.txt")).collect();
            assert_eq!(
                seen, expected,
                "round {round}: READDIR(offset=0) after deferred UNLINK must not return unlinked entries"
            );

            // 4. Unlink remaining entries (deferred) and immediately RMDIR: zero ENOENT / ENOTEMPTY.
            for name in &seen {
                fs::remove_file(dir.join(name)).unwrap();
            }
            fs::remove_dir(&dir).unwrap();
            assert!(!dir.exists());
        }
    })
    .await;

    m.finish().await;
}
