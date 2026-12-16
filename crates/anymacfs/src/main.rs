mod config;
mod net;
mod qemu;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anymacfs_dmg::bootimg::{ensure_boot_img, BootImgOptions};
use anymacfs_dmg::{ensure_recovery_dmg, MacOsVersion};
use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use config::{CacheAction, Cli, Command, MountArgs, RuntimeConfig};
use qemu::QemuVm;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let (mount_args_override, is_probe_cmd) = match &cli.command {
        Some(Command::Mount(m)) => (Some(m.clone()), false),
        Some(Command::Probe(p)) => {
            let m = MountArgs {
                target: p.target.clone(),
                macos_version: p.macos_version,
                disk_bus: p.disk_bus,
                recovery_bus: p.recovery_bus,
                read_only: p.read_only,
                probe_only: true,
                ..Default::default()
            };
            (Some(m), true)
        }
        _ => (None, false),
    };

    let mut cfg = RuntimeConfig::from_env_and_cli(&cli, mount_args_override.as_ref())
        .context("解析配置失败")?;
    if is_probe_cmd {
        cfg.probe_only = true;
    }

    init_tracing(cfg.debug);

    match cli.command {
        Some(Command::Cache(cache_args)) => handle_cache(&cfg, cache_args.action).await,
        Some(Command::Probe(_)) => run_m1_probe(&cfg).await,
        Some(Command::Mount(_)) | None => {
            if cfg.probe_only {
                run_m1_probe(&cfg).await
            } else {
                handle_mount_m1(&cfg).await
            }
        }
        Some(Command::List(args)) => {
            println!(
                "anymacfs list（将在 M3 接入 sysfs + GPT 扫描，当前参数: json={}, paths={:?}）",
                args.json, args.paths
            );
            Ok(())
        }
        Some(Command::Unmount(args)) => {
            println!(
                "anymacfs unmount（将在 M2/M3 接入运行中实例控制接口，目标: {:?}）",
                args.target_or_mount
            );
            Ok(())
        }
        Some(Command::Status(_)) => {
            println!("anymacfs status（将在 M3 接入控制套接字/API 状态查询）");
            Ok(())
        }
        Some(Command::Shell(args)) => {
            println!(
                "anymacfs shell（将在 M3 接入 PTY / OP_SHELL_PTY，container={}）",
                args.container
            );
            Ok(())
        }
        Some(Command::Web(args)) => {
            println!(
                "anymacfs web（将在 M3 接入 Axum WebUI/API 服务，bind={}:{}）",
                args.bind.unwrap_or(cfg.web_bind),
                args.port.unwrap_or(cfg.web_port)
            );
            Ok(())
        }
        Some(Command::Bench(args)) => {
            println!(
                "anymacfs bench（将在 M4 接入性能基准测试套件，target={:?}）",
                args.target
            );
            Ok(())
        }
    }
}

fn init_tracing(debug: bool) {
    let default_level = if debug {
        "info,anymacfs=debug,anymacfs_dmg=debug"
    } else {
        "info"
    };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_level));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn handle_cache(cfg: &RuntimeConfig, action: CacheAction) -> Result<()> {
    match action {
        CacheAction::Status => {
            println!("缓存目录: {}", cfg.cache_dir.display());
            for ver in [
                MacOsVersion::Sequoia,
                MacOsVersion::Sonoma,
                MacOsVersion::Ventura,
            ] {
                let ver_dir = cfg.cache_dir.join(ver.as_str());
                let dmg = ver_dir.join("BaseSystem.dmg");
                let meta = ver_dir.join(".patch-meta.json");
                if dmg.is_file() {
                    let size_mb = fs::metadata(&dmg)
                        .map(|m| m.len() / (1024 * 1024))
                        .unwrap_or(0);
                    let patched = if meta.is_file() { "已打补丁" } else { "未校验元数据" };
                    println!(
                        "  - {ver}: 已缓存 ({size_mb} MiB, {patched}, {})",
                        dmg.display()
                    );
                } else {
                    println!("  - {ver}: 未缓存");
                }
            }

            let boot_img = cfg.cache_dir.join("boot.img");
            if boot_img.is_file() {
                let size_mb = fs::metadata(&boot_img)
                    .map(|m| m.len() / (1024 * 1024))
                    .unwrap_or(0);
                println!("  - OpenCore boot.img: 已缓存 ({size_mb} MiB)");
            } else {
                println!("  - OpenCore boot.img: 未构建");
            }
            Ok(())
        }
        CacheAction::Pull {
            macos_version,
            probe_only,
        } => {
            let mut pull_cfg = cfg.clone();
            if let Some(v) = macos_version {
                pull_cfg.macos_version = v.into();
            }

            info!(
                version = %pull_cfg.macos_version,
                cache_dir = %pull_cfg.cache_dir.display(),
                "拉取并校验 Apple Recovery 镜像"
            );
            let recovery = ensure_recovery_dmg(&pull_cfg.cache_dir, pull_cfg.macos_version)
                .await
                .context("拉取或修补 Recovery BaseSystem.dmg 失败")?;

            let boot_img = ensure_boot_img(&BootImgOptions {
                cache_dir: pull_cfg.cache_dir.clone(),
                opencore_dir: pull_cfg.opencore_dir(),
                config_tmpl_path: None,
                model: Some(pull_cfg.macos_version.default_model().to_string()),
                debug: pull_cfg.debug,
            })
            .context("构建 OpenCore boot.img 失败")?;

            println!(
                "缓存准备完成: version={}, dmg={}, boot_img={} (rebuilt={})",
                recovery.version,
                recovery.dmg_path.display(),
                boot_img.boot_img_path.display(),
                boot_img.rebuilt
            );

            if probe_only {
                run_m1_probe(&pull_cfg).await?;
            }
            Ok(())
        }
        CacheAction::Clear { macos_version, all } => {
            if let Some(v) = macos_version {
                let ver: MacOsVersion = v.into();
                let dir = cfg.cache_dir.join(ver.as_str());
                if dir.exists() {
                    fs::remove_dir_all(&dir)?;
                    println!("已清理 {} 缓存: {}", ver, dir.display());
                } else {
                    println!("{} 缓存不存在: {}", ver, dir.display());
                }
            } else if all {
                if cfg.cache_dir.exists() {
                    for entry in fs::read_dir(&cfg.cache_dir)? {
                        let entry = entry?;
                        let path = entry.path();
                        if path.is_dir() {
                            fs::remove_dir_all(&path)?;
                        } else {
                            fs::remove_file(&path)?;
                        }
                    }
                    println!("已清空缓存目录: {}", cfg.cache_dir.display());
                }
            } else {
                for name in ["boot.img", "boot.sig", ".tmp"] {
                    let p = cfg.cache_dir.join(name);
                    if p.is_dir() {
                        fs::remove_dir_all(&p)?;
                    } else if p.is_file() {
                        fs::remove_file(&p)?;
                    }
                }
                println!("已清理 boot.img 与临时缓存（如需清空 Recovery DMG 请加 --all 或 --macos-version）");
            }
            Ok(())
        }
    }
}

async fn handle_mount_m1(cfg: &RuntimeConfig) -> Result<()> {
    let Some(ref target) = cfg.target else {
        bail!("未指定 TARGET。M1 阶段可使用 `anymacfs probe` 或 `anymacfs mount --probe-only` 验证无头引导与 RPC 链路。");
    };
    if !Path::new(target).exists() {
        bail!("目标设备或镜像不存在: {target}");
    }

    info!(
        target = %target,
        mount_point = %cfg.mount_point.display(),
        "M1 阶段执行无头启动与磁盘枚举验证（M2 将接入 FUSE3 数据平面挂载）"
    );
    run_m1_probe(cfg).await
}

async fn run_m1_probe(cfg: &RuntimeConfig) -> Result<()> {
    let total_start = Instant::now();
    info!(
        macos = %cfg.macos_version,
        cache_dir = %cfg.cache_dir.display(),
        assets_dir = %cfg.assets_dir.display(),
        "开始 M1 无头恢复环境引导探测"
    );

    let recovery = ensure_recovery_dmg(&cfg.cache_dir, cfg.macos_version)
        .await
        .context("准备 Recovery BaseSystem.dmg 失败")?;

    let boot_img = ensure_boot_img(&BootImgOptions {
        cache_dir: cfg.cache_dir.clone(),
        opencore_dir: cfg.opencore_dir(),
        config_tmpl_path: None,
        model: Some(cfg.macos_version.default_model().to_string()),
        debug: cfg.debug,
    })
    .context("准备 OpenCore boot.img 失败")?;

    let boot_start = Instant::now();
    let mut vm = QemuVm::launch(cfg, &recovery, &boot_img)
        .await
        .context("启动无头 QEMU/KVM 失败")?;

    let ready_timeout = Duration::from_secs(150);
    let wait_res = tokio::select! {
        res = vm.wait_for_agent(ready_timeout) => Some(res),
        _ = wait_shutdown_signal() => {
            warn!("收到中断信号，正在清理 QEMU 实例");
            None
        }
    };

    let Some(wait_res) = wait_res else {
        vm.shutdown(None).await;
        bail!("引导探测被信号中断");
    };

    let (pool, ping) = match wait_res {
        Ok(ok) => ok,
        Err(err) => {
            error!(error = %err, serial_log = %vm.serial_log().display(), "等待 anymacfs-agent 就绪失败");
            vm.shutdown(None).await;
            return Err(err.into());
        }
    };

    let boot_elapsed = boot_start.elapsed();
    info!(
        boot_secs = format!("{:.2}", boot_elapsed.as_secs_f64()),
        net_mode = vm.net_mode().label(),
        mtu = ping.mtu,
        cpu_cores = ping.cpu_cores,
        kernel = %ping.kernel_release,
        agent_version = %ping.agent_version,
        "OP_AUTH + OP_PING 验证通过"
    );

    let disks = match pool.list_disks().await {
        Ok(d) => d,
        Err(err) => {
            vm.shutdown(Some(&pool)).await;
            return Err(err).context("OP_LIST_DISKS 失败");
        }
    };

    println!("=== M1 Probe 成功 ===");
    println!(
        "macOS 版本: {} | 启动耗时: {:.2}s (总耗时: {:.2}s)",
        cfg.macos_version,
        boot_elapsed.as_secs_f64(),
        total_start.elapsed().as_secs_f64()
    );
    println!(
        "网络模式: {} | Guest IP: {} | 协商 MTU: {}",
        vm.net_mode().label(),
        ping.en0_ip.as_deref().unwrap_or("unknown"),
        ping.mtu
    );
    println!(
        "Guest 信息: cpu_cores={}, ram={} MiB, kernel={}, agent={}",
        ping.cpu_cores,
        ping.ram_bytes / (1024 * 1024),
        ping.kernel_release,
        ping.agent_version
    );
    println!(
        "磁盘列表: {} 个物理盘, {} 个 APFS 容器",
        disks.disks.len(),
        disks.containers.len()
    );
    for d in &disks.disks {
        println!(
            "  - /dev/{} [{}] {} MiB ({})",
            d.dev_id,
            d.protocol,
            d.size_bytes / (1024 * 1024),
            d.media_name
        );
    }

    vm.shutdown(Some(&pool)).await;
    info!("安全关闭虚拟机完成");
    Ok(())
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
