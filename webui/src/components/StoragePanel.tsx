import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api, ApiError } from '../api';
import type {
  ApfsSnapshotInfo,
  BusyProcessInfo,
  DiskEntry,
  DisksResponse,
  MountRequest,
  StatusResponse,
  UsageResponse,
} from '../types';
import { formatBytes, normalizeFsLabel } from '../utils';
import { CopyButton } from './CopyButton';
import {
  IconAlert,
  IconCamera,
  IconCheck,
  IconClock,
  IconDisk,
  IconEject,
  IconExternal,
  IconFolder,
  IconLock,
  IconRefresh,
  IconShield,
  IconSliders,
  IconUnlock,
  IconZap,
} from './Icons';

interface StoragePanelProps {
  status: StatusResponse | null;
  onRefreshStatus: () => Promise<void>;
  onOpenFinder: (subpath?: string) => void;
  advancedMode: boolean;
}

export const StoragePanel: React.FC<StoragePanelProps> = ({
  status,
  onRefreshStatus,
  onOpenFinder,
  advancedMode,
}) => {
  const [disksData, setDisksData] = useState<DisksResponse | null>(null);
  const [disksLoading, setDisksLoading] = useState(false);
  const [disksError, setDisksError] = useState<string | null>(null);
  const [showSystemDisks, setShowSystemDisks] = useState(false);
  const [showImagePicker, setShowImagePicker] = useState(false);

  const [usage, setUsage] = useState<UsageResponse | null>(null);

  // Quick consumer options
  const [readOnly, setReadOnly] = useState(false);
  const [imagePathInput, setImagePathInput] = useState('');

  // Inline FileVault unlock prompt on a specific disk card before mounting
  const [inlineUnlockTarget, setInlineUnlockTarget] = useState<string | null>(null);
  const [inlinePassphrase, setInlinePassphrase] = useState('');

  // Advanced form state (hidden unless advancedMode is toggled)
  const [target, setTarget] = useState('');
  const [mountPoint, setMountPoint] = useState('');
  const [ignorePermissions, setIgnorePermissions] = useState(true);
  const [puid, setPuid] = useState('0');
  const [pgid, setPgid] = useState('0');
  const [volume, setVolume] = useState('');
  const [passphrase, setPassphrase] = useState('');
  const [keyFile, setKeyFile] = useState('');
  const [fastBoot, setFastBoot] = useState(true);
  const [macosVersion, setMacosVersion] = useState('sequoia');
  const [diskBus, setDiskBus] = useState('auto');

  const formTouched = useRef(false);
  const formInitialized = useRef(false);

  const [mountBusy, setMountBusy] = useState(false);
  const [unmountBusy, setUnmountBusy] = useState(false);
  const [busyProcesses, setBusyProcesses] = useState<BusyProcessInfo[]>([]);
  const [safeEjectedBanner, setSafeEjectedBanner] = useState(false);
  const [actionMsg, setActionMsg] = useState<{ type: 'ok' | 'err' | 'warn'; text: string } | null>(
    null
  );

  // Locked state FileVault unlock form (passphrase never persisted)
  const [unlockDevice, setUnlockDevice] = useState('');
  const [unlockPassphrase, setUnlockPassphrase] = useState('');
  const [unlockBusy, setUnlockBusy] = useState(false);

  // Logs drawer (advanced)
  const [showLogs, setShowLogs] = useState(false);
  const [logs, setLogs] = useState<string[]>([]);
  const [logsLoading, setLogsLoading] = useState(false);

  // Idle Auto-Sleep & Hot Wake
  const [idleTimeoutSecs, setIdleTimeoutSecs] = useState<number>(0);
  const [idleSaving, setIdleSaving] = useState(false);
  const [wakeBusy, setWakeBusy] = useState(false);

  // Hotplug banner dismissal
  const [dismissedHotplug, setDismissedHotplug] = useState<string | null>(null);

  // APFS local snapshots (advanced)
  const [selectedSnapDev, setSelectedSnapDev] = useState('');
  const [snapshots, setSnapshots] = useState<ApfsSnapshotInfo[]>([]);
  const [snapshotsLoading, setSnapshotsLoading] = useState(false);
  const [snapshotsError, setSnapshotsError] = useState<string | null>(null);
  const [newSnapName, setNewSnapName] = useState('');
  const [snapCreateBusy, setSnapCreateBusy] = useState(false);
  const [snapMountBusy, setSnapMountBusy] = useState(false);

  const stateLower = (status?.state || 'idle').toLowerCase();
  const isMounted = stateLower === 'mounted';
  const isLocked = stateLower === 'locked';
  const isBooting = stateLower === 'booting';
  const isUnmounting = stateLower === 'unmounting';
  const isBusyTransition = isBooting || isUnmounting;
  const canMount = stateLower === 'idle' || stateLower === 'error';
  const isNative = status?.runtime_mode === 'native';

  useEffect(() => {
    if (!status || formInitialized.current || formTouched.current) return;
    formInitialized.current = true;
    if (status.mount_point) setMountPoint(status.mount_point);
    setPuid(String(status.puid));
    setPgid(String(status.pgid));
    if (status.macos_version) setMacosVersion(status.macos_version);
    if (status.disk_bus) setDiskBus(status.disk_bus);
    if (typeof status.fast_boot === 'boolean') setFastBoot(status.fast_boot);
  }, [status]);

  const scanDisks = useCallback(async () => {
    setDisksLoading(true);
    setDisksError(null);
    try {
      const res = await api.getDisks();
      setDisksData(res);
    } catch (err) {
      setDisksError(err instanceof Error ? err.message : '扫描磁盘失败');
    } finally {
      setDisksLoading(false);
    }
  }, []);

  const fetchUsage = useCallback(async () => {
    try {
      const res = await api.getUsage();
      setUsage(res);
    } catch {
      // ignore
    }
  }, []);

  const fetchLogs = useCallback(async () => {
    setLogsLoading(true);
    try {
      const res = await api.getLogs(120);
      setLogs(res.lines || []);
    } catch (err) {
      setLogs([`[日志获取失败] ${err instanceof Error ? err.message : String(err)}`]);
    } finally {
      setLogsLoading(false);
    }
  }, []);

  useEffect(() => {
    void scanDisks();
    void fetchUsage();
  }, [scanDisks, fetchUsage]);

  useEffect(() => {
    void fetchUsage();
  }, [status?.state, status?.mount_point, status?.read_only, fetchUsage]);

  useEffect(() => {
    if (showLogs && advancedMode) {
      void fetchLogs();
    }
  }, [showLogs, advancedMode, status?.state, fetchLogs]);

  useEffect(() => {
    if (typeof status?.idle_timeout_secs === 'number') {
      setIdleTimeoutSecs(status.idle_timeout_secs);
    }
  }, [status?.idle_timeout_secs]);

  useEffect(() => {
    if (status?.recent_hotplug && status.recent_hotplug !== dismissedHotplug) {
      void scanDisks();
    }
  }, [status?.recent_hotplug, dismissedHotplug, scanDisks]);

  useEffect(() => {
    if (isMounted) {
      setSafeEjectedBanner(false);
      setBusyProcesses([]);
    }
  }, [isMounted]);

  const apfsVolumes = useMemo(
    () =>
      (status?.volumes ?? []).filter((v) =>
        (v.fs_type || '').toLowerCase().includes('apfs')
      ),
    [status?.volumes]
  );

  useEffect(() => {
    if (!isMounted || apfsVolumes.length === 0) {
      if (!isMounted) {
        setSnapshots([]);
        setSnapshotsError(null);
      }
      return;
    }
    if (!selectedSnapDev || !apfsVolumes.some((v) => v.dev === selectedSnapDev)) {
      setSelectedSnapDev(apfsVolumes[0].dev);
    }
  }, [isMounted, apfsVolumes, selectedSnapDev]);

  const fetchSnapshots = useCallback(async (dev: string) => {
    if (!dev) return;
    setSnapshotsLoading(true);
    setSnapshotsError(null);
    try {
      const res = await api.listSnapshots(dev);
      setSnapshots(res.snapshots || []);
    } catch (err) {
      setSnapshotsError(err instanceof Error ? err.message : '查询 APFS 快照失败');
    } finally {
      setSnapshotsLoading(false);
    }
  }, []);

  useEffect(() => {
    if (advancedMode && isMounted && selectedSnapDev) {
      void fetchSnapshots(selectedSnapDev);
    }
  }, [advancedMode, isMounted, selectedSnapDev, status?.active_snapshot, fetchSnapshots]);

  const lockedVolumes = useMemo(
    () => (status?.volumes ?? []).filter((v) => v.locked),
    [status?.volumes]
  );

  useEffect(() => {
    if (lockedVolumes.length > 0 && !lockedVolumes.some((v) => v.dev === unlockDevice)) {
      setUnlockDevice(lockedVolumes[0].dev);
    }
  }, [lockedVolumes, unlockDevice]);

  // Sort & filter disks: hide Linux system disks by default, prioritize Apple & USB drives
  const { visibleDisks, hiddenSystemCount } = useMemo(() => {
    const all = disksData?.disks ?? [];
    const sysCount = all.filter((d) => d.is_system_disk).length;
    const filtered = showSystemDisks ? all : all.filter((d) => !d.is_system_disk);
    const sorted = [...filtered].sort((a, b) => {
      const score = (d: DiskEntry) =>
        (d.has_apple_fs ? 100 : 0) +
        (d.usb_external ? 30 : 0) +
        (d.removable ? 15 : 0) -
        (d.is_system_disk ? 200 : 0);
      return score(b) - score(a);
    });
    return { visibleDisks: sorted, hiddenSystemCount: sysCount };
  }, [disksData?.disks, showSystemDisks]);

  const startMount = async (
    targetPath: string,
    opts?: {
      readOnlyOverride?: boolean;
      passphraseOverride?: string | null;
      advancedOverrides?: boolean;
    }
  ) => {
    const trimmedTarget = targetPath.trim();
    if (!trimmedTarget) {
      setActionMsg({ type: 'err', text: '请先选择要挂载的硬盘或镜像路径。' });
      return;
    }

    setMountBusy(true);
    setActionMsg(null);
    setSafeEjectedBanner(false);
    setBusyProcesses([]);

    try {
      const payload: MountRequest = {
        target: trimmedTarget,
        read_only: opts?.readOnlyOverride ?? readOnly,
        fast_boot: opts?.advancedOverrides ? fastBoot : true,
      };
      if (opts?.passphraseOverride) {
        payload.passphrase = opts.passphraseOverride;
      }
      if (opts?.advancedOverrides) {
        const parsedPuid = Number.parseInt(puid, 10);
        const parsedPgid = Number.parseInt(pgid, 10);
        if (mountPoint.trim()) payload.mount_point = mountPoint.trim();
        payload.ignore_permissions = ignorePermissions;
        if (Number.isFinite(parsedPuid)) payload.puid = parsedPuid;
        if (Number.isFinite(parsedPgid)) payload.pgid = parsedPgid;
        if (volume.trim()) payload.volume = volume.trim();
        if (keyFile.trim()) payload.key_file = keyFile.trim();
        payload.macos_version = macosVersion;
        payload.disk_bus = diskBus;
      }

      await api.mount(payload);
      setInlineUnlockTarget(null);
      setInlinePassphrase('');
      await onRefreshStatus();
    } catch (err) {
      const msg =
        err instanceof ApiError
          ? err.message
          : err instanceof Error
            ? err.message
            : '挂载请求失败';
      setActionMsg({ type: 'err', text: msg });
    } finally {
      setMountBusy(false);
    }
  };

  const handleQuickDiskClick = (disk: DiskEntry) => {
    const hasEncrypted = disk.partitions?.some((p) => p.encrypted);
    if (hasEncrypted && inlineUnlockTarget !== disk.path) {
      setInlineUnlockTarget(disk.path);
      setInlinePassphrase('');
      return;
    }
    const secret = inlinePassphrase;
    setInlinePassphrase('');
    void startMount(disk.path, {
      readOnlyOverride: readOnly || Boolean(disk.read_only),
      passphraseOverride: secret || null,
    });
  };

  const handleAdvancedMountSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const secret = passphrase;
    setPassphrase('');
    await startMount(target, {
      readOnlyOverride: readOnly,
      passphraseOverride: secret || null,
      advancedOverrides: true,
    });
  };

  const handleUnlockSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const dev = (unlockDevice || lockedVolumes[0]?.dev || '').trim();
    const secret = unlockPassphrase;
    setUnlockPassphrase('');

    if (!dev || !secret) {
      setActionMsg({ type: 'err', text: '请输入 FileVault 解锁密码。' });
      return;
    }

    setUnlockBusy(true);
    setActionMsg(null);
    try {
      const res = await api.unlock({ device: dev, passphrase: secret });
      setActionMsg({
        type: 'ok',
        text: res.message || '密码验证通过，正在打开加密硬盘...',
      });
      await onRefreshStatus();
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '密码错误或解锁失败，请重试',
      });
    } finally {
      setUnlockBusy(false);
    }
  };

  const handleUnmount = async (force: boolean) => {
    setUnmountBusy(true);
    setActionMsg(null);
    setBusyProcesses([]);
    try {
      const res = await api.unmount({ force, stop_vm: true });
      if (res.ok) {
        setSafeEjectedBanner(true);
        if (res.warnings && res.warnings.length > 0) {
          setActionMsg({ type: 'warn', text: `提示：${res.warnings.join('；')}` });
        }
      }
      await onRefreshStatus();
      await scanDisks();
    } catch (err) {
      if (err instanceof ApiError && err.code === 'mount_busy' && err.busyProcesses?.length) {
        setBusyProcesses(err.busyProcesses);
      } else {
        setActionMsg({
          type: 'err',
          text: err instanceof Error ? err.message : '安全弹出失败',
        });
      }
    } finally {
      setUnmountBusy(false);
    }
  };

  const handleOpenSystemFolder = async (subpath?: string) => {
    setActionMsg(null);
    try {
      await api.openSystemFolder(subpath);
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '无法打开系统文件管理器',
      });
    }
  };

  const handleIdleTimeoutChange = async (nextSecs: number) => {
    setIdleSaving(true);
    setActionMsg(null);
    try {
      const res = await api.setIdleSettings(nextSecs);
      setIdleTimeoutSecs(res.idle_timeout_secs);
      setActionMsg({
        type: 'ok',
        text:
          res.idle_timeout_secs === 0
            ? '已关闭空闲自动休眠'
            : `已将空闲自动休眠设为 ${Math.round(res.idle_timeout_secs / 60)} 分钟`,
      });
      await onRefreshStatus();
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '更新空闲自动休眠设置失败',
      });
    } finally {
      setIdleSaving(false);
    }
  };

  const handleWake = async () => {
    setWakeBusy(true);
    setActionMsg(null);
    try {
      await api.wake();
      await onRefreshStatus();
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '热唤醒挂载失败',
      });
    } finally {
      setWakeBusy(false);
    }
  };

  const handleCreateSnapshot = async (e: React.FormEvent) => {
    e.preventDefault();
    const dev = selectedSnapDev || apfsVolumes[0]?.dev || '';
    const name = newSnapName.trim();
    if (!dev || !name) return;
    setSnapCreateBusy(true);
    setActionMsg(null);
    try {
      const res = await api.createSnapshot({ device: dev, snapshot_name: name });
      setNewSnapName('');
      setActionMsg({ type: 'ok', text: `已创建本地快照：${res.snapshot_name}` });
      await fetchSnapshots(dev);
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '创建快照失败',
      });
    } finally {
      setSnapCreateBusy(false);
    }
  };

  const handleMountSnapshot = async (snapshotName: string | null) => {
    setSnapMountBusy(true);
    setActionMsg(null);
    try {
      const dev = selectedSnapDev || apfsVolumes[0]?.dev || null;
      await api.mountSnapshot({ device: dev, snapshot_name: snapshotName });
      await onRefreshStatus();
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '切换快照视图失败',
      });
    } finally {
      setSnapMountBusy(false);
    }
  };

  const effectiveMountPoint = status?.mount_point || usage?.mount_point || mountPoint || '~/MacDrives';
  const effectiveReadOnly = status?.read_only ?? readOnly;
  const effectiveVolumes = status?.volumes ?? [];

  const stagePct = status?.stage_pct ?? (isUnmounting ? 45 : 35);
  const stageDetail =
    status?.stage_detail ||
    (isUnmounting
      ? '正在将缓存数据安全刷入物理硬盘并断电保护，请勿拔出数据线...'
      : status?.snapshot_cached
        ? '正在通过极速快照连接 Mac 硬盘（约 1~2 秒）...'
        : '正在初始化苹果原版驱动引擎，请稍候...');

  const isFirstTimeSetup =
    isBooting &&
    (!status?.snapshot_cached ||
      status?.stage === 'downloading_recovery' ||
      status?.stage === 'building_snapshot');

  return (
    <div className="page-stack">
      {status?.kvm_available === false && (
        <div className="alert alert-warn">
          <IconAlert size={16} />
          <div>
            <strong>当前环境未启用 KVM 硬件加速（/dev/kvm 不可访问）</strong>
            <div>
              请在终端执行 <code>sudo usermod -aG kvm $USER</code> 并重新登录，或使用{' '}
              <code>sudo ./anymacfs</code> 运行。
            </div>
          </div>
        </div>
      )}

      {safeEjectedBanner && stateLower === 'idle' && (
        <div className="alert alert-success safe-eject-banner">
          <IconCheck size={18} />
          <div>
            <strong>硬盘已安全弹出，现在可以放心拔下数据线</strong>
            <div className="muted-text">所有文件缓存已完整写入物理硬盘并完成断电保护。</div>
          </div>
          <button
            type="button"
            className="btn btn-ghost btn-xs alert-close"
            onClick={() => setSafeEjectedBanner(false)}
          >
            知道了
          </button>
        </div>
      )}

      {actionMsg && (
        <div
          className={`alert ${
            actionMsg.type === 'ok'
              ? 'alert-success'
              : actionMsg.type === 'warn'
                ? 'alert-warn'
                : 'alert-danger'
          }`}
        >
          <IconAlert size={16} />
          <span>{actionMsg.text}</span>
          <button
            type="button"
            className="btn btn-ghost btn-xs alert-close"
            onClick={() => setActionMsg(null)}
          >
            关闭
          </button>
        </div>
      )}

      {/* Safe-Eject Busy Process Guard Alert */}
      {busyProcesses.length > 0 && (
        <section className="card card-warn">
          <div className="card-header">
            <div className="title-with-icon">
              <IconAlert size={18} />
              <div>
                <h2 className="card-title">硬盘正在被其他程序使用，已暂停安全弹出</h2>
                <p className="card-subtitle">
                  为防止文件损坏，请先关闭下方正在访问硬盘目录的窗口或程序，再点击重试弹出。
                </p>
              </div>
            </div>
          </div>
          <div className="busy-proc-list">
            {busyProcesses.map((p) => (
              <span key={p.pid} className="pill pill-warn mono">
                {p.comm} (PID {p.pid})
              </span>
            ))}
          </div>
          <div className="btn-row" style={{ marginTop: 12 }}>
            <button
              type="button"
              className="btn btn-primary btn-sm"
              disabled={unmountBusy}
              onClick={() => void handleUnmount(false)}
            >
              我已关闭程序，重试安全弹出
            </button>
            <button
              type="button"
              className="btn btn-danger-outline btn-xs"
              disabled={unmountBusy}
              onClick={() => void handleUnmount(true)}
            >
              仍要强制断开（可能导致未保存修改丢失）
            </button>
            <button
              type="button"
              className="btn btn-ghost btn-xs"
              onClick={() => setBusyProcesses([])}
            >
              取消
            </button>
          </div>
        </section>
      )}

      {/* Hotplug Notification */}
      {status?.recent_hotplug && status.recent_hotplug !== dismissedHotplug && canMount && (
        <div className="alert alert-info">
          <IconDisk size={16} />
          <span>检测到新接入的外部硬盘，已自动刷新设备列表。</span>
          <div className="btn-row alert-close">
            <button
              type="button"
              className="btn btn-primary btn-xs"
              onClick={() => void scanDisks()}
            >
              刷新列表
            </button>
            <button
              type="button"
              className="btn btn-ghost btn-xs"
              onClick={() => setDismissedHotplug(status.recent_hotplug || null)}
            >
              忽略
            </button>
          </div>
        </div>
      )}

      {/* Idle Auto-Sleep Hot Wake Card */}
      {status?.auto_slept && stateLower === 'idle' && (
        <div className="alert alert-info">
          <IconZap size={16} />
          <div>
            <strong>已自动休眠省电并释放内存</strong>
            <div className="muted-text">
              长时间未读写已自动安全卸载硬盘，点击右侧按钮 1~2 秒即可快速唤醒恢复。
            </div>
          </div>
          <button
            type="button"
            className="btn btn-primary btn-sm alert-close"
            onClick={handleWake}
            disabled={wakeBusy}
          >
            <IconZap size={14} />
            <span>{wakeBusy ? '正在唤醒...' : '一键唤醒硬盘'}</span>
          </button>
        </div>
      )}

      {status?.error && (
        <div className="alert alert-danger">
          <IconAlert size={16} />
          <span>{status.error}</span>
        </div>
      )}

      {/* Live Boot / First-Time Setup / Unmount Progress Card */}
      {isBusyTransition && (
        <section className="card progress-hero-card">
          <div className="card-header">
            <div className="title-with-icon">
              <IconRefresh size={18} className="spin" />
              <div>
                <h2 className="card-title">
                  {isUnmounting
                    ? '正在安全弹出硬盘...'
                    : isFirstTimeSetup
                      ? '首次初始化苹果原版驱动引擎'
                      : '正在极速连接 Mac 硬盘...'}
                </h2>
                <p className="card-subtitle">{stageDetail}</p>
              </div>
            </div>
            <span className="mono muted-text">{stagePct}%</span>
          </div>

          <div className="progress-track progress-track-lg">
            <div className="progress-fill" style={{ width: `${stagePct}%` }} />
          </div>

          {isFirstTimeSetup && (
            <div className="setup-steps-row">
              <span className={`setup-step ${stagePct >= 18 ? 'active' : ''}`}>
                1. 获取苹果官方驱动镜像
              </span>
              <span className={`setup-step ${stagePct >= 48 ? 'active' : ''}`}>
                2. 构建 1 秒极速启动快照
              </span>
              <span className={`setup-step ${stagePct >= 88 ? 'active' : ''}`}>
                3. 挂载 Mac 硬盘
              </span>
            </div>
          )}
          {isFirstTimeSetup && (
            <p className="muted-text" style={{ margin: '10px 0 0' }}>
              仅首次使用需要约 1 分钟完成初始化与本地缓存，今后每次插盘仅需 1~2 秒即可打开。
            </p>
          )}
        </section>
      )}

      {/* Pure FileVault Unlock Card */}
      {isLocked && (
        <section className="card card-warn">
          <div className="card-header">
            <div className="title-with-icon">
              <IconLock size={18} />
              <div>
                <h2 className="card-title">该 Mac 硬盘已开启 FileVault 加密保护</h2>
                <p className="card-subtitle">
                  请输入您在 macOS 中设置的磁盘密码进行解锁（密码仅用于本次解锁，绝不保存或记录）。
                </p>
              </div>
            </div>
            <button
              type="button"
              className="btn btn-secondary btn-sm"
              disabled={unmountBusy}
              onClick={() => void handleUnmount(true)}
            >
              取消并弹出
            </button>
          </div>

          <form onSubmit={handleUnlockSubmit} className="unlock-inline-form">
            {(lockedVolumes.length > 1 || advancedMode) && (
              <div className="field">
                <label htmlFor="unlock-device">加密卷</label>
                {lockedVolumes.length > 0 ? (
                  <select
                    id="unlock-device"
                    className="input"
                    value={unlockDevice}
                    onChange={(e) => setUnlockDevice(e.target.value)}
                  >
                    {lockedVolumes.map((v) => (
                      <option key={v.dev} value={v.dev}>
                        {v.name || '加密卷'}
                        {v.capacity_bytes ? ` (${formatBytes(v.capacity_bytes)})` : ''}
                        {advancedMode ? ` · ${v.dev}` : ''}
                      </option>
                    ))}
                  </select>
                ) : (
                  <input
                    id="unlock-device"
                    className="input mono"
                    value={unlockDevice}
                    onChange={(e) => setUnlockDevice(e.target.value)}
                    placeholder="disk2s1"
                    required
                  />
                )}
              </div>
            )}
            <div className="field field-grow">
              <label htmlFor="unlock-passphrase">
                {lockedVolumes.length === 1 && lockedVolumes[0].name
                  ? `「${lockedVolumes[0].name}」解锁密码`
                  : 'FileVault 密码'}
              </label>
              <input
                id="unlock-passphrase"
                type="password"
                className="input"
                value={unlockPassphrase}
                onChange={(e) => setUnlockPassphrase(e.target.value)}
                placeholder="输入密码后按回车解锁"
                autoComplete="off"
                autoFocus
                required
              />
            </div>
            <div className="field field-btn">
              <button type="submit" className="btn btn-primary" disabled={unlockBusy}>
                <IconUnlock size={15} />
                <span>{unlockBusy ? '正在解锁...' : '解锁并打开硬盘'}</span>
              </button>
            </div>
          </form>
        </section>
      )}

      {/* Active Mounted Drive Hero Card */}
      {isMounted && (
        <section className="card card-highlight">
          <div className="card-header">
            <div className="title-with-icon">
              <IconDisk size={20} />
              <div>
                <h2 className="card-title">Mac 硬盘已就绪</h2>
                <p className="card-subtitle">
                  {effectiveReadOnly
                    ? '当前处于只读保护模式（仅可浏览与拷出资料，原盘绝对安全）'
                    : '已通过苹果原版驱动连接，可安全读写文件。拔出数据线前请务必点击「安全弹出」。'}
                </p>
              </div>
            </div>

            <div className="btn-row">
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => onOpenFinder('/')}
              >
                <IconFolder size={16} />
                <span>浏览与管理文件 (Finder)</span>
              </button>

              {status?.desktop_gui && (
                <button
                  type="button"
                  className="btn btn-secondary"
                  onClick={() => void handleOpenSystemFolder('/')}
                >
                  <IconExternal size={15} />
                  <span>在系统文件管理器中打开</span>
                </button>
              )}

              <button
                type="button"
                className="btn btn-danger"
                disabled={unmountBusy}
                onClick={() => void handleUnmount(false)}
              >
                <IconEject size={16} />
                <span>{unmountBusy ? '正在安全弹出...' : '安全弹出硬盘'}</span>
              </button>
            </div>
          </div>

          {status?.active_snapshot && (
            <div className="alert alert-warn snapshot-banner">
              <IconCamera size={15} />
              <span>
                当前正在只读查看本地时间快照：<strong>{status.active_snapshot}</strong>
              </span>
              <button
                type="button"
                className="btn btn-primary btn-xs alert-close"
                disabled={snapMountBusy || unmountBusy}
                onClick={() => void handleMountSnapshot(null)}
              >
                切回实时可读写卷
              </button>
            </div>
          )}

          {/* Friendly Volume Cards */}
          <div className="volume-card-grid">
            {effectiveVolumes.map((vol, idx) => {
              const cap = vol.capacity_bytes ?? 0;
              const free = vol.free_bytes ?? 0;
              const used = cap > 0 && free <= cap ? cap - free : 0;
              const usedPct = cap > 0 ? Math.min(100, Math.round((used / cap) * 100)) : 0;
              const subpath = vol.mount_subpath || '/';
              return (
                <div key={`${vol.dev}-${vol.uuid || idx}`} className="volume-card">
                  <div className="volume-card-top">
                    <div>
                      <div className="volume-card-title">{vol.name || 'Mac 数据卷'}</div>
                      <div className="badge-group" style={{ marginTop: 4 }}>
                        <span className="pill">{normalizeFsLabel(vol.fs_type)}</span>
                        {effectiveReadOnly ? (
                          <span className="pill pill-warn">只读保护</span>
                        ) : (
                          <span className="pill pill-success">可读写</span>
                        )}
                        {vol.encrypted && <span className="pill pill-info">FileVault 已解锁</span>}
                      </div>
                    </div>
                    <button
                      type="button"
                      className="btn btn-secondary btn-xs"
                      onClick={() => onOpenFinder(subpath)}
                    >
                      打开此卷
                    </button>
                  </div>

                  {cap > 0 && (
                    <div style={{ marginTop: 10 }}>
                      <div className="cap-text mono">
                        可用 {formatBytes(free)} / 共 {formatBytes(cap)}（已用 {usedPct}%）
                      </div>
                      <div className="progress-track">
                        <div className="progress-fill" style={{ width: `${usedPct}%` }} />
                      </div>
                    </div>
                  )}
                </div>
              );
            })}
          </div>

          {/* Concise Local Path Strip */}
          <div className="mount-path-strip">
            <span className="muted-text">
              {isNative ? '本机访问目录：' : '容器挂载目录（Docker）：'}
            </span>
            <code className="mono">{effectiveMountPoint}</code>
            <CopyButton text={effectiveMountPoint} />
          </div>
        </section>
      )}

      {/* Consumer Disk Picker Card (shown prominently when idle/error) */}
      {canMount && (
        <section className="card">
          <div className="card-header">
            <div className="title-with-icon">
              <IconDisk size={18} />
              <div>
                <h2 className="card-title">选择要连接的 Mac 硬盘</h2>
                <p className="card-subtitle">
                  {status?.snapshot_cached
                    ? '极速启动引擎已就绪，点击「一键挂载」约 1~2 秒即可读写文件。'
                    : '插入 Mac 移动硬盘或 U 盘后自动识别；首次使用将自动下载苹果官方驱动（约 1 分钟）。'}
                </p>
              </div>
            </div>

            <div className="btn-row">
              <label className="ro-pill-toggle" title="仅读取与拷出资料，在三层完全禁止任何写入">
                <input
                  type="checkbox"
                  checked={readOnly}
                  onChange={(e) => setReadOnly(e.target.checked)}
                />
                <IconShield size={14} />
                <span>只读保护模式</span>
              </label>

              <button
                type="button"
                className="btn btn-secondary btn-sm"
                onClick={() => void scanDisks()}
                disabled={disksLoading}
              >
                <IconRefresh size={14} className={disksLoading ? 'spin' : ''} />
                <span>{disksLoading ? '扫描中...' : '刷新硬盘'}</span>
              </button>
            </div>
          </div>

          {disksError && (
            <div className="alert alert-danger" style={{ marginBottom: 12 }}>
              <IconAlert size={15} />
              <span>{disksError}</span>
            </div>
          )}

          {!disksLoading && visibleDisks.length === 0 ? (
            <div className="empty-box consumer-empty-disks">
              <IconDisk size={28} />
              <p style={{ margin: '8px 0 4px', fontWeight: 600, color: 'var(--text-main)' }}>
                暂未检测到外接 Mac 硬盘
              </p>
              <p className="muted-text" style={{ margin: 0 }}>
                请将您的 Mac 移动硬盘（APFS / HFS+ / FileVault）插入电脑 USB 接口，系统会自动发现。
              </p>
            </div>
          ) : (
            <div className="disk-list">
              {visibleDisks.map((disk) => {
                const isEncrypted = disk.partitions?.some((p) => p.encrypted);
                const hostConflictBlocked = Boolean(disk.mounted_on_host) && !readOnly;
                const systemBlocked = Boolean(disk.is_system_disk);
                const mountDisabled = mountBusy || hostConflictBlocked || systemBlocked;
                const showInlinePw = inlineUnlockTarget === disk.path;

                const appleParts = (disk.partitions ?? []).filter(
                  (p) =>
                    (p.fs_type || '').toLowerCase().includes('apfs') ||
                    (p.fs_type || '').toLowerCase().includes('hfs')
                );

                return (
                  <div
                    key={disk.path}
                    className={`disk-item consumer-disk-card ${disk.has_apple_fs ? 'has-apple' : ''}`}
                  >
                    <div className="disk-item-top">
                      <div className="consumer-disk-info">
                        <div className="consumer-disk-title-row">
                          <strong className="consumer-disk-name">
                            {disk.model?.trim() || '外接存储设备'}
                          </strong>
                          <span className="disk-size mono">{formatBytes(disk.size_bytes)}</span>
                          {disk.has_apple_fs && (
                            <span className="pill pill-success">Mac 硬盘</span>
                          )}
                          {isEncrypted && (
                            <span className="pill pill-warn">
                              <IconLock size={11} /> FileVault 加密
                            </span>
                          )}
                          {disk.usb_external && <span className="pill pill-info">USB 外置</span>}
                          {disk.is_system_disk && (
                            <span className="pill pill-danger">本机系统盘（已锁定保护）</span>
                          )}
                          {disk.mounted_on_host && !disk.is_system_disk && (
                            <span className="pill pill-warn">系统已挂载</span>
                          )}
                        </div>

                        <div className="consumer-disk-meta">
                          {appleParts.length > 0 && (
                            <span>
                              包含卷：
                              {appleParts
                                .map(
                                  (p) =>
                                    `${p.name || normalizeFsLabel(p.fs_type)} (${formatBytes(p.size_bytes)})`
                                )
                                .join(' · ')}
                            </span>
                          )}
                          <span className="muted-mono">{disk.path}</span>
                        </div>

                        {hostConflictBlocked && !systemBlocked && (
                          <div className="disk-safety-hint">
                            该硬盘有分区正在被本机系统占用：请先在系统文件管理器中卸载该分区，或开启右上角「只读保护模式」。
                          </div>
                        )}
                      </div>

                      <div className="btn-row">
                        <button
                          type="button"
                          className={`btn ${disk.has_apple_fs ? 'btn-primary' : 'btn-secondary'} btn-sm`}
                          disabled={mountDisabled}
                          onClick={() => handleQuickDiskClick(disk)}
                        >
                          {isEncrypted ? (
                            <>
                              <IconLock size={14} />
                              <span>{readOnly ? '只读解锁挂载' : '解锁并挂载'}</span>
                            </>
                          ) : (
                            <span>{readOnly ? '只读安全挂载' : '一键挂载'}</span>
                          )}
                        </button>
                      </div>
                    </div>

                    {showInlinePw && (
                      <form
                        className="inline-card-unlock"
                        onSubmit={(e) => {
                          e.preventDefault();
                          const secret = inlinePassphrase;
                          setInlinePassphrase('');
                          void startMount(disk.path, {
                            readOnlyOverride: readOnly || Boolean(disk.read_only),
                            passphraseOverride: secret || null,
                          });
                        }}
                      >
                        <input
                          type="password"
                          className="input"
                          value={inlinePassphrase}
                          onChange={(e) => setInlinePassphrase(e.target.value)}
                          placeholder="输入 FileVault 解锁密码（也可留空稍后输入）"
                          autoComplete="off"
                          autoFocus
                        />
                        <button type="submit" className="btn btn-primary btn-sm" disabled={mountBusy}>
                          确认挂载
                        </button>
                        <button
                          type="button"
                          className="btn btn-ghost btn-sm"
                          onClick={() => setInlineUnlockTarget(null)}
                        >
                          取消
                        </button>
                      </form>
                    )}
                  </div>
                );
              })}
            </div>
          )}

          {/* Subtle footer tools: open local image file & reveal system disks */}
          <div className="disk-list-footer">
            <button
              type="button"
              className="btn btn-ghost btn-xs"
              onClick={() => setShowImagePicker((v) => !v)}
            >
              <IconFolder size={13} />
              <span>{showImagePicker ? '收起镜像挂载' : '挂载本地镜像文件 (.img / .dmg / .qcow2)'}</span>
            </button>

            {hiddenSystemCount > 0 && (
              <label className="finder-hidden-toggle">
                <input
                  type="checkbox"
                  checked={showSystemDisks}
                  onChange={(e) => setShowSystemDisks(e.target.checked)}
                />
                <span>显示本机系统盘（已安全隐藏 {hiddenSystemCount} 块）</span>
              </label>
            )}
          </div>

          {showImagePicker && (
            <form
              className="inline-card-unlock"
              onSubmit={(e) => {
                e.preventDefault();
                void startMount(imagePathInput, { readOnlyOverride: readOnly });
              }}
            >
              <input
                className="input mono"
                value={imagePathInput}
                onChange={(e) => setImagePathInput(e.target.value)}
                placeholder="输入本机磁盘镜像路径，例如 /disks/mac_backup.img"
                required
              />
              <button type="submit" className="btn btn-primary btn-sm" disabled={mountBusy}>
                {readOnly ? '只读挂载镜像' : '挂载镜像'}
              </button>
            </form>
          )}
        </section>
      )}

      {/* Compact Power / Idle Protection Card */}
      <section className="card">
        <div className="card-header idle-card-header">
          <div className="title-with-icon">
            <IconClock size={18} />
            <div>
              <h2 className="card-title">空闲自动休眠护盘</h2>
              <p className="card-subtitle">
                长时间没有文件读写时自动安全落盘并释放内存，下次使用时一键 1~2 秒热唤醒。
              </p>
            </div>
          </div>
          <div className="idle-select-wrap">
            <select
              id="idle-timeout-select"
              aria-label="空闲休眠时间"
              className="input input-compact"
              value={String(idleTimeoutSecs)}
              disabled={idleSaving}
              onChange={(e) => void handleIdleTimeoutChange(Number(e.target.value))}
            >
              <option value="0">不自动休眠</option>
              <option value="300">闲置 5 分钟</option>
              <option value="900">闲置 15 分钟</option>
              <option value="1800">闲置 30 分钟</option>
            </select>
          </div>
        </div>
      </section>

      {/* Advanced / Developer Mode Sections (Hidden by default for consumer simplicity) */}
      {advancedMode && (
        <>
          {isMounted && (apfsVolumes.length > 0 || Boolean(status?.active_snapshot)) && (
            <section className="card">
              <div className="card-header">
                <div className="title-with-icon">
                  <IconCamera size={18} />
                  <div>
                    <h2 className="card-title">APFS 本地快照（高级）</h2>
                    <p className="card-subtitle">查看、创建或只读切换 APFS 时间快照。</p>
                  </div>
                </div>
                <button
                  type="button"
                  className="btn btn-secondary btn-xs"
                  disabled={snapshotsLoading || !selectedSnapDev}
                  onClick={() => void fetchSnapshots(selectedSnapDev)}
                >
                  <IconRefresh size={13} className={snapshotsLoading ? 'spin' : ''} />
                  <span>刷新快照</span>
                </button>
              </div>

              <form onSubmit={handleCreateSnapshot} className="snapshot-create-form">
                <div className="field field-grow">
                  <label htmlFor="new-snapshot-name">新建快照名称</label>
                  <input
                    id="new-snapshot-name"
                    className="input mono"
                    value={newSnapName}
                    onChange={(e) => setNewSnapName(e.target.value)}
                    placeholder="例如 backup_2026"
                    disabled={Boolean(status?.active_snapshot) || effectiveReadOnly || snapCreateBusy}
                  />
                </div>
                <div className="field field-btn">
                  <button
                    type="submit"
                    className="btn btn-primary btn-sm"
                    disabled={
                      Boolean(status?.active_snapshot) ||
                      effectiveReadOnly ||
                      snapCreateBusy ||
                      !newSnapName.trim()
                    }
                  >
                    {snapCreateBusy ? '创建中...' : '创建快照'}
                  </button>
                </div>
              </form>

              {snapshotsError && (
                <div className="alert alert-danger snapshot-alert">
                  <IconAlert size={15} />
                  <span>{snapshotsError}</span>
                </div>
              )}

              {snapshots.length === 0 ? (
                <div className="empty-box">当前 APFS 卷暂无本地快照。</div>
              ) : (
                <div className="table-wrap">
                  <table className="data-table">
                    <thead>
                      <tr>
                        <th>快照名称</th>
                        <th>UUID</th>
                        <th>XID</th>
                        <th>操作</th>
                      </tr>
                    </thead>
                    <tbody>
                      {snapshots.map((snap) => {
                        const isActiveSnap = status?.active_snapshot === snap.name;
                        return (
                          <tr key={snap.name}>
                            <td className="mono">{snap.name}</td>
                            <td className="mono muted-text">{snap.uuid || '-'}</td>
                            <td className="mono muted-text">
                              {typeof snap.xid === 'number' ? snap.xid : '-'}
                            </td>
                            <td>
                              {isActiveSnap ? (
                                <button
                                  type="button"
                                  className="btn btn-secondary btn-xs"
                                  disabled={snapMountBusy || unmountBusy}
                                  onClick={() => void handleMountSnapshot(null)}
                                >
                                  切回实时卷
                                </button>
                              ) : (
                                <button
                                  type="button"
                                  className="btn btn-primary btn-xs"
                                  disabled={snapMountBusy || unmountBusy}
                                  onClick={() => void handleMountSnapshot(snap.name)}
                                >
                                  只读挂载
                                </button>
                              )}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              )}
            </section>
          )}

          {/* Custom Mount Form for Power Users */}
          <section className="card">
            <div className="card-header">
              <div className="title-with-icon">
                <IconSliders size={18} />
                <div>
                  <h2 className="card-title">自定义底层挂载参数（高级）</h2>
                  <p className="card-subtitle">
                    自定义挂载点、指定单卷、总线类型、macOS 版本与密钥文件路径。
                  </p>
                </div>
              </div>
            </div>

            <form onSubmit={handleAdvancedMountSubmit} className="form-grid">
              <div className="field col-span-2">
                <label htmlFor="mount-target">目标设备或镜像路径 (TARGET)</label>
                <input
                  id="mount-target"
                  className="input mono"
                  value={target}
                  onChange={(e) => setTarget(e.target.value)}
                  placeholder="/dev/sdb 或 /disks/test.img"
                  required
                />
              </div>

              <div className="field">
                <label htmlFor="mount-point">挂载点 (MOUNT_POINT)</label>
                <input
                  id="mount-point"
                  className="input mono"
                  value={mountPoint}
                  onChange={(e) => {
                    formTouched.current = true;
                    setMountPoint(e.target.value);
                  }}
                />
              </div>

              <div className="field">
                <label htmlFor="mount-volume">指定卷名 / UUID (VOLUME，可选)</label>
                <input
                  id="mount-volume"
                  className="input"
                  value={volume}
                  onChange={(e) => setVolume(e.target.value)}
                  placeholder="留空自动挂载所有数据卷"
                />
              </div>

              <div className="field">
                <label htmlFor="mount-macos">macOS Recovery 版本</label>
                <select
                  id="mount-macos"
                  className="input"
                  value={macosVersion}
                  onChange={(e) => {
                    formTouched.current = true;
                    setMacosVersion(e.target.value);
                  }}
                >
                  <option value="sequoia">macOS Sequoia (15)</option>
                  <option value="sonoma">macOS Sonoma (14)</option>
                  <option value="ventura">macOS Ventura (13)</option>
                </select>
              </div>

              <div className="field">
                <label htmlFor="mount-bus">磁盘总线 (DISK_BUS)</label>
                <select
                  id="mount-bus"
                  className="input"
                  value={diskBus}
                  onChange={(e) => {
                    formTouched.current = true;
                    setDiskBus(e.target.value);
                  }}
                >
                  <option value="auto">auto（自动最优）</option>
                  <option value="nvme">nvme</option>
                  <option value="virtio-blk">virtio-blk</option>
                  <option value="sata">sata</option>
                  <option value="usb">usb</option>
                </select>
              </div>

              <div className="switch-row col-span-2">
                <label className="switch-item">
                  <input
                    type="checkbox"
                    checked={readOnly}
                    onChange={(e) => setReadOnly(e.target.checked)}
                  />
                  <span>
                    <strong>只读保护 (READ_ONLY)</strong>
                    <small>三层硬件/系统/FUSE 禁写</small>
                  </span>
                </label>

                <label className="switch-item">
                  <input
                    type="checkbox"
                    checked={ignorePermissions}
                    onChange={(e) => setIgnorePermissions(e.target.checked)}
                  />
                  <span>
                    <strong>映射本机用户权限</strong>
                    <small>映射为下方 PUID / PGID</small>
                  </span>
                </label>

                <label className="switch-item">
                  <input
                    type="checkbox"
                    checked={fastBoot}
                    onChange={(e) => {
                      formTouched.current = true;
                      setFastBoot(e.target.checked);
                    }}
                  />
                  <span>
                    <strong>极速快照启动 (FAST_BOOT)</strong>
                    <small>默认开启，1~2 秒热恢复</small>
                  </span>
                </label>
              </div>

              {ignorePermissions && (
                <>
                  <div className="field">
                    <label htmlFor="mount-puid">PUID</label>
                    <input
                      id="mount-puid"
                      type="number"
                      min={0}
                      className="input mono"
                      value={puid}
                      onChange={(e) => {
                        formTouched.current = true;
                        setPuid(e.target.value);
                      }}
                    />
                  </div>
                  <div className="field">
                    <label htmlFor="mount-pgid">PGID</label>
                    <input
                      id="mount-pgid"
                      type="number"
                      min={0}
                      className="input mono"
                      value={pgid}
                      onChange={(e) => {
                        formTouched.current = true;
                        setPgid(e.target.value);
                      }}
                    />
                  </div>
                </>
              )}

              <div className="field">
                <label htmlFor="mount-passphrase">FileVault 密码（可选）</label>
                <input
                  id="mount-passphrase"
                  type="password"
                  className="input"
                  value={passphrase}
                  onChange={(e) => setPassphrase(e.target.value)}
                  autoComplete="new-password"
                />
              </div>

              <div className="field">
                <label htmlFor="mount-keyfile">密钥文件路径 (KEY_FILE，可选)</label>
                <input
                  id="mount-keyfile"
                  className="input mono"
                  value={keyFile}
                  onChange={(e) => setKeyFile(e.target.value)}
                />
              </div>

              <div className="form-actions col-span-2">
                <div className="spacer" />
                <button
                  type="submit"
                  className="btn btn-primary"
                  disabled={mountBusy || isBusyTransition || !canMount}
                >
                  {mountBusy ? '提交中...' : '按高级参数挂载'}
                </button>
              </div>
            </form>
          </section>

          {/* Runtime Logs */}
          <section className="card">
            <div className="card-header">
              <div>
                <h2 className="card-title">运行日志（已脱敏）</h2>
                <p className="card-subtitle">查看 QEMU 与 macOS 引擎调试输出。</p>
              </div>
              <div className="btn-row">
                {showLogs && (
                  <button
                    type="button"
                    className="btn btn-secondary btn-xs"
                    onClick={() => void fetchLogs()}
                    disabled={logsLoading}
                  >
                    刷新日志
                  </button>
                )}
                <button
                  type="button"
                  className="btn btn-secondary btn-xs"
                  onClick={() => setShowLogs((v) => !v)}
                >
                  {showLogs ? '收起日志' : '展开日志'}
                </button>
              </div>
            </div>
            {showLogs && (
              <pre className="log-viewer mono">
                {logs.length > 0 ? logs.join('\n') : '暂无日志输出。'}
              </pre>
            )}
          </section>
        </>
      )}
    </div>
  );
};
