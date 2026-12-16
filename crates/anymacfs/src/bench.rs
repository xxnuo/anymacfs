use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

const SEQ_BLOCK_BYTES: usize = 1024 * 1024;
const RAND_BLOCK_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub mount_point: PathBuf,
    pub seq_mb: usize,
    pub rand_ios: usize,
    pub meta_files: usize,
    pub json: bool,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            mount_point: PathBuf::from("/mnt/apfs"),
            seq_mb: 256,
            rand_ios: 2048,
            meta_files: 10_000,
            json: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeqIoMetrics {
    pub total_mb: usize,
    pub block_bytes: usize,
    pub io_ms: f64,
    pub fsync_ms: f64,
    pub total_ms: f64,
    pub mb_per_sec: f64,
    pub mb_per_sec_with_fsync: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RandIoMetrics {
    pub ios: usize,
    pub block_bytes: usize,
    pub io_ms: f64,
    pub fsync_ms: f64,
    pub total_ms: f64,
    pub iops: f64,
    pub iops_with_fsync: f64,
    pub mean_us: f64,
    pub p50_us: f64,
    pub p99_us: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetaBenchMetrics {
    pub file_count: usize,
    pub create_ms: f64,
    pub create_files_per_sec: f64,
    pub cold_traverse_ms: f64,
    pub cold_files_per_sec: f64,
    pub hot_traverse_ms: f64,
    pub hot_files_per_sec: f64,
    pub cleanup_ms: f64,
    pub cold_cache_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineComparisonRow {
    pub dimension: String,
    pub measured: String,
    pub plan_target: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub mount_point: PathBuf,
    pub seq_mb: usize,
    pub rand_ios: usize,
    pub meta_files: usize,
    pub total_elapsed_ms: f64,
    pub seq_write: SeqIoMetrics,
    pub seq_read: SeqIoMetrics,
    pub rand_write: RandIoMetrics,
    pub rand_read: RandIoMetrics,
    pub meta: MetaBenchMetrics,
    pub baselines: Vec<BaselineComparisonRow>,
}

struct TempBenchDirGuard {
    path: PathBuf,
}

impl TempBenchDirGuard {
    fn create(mount_point: &Path) -> Result<Self> {
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = mount_point.join(format!(
            ".anymacfs_bench_{}_{}",
            std::process::id(),
            now_ns
        ));
        fs::create_dir_all(&dir)
            .with_context(|| format!("创建基准测试临时目录失败: {}", dir.display()))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup_now(&self) -> Result<()> {
        if self.path.exists() {
            fs::remove_dir_all(&self.path)
                .with_context(|| format!("清理基准测试临时目录失败: {}", self.path.display()))?;
        }
        Ok(())
    }
}

impl Drop for TempBenchDirGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Runs the built-in local filesystem benchmark suite against `opts.mount_point`.
pub fn run_local_bench(opts: &BenchOptions) -> Result<BenchReport> {
    if !opts.mount_point.is_dir() {
        bail!(
            "挂载点目录不存在或不可访问: {}",
            opts.mount_point.display()
        );
    }
    if opts.seq_mb == 0 {
        bail!("seq_mb 必须大于 0");
    }
    if opts.rand_ios == 0 {
        bail!("rand_ios 必须大于 0");
    }

    let overall_start = Instant::now();
    let bench_guard = TempBenchDirGuard::create(&opts.mount_point)?;
    let work_dir = bench_guard.path();

    let (seq_write, seq_read) = run_seq_bench(work_dir, opts.seq_mb)?;
    let (rand_write, rand_read) = run_rand_bench(work_dir, opts.seq_mb, opts.rand_ios)?;
    let meta = run_meta_bench(work_dir, opts.meta_files, &bench_guard)?;

    let total_elapsed_ms = overall_start.elapsed().as_secs_f64() * 1000.0;
    let baselines = build_baseline_rows(&seq_write, &seq_read, &rand_write, &rand_read, &meta);

    Ok(BenchReport {
        mount_point: opts.mount_point.clone(),
        seq_mb: opts.seq_mb,
        rand_ios: opts.rand_ios,
        meta_files: opts.meta_files,
        total_elapsed_ms,
        seq_write,
        seq_read,
        rand_write,
        rand_read,
        meta,
        baselines,
    })
}

fn run_seq_bench(work_dir: &Path, seq_mb: usize) -> Result<(SeqIoMetrics, SeqIoMetrics)> {
    let seq_path = work_dir.join("seq_1m.bin");
    let mut write_buf = vec![0xA5u8; SEQ_BLOCK_BYTES];
    for (idx, b) in write_buf.iter_mut().enumerate() {
        *b = (idx & 0xFF) as u8;
    }

    let t_write_start = Instant::now();
    let mut wf = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&seq_path)
        .with_context(|| format!("打开顺序写测试文件失败: {}", seq_path.display()))?;

    for i in 0..seq_mb {
        write_buf[0] = (i & 0xFF) as u8;
        wf.write_all(&write_buf)
            .with_context(|| format!("顺序写第 {i} MiB 块失败"))?;
    }
    let io_ms = t_write_start.elapsed().as_secs_f64() * 1000.0;

    let t_sync_start = Instant::now();
    wf.sync_all().context("顺序写 sync_all 失败")?;
    let fsync_ms = t_sync_start.elapsed().as_secs_f64() * 1000.0;
    drop(wf);

    let total_write_ms = io_ms + fsync_ms;
    let total_mb_f = seq_mb as f64;
    let seq_write = SeqIoMetrics {
        total_mb: seq_mb,
        block_bytes: SEQ_BLOCK_BYTES,
        io_ms,
        fsync_ms,
        total_ms: total_write_ms,
        mb_per_sec: safe_rate(total_mb_f, io_ms / 1000.0),
        mb_per_sec_with_fsync: safe_rate(total_mb_f, total_write_ms / 1000.0),
    };

    let mut rf = File::open(&seq_path)
        .with_context(|| format!("打开顺序读测试文件失败: {}", seq_path.display()))?;
    best_effort_fadvise_dontneed(rf.as_raw_fd());

    let mut read_buf = vec![0u8; SEQ_BLOCK_BYTES];
    let t_read_start = Instant::now();
    let mut bytes_read = 0usize;
    loop {
        let n = rf.read(&mut read_buf).context("顺序读文件失败")?;
        if n == 0 {
            break;
        }
        bytes_read += n;
    }
    let read_ms = t_read_start.elapsed().as_secs_f64() * 1000.0;
    drop(rf);

    let expected_bytes = seq_mb * SEQ_BLOCK_BYTES;
    if bytes_read != expected_bytes {
        bail!(
            "顺序读校验长度不匹配: expected={}, actual={}",
            expected_bytes,
            bytes_read
        );
    }

    let _ = fs::remove_file(&seq_path);

    let read_mb_s = safe_rate(total_mb_f, read_ms / 1000.0);
    let seq_read = SeqIoMetrics {
        total_mb: seq_mb,
        block_bytes: SEQ_BLOCK_BYTES,
        io_ms: read_ms,
        fsync_ms: 0.0,
        total_ms: read_ms,
        mb_per_sec: read_mb_s,
        mb_per_sec_with_fsync: read_mb_s,
    };

    Ok((seq_write, seq_read))
}

fn run_rand_bench(
    work_dir: &Path,
    seq_mb: usize,
    rand_ios: usize,
) -> Result<(RandIoMetrics, RandIoMetrics)> {
    let rand_file_mb = seq_mb.clamp(2, 64);
    let total_bytes = rand_file_mb * SEQ_BLOCK_BYTES;
    let num_blocks = (total_bytes / RAND_BLOCK_BYTES) as u64;
    let rand_path = work_dir.join("rand_4k.bin");

    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&rand_path)
            .with_context(|| format!("创建随机 I/O 测试文件失败: {}", rand_path.display()))?;
        let chunk = vec![0x5Au8; SEQ_BLOCK_BYTES];
        for _ in 0..rand_file_mb {
            f.write_all(&chunk)?;
        }
        f.sync_all()?;
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&rand_path)
        .with_context(|| format!("打开随机 I/O 测试文件失败: {}", rand_path.display()))?;

    // 4K Random Write
    let mut rng_w = XorShift64::new(0x1234_5678_9ABC_DEF0);
    let mut w_buf = [0x3Cu8; RAND_BLOCK_BYTES];
    let mut w_lat_ns = Vec::with_capacity(rand_ios);

    let t_rw_start = Instant::now();
    for i in 0..rand_ios {
        let blk = rng_w.next_u64() % num_blocks;
        let offset = blk * (RAND_BLOCK_BYTES as u64);
        w_buf[0] = (i & 0xFF) as u8;
        let t0 = Instant::now();
        file.write_all_at(&w_buf, offset)
            .with_context(|| format!("4K 随机写失败 (offset={offset})"))?;
        w_lat_ns.push(t0.elapsed().as_nanos() as u64);
    }
    let w_io_ms = t_rw_start.elapsed().as_secs_f64() * 1000.0;

    let t_wsync = Instant::now();
    file.sync_all().context("4K 随机写 sync_all 失败")?;
    let w_sync_ms = t_wsync.elapsed().as_secs_f64() * 1000.0;

    let rand_write = summarize_rand_metrics(
        rand_ios,
        w_io_ms,
        w_sync_ms,
        &mut w_lat_ns,
    );

    // 4K Random Read (best-effort drop host page cache first)
    best_effort_fadvise_dontneed(file.as_raw_fd());
    let mut rng_r = XorShift64::new(0x0FED_CBA9_8765_4321);
    let mut r_buf = [0u8; RAND_BLOCK_BYTES];
    let mut r_lat_ns = Vec::with_capacity(rand_ios);

    let t_rr_start = Instant::now();
    for _ in 0..rand_ios {
        let blk = rng_r.next_u64() % num_blocks;
        let offset = blk * (RAND_BLOCK_BYTES as u64);
        let t0 = Instant::now();
        file.read_exact_at(&mut r_buf, offset)
            .with_context(|| format!("4K 随机读失败 (offset={offset})"))?;
        r_lat_ns.push(t0.elapsed().as_nanos() as u64);
    }
    let r_io_ms = t_rr_start.elapsed().as_secs_f64() * 1000.0;
    drop(file);
    let _ = fs::remove_file(&rand_path);

    let rand_read = summarize_rand_metrics(rand_ios, r_io_ms, 0.0, &mut r_lat_ns);
    Ok((rand_write, rand_read))
}

fn run_meta_bench(
    work_dir: &Path,
    meta_files: usize,
    guard: &TempBenchDirGuard,
) -> Result<MetaBenchMetrics> {
    if meta_files == 0 {
        let t_clean = Instant::now();
        guard.cleanup_now()?;
        let cleanup_ms = t_clean.elapsed().as_secs_f64() * 1000.0;
        return Ok(MetaBenchMetrics {
            file_count: 0,
            create_ms: 0.0,
            create_files_per_sec: 0.0,
            cold_traverse_ms: 0.0,
            cold_files_per_sec: 0.0,
            hot_traverse_ms: 0.0,
            hot_files_per_sec: 0.0,
            cleanup_ms,
            cold_cache_note: "meta_files=0，已跳过小文件元数据基准".to_string(),
        });
    }

    let meta_root = work_dir.join("meta_tree");
    fs::create_dir_all(&meta_root)?;

    let per_dir = 100usize;
    let num_dirs = meta_files.div_ceil(per_dir);
    for d in 0..num_dirs {
        fs::create_dir(meta_root.join(format!("d_{d:04}")))?;
    }

    let t_create = Instant::now();
    for idx in 0..meta_files {
        let d = idx / per_dir;
        let p = meta_root
            .join(format!("d_{d:04}"))
            .join(format!("f_{idx:06}.txt"));
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&p)
            .with_context(|| format!("创建元数据测试文件失败: {}", p.display()))?;
        f.write_all(b"m")?;
    }
    let create_ms = t_create.elapsed().as_secs_f64() * 1000.0;

    // Best-effort hint on meta_root fd; note that kernel dcache cold traversal
    // requires FUSE remount (done in tests/bench.sh) or host drop_caches.
    if let Ok(dir_f) = File::open(&meta_root) {
        best_effort_fadvise_dontneed(dir_f.as_raw_fd());
    }

    let (cold_count, cold_traverse_ms) = walk_and_stat_tree(&meta_root)?;
    if cold_count != meta_files {
        bail!(
            "冷遍历文件数不匹配: expected={}, actual={}",
            meta_files,
            cold_count
        );
    }

    let (hot_count, hot_traverse_ms) = walk_and_stat_tree(&meta_root)?;
    if hot_count != meta_files {
        bail!(
            "热遍历文件数不匹配: expected={}, actual={}",
            meta_files,
            hot_count
        );
    }

    let t_clean = Instant::now();
    guard.cleanup_now()?;
    let cleanup_ms = t_clean.elapsed().as_secs_f64() * 1000.0;

    let count_f = meta_files as f64;
    Ok(MetaBenchMetrics {
        file_count: meta_files,
        create_ms,
        create_files_per_sec: safe_rate(count_f, create_ms / 1000.0),
        cold_traverse_ms,
        cold_files_per_sec: safe_rate(count_f, cold_traverse_ms / 1000.0),
        hot_traverse_ms,
        hot_files_per_sec: safe_rate(count_f, hot_traverse_ms / 1000.0),
        cleanup_ms,
        cold_cache_note: "单进程模式已调用 posix_fadvise(DONTNEED)；如需清空内核 dcache 实测跨 VM 冷遍历，请配合重新挂载 FUSE 或宿主机 drop_caches".to_string(),
    })
}

fn walk_and_stat_tree(root: &Path) -> Result<(usize, f64)> {
    let t0 = Instant::now();
    let mut stack = vec![root.to_path_buf()];
    let mut file_count = 0usize;

    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)
            .with_context(|| format!("读取目录失败: {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .with_context(|| format!("stat 失败: {}", path.display()))?;
            if meta.is_dir() {
                stack.push(path);
            } else {
                let _ = meta.len();
                file_count += 1;
            }
        }
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok((file_count, elapsed_ms))
}

fn summarize_rand_metrics(
    ios: usize,
    io_ms: f64,
    fsync_ms: f64,
    latencies_ns: &mut [u64],
) -> RandIoMetrics {
    latencies_ns.sort_unstable();
    let total_ns: u128 = latencies_ns.iter().map(|&v| v as u128).sum();
    let mean_us = if latencies_ns.is_empty() {
        0.0
    } else {
        (total_ns as f64) / (latencies_ns.len() as f64) / 1000.0
    };
    let p50_us = percentile_ns(latencies_ns, 50.0) / 1000.0;
    let p99_us = percentile_ns(latencies_ns, 99.0) / 1000.0;
    let total_ms = io_ms + fsync_ms;

    RandIoMetrics {
        ios,
        block_bytes: RAND_BLOCK_BYTES,
        io_ms,
        fsync_ms,
        total_ms,
        iops: safe_rate(ios as f64, io_ms / 1000.0),
        iops_with_fsync: safe_rate(ios as f64, total_ms / 1000.0),
        mean_us,
        p50_us,
        p99_us,
    }
}

fn percentile_ns(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * (pct / 100.0)).ceil() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64
}

fn safe_rate(amount: f64, secs: f64) -> f64 {
    if secs <= 0.0 {
        0.0
    } else {
        amount / secs
    }
}

fn best_effort_fadvise_dontneed(fd: i32) {
    unsafe {
        let _ = libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

fn build_baseline_rows(
    seq_write: &SeqIoMetrics,
    seq_read: &SeqIoMetrics,
    rand_write: &RandIoMetrics,
    rand_read: &RandIoMetrics,
    meta: &MetaBenchMetrics,
) -> Vec<BaselineComparisonRow> {
    vec![
        BaselineComparisonRow {
            dimension: "1 MiB 顺序写（含 fsync）".to_string(),
            measured: format!(
                "{:.1} MB/s (缓冲 {:.1} MB/s, fsync {:.1} ms)",
                seq_write.mb_per_sec_with_fsync, seq_write.mb_per_sec, seq_write.fsync_ms
            ),
            plan_target: ">= 800 MB/s (NVMe/内存盘后端 85%-95%)".to_string(),
            status: if seq_write.mb_per_sec_with_fsync >= 800.0 {
                "达标"
            } else {
                "已实测"
            }
            .to_string(),
        },
        BaselineComparisonRow {
            dimension: "1 MiB 顺序读".to_string(),
            measured: format!("{:.1} MB/s", seq_read.mb_per_sec),
            plan_target: ">= 800 MB/s (NVMe/内存盘后端 85%-95%)".to_string(),
            status: if seq_read.mb_per_sec >= 800.0 {
                "达标"
            } else {
                "已实测"
            }
            .to_string(),
        },
        BaselineComparisonRow {
            dimension: "4 KiB 随机写".to_string(),
            measured: format!(
                "{:.0} IOPS (含 sync {:.0} IOPS, p50={:.1}us, p99={:.1}us)",
                rand_write.iops, rand_write.iops_with_fsync, rand_write.p50_us, rand_write.p99_us
            ),
            plan_target: "开启 WritebackCache 较同步直写提升 >= 10x".to_string(),
            status: "已实测".to_string(),
        },
        BaselineComparisonRow {
            dimension: "4 KiB 随机读".to_string(),
            measured: format!(
                "{:.0} IOPS (p50={:.1}us, p99={:.1}us)",
                rand_read.iops, rand_read.p50_us, rand_read.p99_us
            ),
            plan_target: "高并发低延迟 (io_uring/多队列池化)".to_string(),
            status: "已实测".to_string(),
        },
        BaselineComparisonRow {
            dimension: format!("{} 小文件创建", meta.file_count),
            measured: format!(
                "{:.1} ms ({:.0} files/s)",
                meta.create_ms, meta.create_files_per_sec
            ),
            plan_target: "并发元数据池加速创建".to_string(),
            status: "已实测".to_string(),
        },
        BaselineComparisonRow {
            dimension: format!("{} 小文件冷/热遍历", meta.file_count),
            measured: format!(
                "首次 {:.1} ms ({:.0} f/s) / 热遍历 {:.1} ms ({:.0} f/s)",
                meta.cold_traverse_ms,
                meta.cold_files_per_sec,
                meta.hot_traverse_ms,
                meta.hot_files_per_sec
            ),
            plan_target: "热遍历命中 dcache 达到毫秒级 (0 次跨 VM 请求)".to_string(),
            status: if meta.hot_traverse_ms < 1000.0 {
                "达标"
            } else {
                "已实测"
            }
            .to_string(),
        },
    ]
}

/// Formats `BenchReport` as a clean Chinese comparison table including `docs/plan.md` §9 reference column.
#[allow(dead_code)]
pub fn format_bench_report(report: &BenchReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "anymacfs 本地存储基准测试报告\n\
         挂载路径: {}\n\
         参数配置: seq_mb={} MiB, rand_ios={}, meta_files={}, 总耗时={:.1} ms\n\n",
        report.mount_point.display(),
        report.seq_mb,
        report.rand_ios,
        report.meta_files,
        report.total_elapsed_ms
    ));

    out.push_str("| 测试维度 | 实测结果 | docs/plan.md 第9节参考目标 | 状态 |\n");
    out.push_str("|---|---|---|---|\n");
    for row in &report.baselines {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            row.dimension, row.measured, row.plan_target, row.status
        ));
    }

    out.push_str(&format!(
        "\n延迟与吞吐明细:\n\
         - 1 MiB 顺序写: 缓冲写入 {:.1} ms ({:.1} MB/s), fsync {:.1} ms, 含 fsync {:.1} MB/s\n\
         - 1 MiB 顺序读: {:.1} ms ({:.1} MB/s)\n\
         - 4 KiB 随机写: {:.0} IOPS (含末尾 sync {:.0} IOPS), mean={:.1}us, p50={:.1}us, p99={:.1}us\n\
         - 4 KiB 随机读: {:.0} IOPS, mean={:.1}us, p50={:.1}us, p99={:.1}us\n\
         - 元数据清理耗时: {:.1} ms\n\
         - 缓存提示: {}\n",
        report.seq_write.io_ms,
        report.seq_write.mb_per_sec,
        report.seq_write.fsync_ms,
        report.seq_write.mb_per_sec_with_fsync,
        report.seq_read.io_ms,
        report.seq_read.mb_per_sec,
        report.rand_write.iops,
        report.rand_write.iops_with_fsync,
        report.rand_write.mean_us,
        report.rand_write.p50_us,
        report.rand_write.p99_us,
        report.rand_read.iops,
        report.rand_read.mean_us,
        report.rand_read.p50_us,
        report.rand_read.p99_us,
        report.meta.cleanup_ms,
        report.meta.cold_cache_note
    ));
    out
}

#[allow(dead_code)]
pub fn print_bench_report(report: &BenchReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        print!("{}", format_bench_report(report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_bench_smoke_under_repo_tmp() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-bench")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let opts = BenchOptions {
            mount_point: dir.clone(),
            seq_mb: 4,
            rand_ios: 128,
            meta_files: 120,
            json: false,
        };

        let report = run_local_bench(&opts).expect("run_local_bench smoke failed");
        assert_eq!(report.seq_mb, 4);
        assert_eq!(report.rand_ios, 128);
        assert_eq!(report.meta_files, 120);
        assert!(report.seq_write.mb_per_sec > 0.0);
        assert!(report.seq_write.mb_per_sec_with_fsync > 0.0);
        assert!(report.seq_read.mb_per_sec > 0.0);
        assert!(report.rand_write.iops > 0.0);
        assert!(report.rand_read.iops > 0.0);
        assert!(report.rand_write.p99_us >= report.rand_write.p50_us);
        assert!(report.rand_read.p99_us >= report.rand_read.p50_us);
        assert_eq!(report.meta.file_count, 120);
        assert!(report.meta.create_files_per_sec > 0.0);
        assert!(report.meta.hot_files_per_sec > 0.0);
        assert!(!report.baselines.is_empty());

        let json_str = serde_json::to_string_pretty(&report).unwrap();
        assert!(json_str.contains("seq_write"));
        assert!(json_str.contains("rand_read"));

        let table = format_bench_report(&report);
        assert!(table.contains("docs/plan.md 第9节参考目标"));
        assert!(table.contains("1 MiB 顺序写"));

        // Verify temporary bench subdir was cleaned up
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftover.is_empty(), "leftover bench files: {:?}", leftover);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_bench_rejects_missing_mount_point() {
        let missing = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/nonexistent-bench-dir-xyz");
        let opts = BenchOptions {
            mount_point: missing,
            seq_mb: 1,
            rand_ios: 16,
            meta_files: 10,
            json: false,
        };
        assert!(run_local_bench(&opts).is_err());
    }
}
