import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api, ApiError } from '../api';
import type {
  ApfsSnapshotInfo,
  DiskEntry,
  DisksResponse,
  MountRequest,
  StatusResponse,
  UsageCommand,
  UsageResponse,
} from '../types';
import { formatBytes, normalizeFsLabel } from '../utils';
import { CopyButton } from './CopyButton';
import {
  IconAlert,
  IconCamera,
  IconClock,
  IconDisk,
  IconEject,
  IconFolder,
  IconLock,
  IconRefresh,
  IconShield,
  IconUnlock,
  IconZap,
} from './Icons';

interface StoragePanelProps {
  status: StatusResponse | null;
  onRefreshStatus: () => Promise<void>;
}

export const StoragePanel: React.FC<StoragePanelProps> = ({ status, onRefreshStatus }) => {
  const [disksData, setDisksData] = useState<DisksResponse | null>(null);
  const [disksLoading, setDisksLoading] = useState(false);
  const [disksError, setDisksError] = useState<string | null>(null);

  const [usage, setUsage] = useState<UsageResponse | null>(null);

  // Mount form state
  const [target, setTarget] = useState('');
  const [mountPoint, setMountPoint] = useState('/mnt/apfs');
  const [readOnly, setReadOnly] = useState(false);
  const [ignorePermissions, setIgnorePermissions] = useState(true);
  const [puid, setPuid] = useState('0');
  const [pgid, setPgid] = useState('0');
  const [volume, setVolume] = useState('');
  const [passphrase, setPassphrase] = useState('');
  const [keyFile, setKeyFile] = useState('');
  const [fastBoot, setFastBoot] = useState(false);
  const [macosVersion, setMacosVersion] = useState('sequoia');
  const [diskBus, setDiskBus] = useState('auto');

  const formTouched = useRef(false);
  const formInitialized = useRef(false);

  const [mountBusy, setMountBusy] = useState(false);
  const [unmountBusy, setUnmountBusy] = useState(false);
  const [actionMsg, setActionMsg] = useState<{ type: 'ok' | 'err' | 'warn'; text: string } | null>(
    null
  );

  // Separate FileVault unlock form for Locked state (passphrase never persisted)
  const [unlockDevice, setUnlockDevice] = useState('');
  const [unlockPassphrase, setUnlockPassphrase] = useState('');
  const [unlockBusy, setUnlockBusy] = useState(false);

  // Logs drawer
  const [showLogs, setShowLogs] = useState(false);
  const [logs, setLogs] = useState<string[]>([]);
  const [logsLoading, setLogsLoading] = useState(false);

  // Idle Auto-Sleep & Hot Wake
  const [idleTimeoutSecs, setIdleTimeoutSecs] = useState<number>(0);
  const [idleSaving, setIdleSaving] = useState(false);
  const [wakeBusy, setWakeBusy] = useState(false);

  // Hotplug banner dismissal
  const [dismissedHotplug, setDismissedHotplug] = useState<string | null>(null);

  // APFS local snapshots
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
  const isBooting = stateLower === 'booting' || stateLower === 'unmounting';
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
      // Usage may be unavailable when unauthenticated before token entry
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
  }, [status?.state, status?.mount_point, status?.read_only, status?.puid, status?.pgid, fetchUsage]);

  useEffect(() => {
    if (showLogs) {
      void fetchLogs();
    }
  }, [showLogs, status?.state, fetchLogs]);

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
    if (isMounted && selectedSnapDev) {
      void fetchSnapshots(selectedSnapDev);
    }
  }, [isMounted, selectedSnapDev, status?.active_snapshot, fetchSnapshots]);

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
            : `已将空闲自动休眠设为 ${Math.round(res.idle_timeout_secs / 60) || res.idle_timeout_secs}${
                res.idle_timeout_secs >= 60 && res.idle_timeout_secs % 60 === 0 ? ' 分钟' : ' 秒'
              }`,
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
      const res = await api.wake();
      setActionMsg({
        type: 'ok',
        text: res.message || '正在热唤醒挂载，请稍候...',
      });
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
    if (!dev || !name) {
      setActionMsg({ type: 'err', text: '请选择 APFS 卷并输入快照名称。' });
      return;
    }
    setSnapCreateBusy(true);
    setActionMsg(null);
    try {
      const res = await api.createSnapshot({ device: dev, snapshot_name: name });
      setNewSnapName('');
      setActionMsg({
        type: 'ok',
        text: `已创建 APFS 本地快照：${res.snapshot_name} (${res.dev_id})`,
      });
      await fetchSnapshots(dev);
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '创建 APFS 快照失败',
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
      const res = await api.mountSnapshot({
        device: dev,
        snapshot_name: snapshotName,
      });
      setActionMsg({
        type: 'ok',
        text:
          res.message ||
          (snapshotName
            ? `正在以只读模式重新挂载快照 ${snapshotName}`
            : '正在切回实时可读写卷'),
      });
      await onRefreshStatus();
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '切换快照/实时卷失败',
      });
    } finally {
      setSnapMountBusy(false);
    }
  };

  // Pre-fill locked device if status reports a locked volume
  useEffect(() => {
    const lockedVol = status?.volumes?.find((v) => v.locked);
    if (lockedVol?.dev && !unlockDevice) {
      setUnlockDevice(lockedVol.dev);
    }
  }, [status?.volumes, unlockDevice]);

  const handleSelectDisk = (disk: DiskEntry, partName?: string | null) => {
    setTarget(disk.path);
    if (partName && !['Customer', 'Apple_APFS', 'Untitled'].includes(partName)) {
      // Only auto-hint volume if user clicked a specific named partition
      setVolume(partName);
    }
  };

  const handleMountSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmedTarget = target.trim();
    if (!trimmedTarget) {
      setActionMsg({ type: 'err', text: '请先选择或输入目标磁盘/镜像路径。' });
      return;
    }

    // Snapshot sensitive passphrase locally and wipe component state immediately
    const secretPassphrase = passphrase;
    setPassphrase('');

    setMountBusy(true);
    setActionMsg(null);

    try {
      const parsedPuid = Number.parseInt(puid, 10);
      const parsedPgid = Number.parseInt(pgid, 10);

      const payload: MountRequest = {
        target: trimmedTarget,
        mount_point: mountPoint.trim() || status?.mount_point || '/mnt/apfs',
        read_only: readOnly,
        ignore_permissions: ignorePermissions,
        puid: Number.isFinite(parsedPuid) ? parsedPuid : (status?.puid ?? 0),
        pgid: Number.isFinite(parsedPgid) ? parsedPgid : (status?.pgid ?? 0),
        volume: volume.trim() ? volume.trim() : null,
        passphrase: secretPassphrase ? secretPassphrase : null,
        key_file: keyFile.trim() ? keyFile.trim() : null,
        fast_boot: fastBoot,
        macos_version: macosVersion,
        disk_bus: diskBus,
      };

      const res = await api.mount(payload);
      setActionMsg({
        type: 'ok',
        text: res.message || `已提交挂载任务（当前状态：${res.state || 'booting'}）`,
      });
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

  const handleUnlockSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const dev = unlockDevice.trim();
    const secret = unlockPassphrase;
    setUnlockPassphrase('');

    if (!dev || !secret) {
      setActionMsg({ type: 'err', text: '请输入待解锁设备标识（如 disk2s1）与 FileVault 密码。' });
      return;
    }

    setUnlockBusy(true);
    setActionMsg(null);
    try {
      const res = await api.unlock({ device: dev, passphrase: secret });
      setActionMsg({
        type: 'ok',
        text: res.message || `卷 ${dev} 解锁成功`,
      });
      await onRefreshStatus();
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : 'FileVault 解锁失败，请重试',
      });
    } finally {
      setUnlockBusy(false);
    }
  };

  const handleUnmount = async (force: boolean) => {
    setUnmountBusy(true);
    setActionMsg(null);
    try {
      const res = await api.unmount({ force, stop_vm: true });
      const warnSuffix =
        res.warnings && res.warnings.length > 0 ? `（提示：${res.warnings.join('；')}）` : '';
      setActionMsg({
        type: res.warnings && res.warnings.length > 0 ? 'warn' : 'ok',
        text: (res.message || '安全弹出完成，可安全拔出硬盘') + warnSuffix,
      });
      await onRefreshStatus();
      await scanDisks();
    } catch (err) {
      setActionMsg({
        type: 'err',
        text: err instanceof Error ? err.message : '安全弹出失败',
      });
    } finally {
      setUnmountBusy(false);
    }
  };

  // Compute effective host mount paths & commands combining status + usage
  const effectiveMountPoint = status?.mount_point || usage?.mount_point || mountPoint || '/mnt/apfs';
  const effectiveReadOnly = status?.read_only ?? usage?.read_only ?? readOnly;
  const effectiveIgnorePerms =
    status?.ignore_permissions ?? usage?.ignore_permissions ?? ignorePermissions;
  const effectivePuid = status?.puid ?? usage?.puid ?? Number(puid || 0);
  const effectivePgid = status?.pgid ?? usage?.pgid ?? Number(pgid || 0);
  const effectiveVolumes = status?.volumes ?? [];

  const volumeHostPaths = useMemo(() => {
    const base = effectiveMountPoint.replace(/\/+$/, '') || status?.mount_point || '/mnt/apfs';
    if (effectiveVolumes.length === 0) {
      return [{ name: '默认挂载根目录', path: base, readOnly: effectiveReadOnly }];
    }
    return effectiveVolumes.map((vol) => {
      const sub = (vol.mount_subpath || '/').trim();
      const fullPath =
        sub === '/' || sub === ''
          ? base
          : `${base}${sub.startsWith('/') ? sub : `/${sub}`}`;
      return {
        name: vol.name || vol.dev,
        path: fullPath,
        readOnly: effectiveReadOnly,
      };
    });
  }, [effectiveMountPoint, effectiveVolumes, effectiveReadOnly, status?.mount_point]);

  const primaryHostPath = volumeHostPaths[0]?.path || effectiveMountPoint;

  const hostCommands = useMemo<UsageCommand[]>(() => {
    if (usage?.commands && usage.commands.length > 0) {
      return usage.commands;
    }
    const base = effectiveMountPoint.replace(/\/+$/, '') || status?.mount_point || '/mnt/apfs';
    const common = [
      {
        label_zh: '查看挂载目录与权限',
        command: `ls -la ${primaryHostPath}`,
      },
      {
        label_zh: '查看所有已挂载卷与剩余容量',
        command: `df -hT ${base}`,
      },
      {
        label_zh: '使用 rsync 安全同步文件',
        command: `rsync -avh --progress ./data/ ${primaryHostPath}/`,
      },
    ];
    if (isNative) {
      return [
        ...common,
        {
          label_zh: '安全卸载并退出 VM',
          command: 'anymacfs unmount',
        },
      ];
    }
    return [
      ...common,
      {
        label_zh: 'Docker 宿主机目录传播 (:rshared)',
        command: `docker run --rm -it --device /dev/kvm --device /dev/fuse --device /dev/net/tun --cap-add SYS_ADMIN --cap-add NET_ADMIN -v ${base}:${base}:rshared -v /cache:/cache anymacfs`,
      },
    ];
  }, [usage?.commands, effectiveMountPoint, primaryHostPath, isNative, status?.mount_point]);

  return (
    <div className="page-stack">
      {status?.kvm_available === false && (
        <div className="alert alert-warn">
          <IconAlert size={16} />
          <div>
            <strong>/dev/kvm 不可用或当前用户无读写权限</strong>
            <div>
              无法启用 KVM 硬件加速。请检查设备权限 <code>ls -l /dev/kvm</code>，将当前用户加入{' '}
              <code>kvm</code> 组 <code>sudo usermod -aG kvm $USER</code>（重新登录后生效）或临时授权{' '}
              <code>sudo chmod 666 /dev/kvm</code>，并确认 BIOS/UEFI 已开启 <code>VT-x</code> /{' '}
              <code>AMD-V</code> 虚拟化。
            </div>
          </div>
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

      {status?.recent_hotplug && status.recent_hotplug !== dismissedHotplug && (
        <div className="alert alert-info">
          <IconDisk size={16} />
          <span>
            检测到新接入外部磁盘：<code className="mono">{status.recent_hotplug}</code>
          </span>
          <div className="btn-row alert-close">
            <button
              type="button"
              className="btn btn-primary btn-xs"
              onClick={() => {
                setTarget(status.recent_hotplug || '');
                void scanDisks();
              }}
            >
              一键选择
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

      {status?.auto_slept && stateLower === 'idle' && (
        <div className="alert alert-info">
          <IconZap size={16} />
          <div>
            <strong>已休眠释放内存</strong>
            <div>
              上次目标 <code className="mono">{status.last_target || '-'}</code>{' '}
              因空闲超时已安全卸载并停止 QEMU，点击右侧按钮可快速热唤醒恢复挂载。
            </div>
          </div>
          <button
            type="button"
            className="btn btn-primary btn-sm alert-close"
            onClick={handleWake}
            disabled={wakeBusy}
          >
            <IconZap size={14} />
            <span>{wakeBusy ? '正在热唤醒...' : '热唤醒挂载'}</span>
          </button>
        </div>
      )}

      {status?.error && (
        <div className="alert alert-danger">
          <IconAlert size={16} />
          <span>实例状态异常：{status.error}</span>
        </div>
      )}

      {/* Active Mounted Volumes & Safe Eject Banner */}
      {(isMounted || effectiveVolumes.length > 0 || stateLower === 'unmounting') && (
        <section className="card card-highlight">
          <div className="card-header">
            <div>
              <h2 className="card-title">当前已挂载卷与安全弹出</h2>
              <p className="card-subtitle">
                目标：<code className="mono">{status?.target || '-'}</code> · 挂载点：
                <code className="mono">{effectiveMountPoint}</code>
                {status?.network_mode ? ` · 传输：${status.network_mode}` : ''}
                {status?.mtu ? ` (MTU ${status.mtu})` : ''}
                {status?.disk_bus ? ` · 总线：${status.disk_bus}` : ''}
              </p>
            </div>

            <div className="btn-row">
              {status?.active_snapshot && (
                <button
                  type="button"
                  className="btn btn-primary btn-sm"
                  disabled={snapMountBusy || unmountBusy}
                  onClick={() => handleMountSnapshot(null)}
                >
                  {snapMountBusy ? '切换中...' : '切回实时卷'}
                </button>
              )}
              <button
                type="button"
                className="btn btn-danger"
                disabled={unmountBusy || stateLower === 'unmounting'}
                onClick={() => handleUnmount(false)}
              >
                <IconEject size={16} />
                <span>{unmountBusy ? '正在安全弹出...' : '安全弹出并卸载 VM'}</span>
              </button>
              <button
                type="button"
                className="btn btn-danger-outline btn-sm"
                disabled={unmountBusy}
                onClick={() => handleUnmount(true)}
                title="当有进程占用挂载点导致常规卸载超时时使用"
              >
                强制卸载
              </button>
            </div>
          </div>

          {status?.active_snapshot && (
            <div className="alert alert-warn snapshot-banner">
              <IconCamera size={15} />
              <span>
                当前已只读挂载 APFS 本地快照：<code className="mono">{status.active_snapshot}</code>
                （任何写入均返回 EROFS）。
              </span>
            </div>
          )}

          {effectiveVolumes.length > 0 && (
            <div className="table-wrap">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>卷名称</th>
                    <th>Guest 设备</th>
                    <th>文件系统 / 角色</th>
                    <th>宿主机子路径</th>
                    <th>容量与可用空间</th>
                    <th>状态</th>
                  </tr>
                </thead>
                <tbody>
                  {effectiveVolumes.map((vol, idx) => {
                    const cap = vol.capacity_bytes ?? 0;
                    const free = vol.free_bytes ?? 0;
                    const used = cap > 0 && free <= cap ? cap - free : 0;
                    const usedPct = cap > 0 ? Math.min(100, Math.round((used / cap) * 100)) : 0;
                    const sub = vol.mount_subpath || '/';
                    return (
                      <tr key={`${vol.dev}-${vol.uuid || idx}`}>
                        <td>
                          <strong>{vol.name || '未命名卷'}</strong>
                          {vol.uuid && <div className="muted-mono">{vol.uuid}</div>}
                        </td>
                        <td className="mono">{vol.dev}</td>
                        <td>
                          <span className="pill">{normalizeFsLabel(vol.fs_type)}</span>
                          {vol.role && <span className="pill pill-muted">{vol.role}</span>}
                        </td>
                        <td className="mono">{sub}</td>
                        <td>
                          {cap > 0 ? (
                            <div className="cap-cell">
                              <div className="cap-text mono">
                                可用 {formatBytes(free)} / 共 {formatBytes(cap)} ({usedPct}%)
                              </div>
                              <div className="progress-track">
                                <div className="progress-fill" style={{ width: `${usedPct}%` }} />
                              </div>
                            </div>
                          ) : (
                            <span className="muted-text">-</span>
                          )}
                        </td>
                        <td>
                          <div className="badge-group">
                            {effectiveReadOnly ? (
                              <span className="pill pill-warn">只读</span>
                            ) : (
                              <span className="pill pill-success">可读写</span>
                            )}
                            {vol.encrypted && (
                              <span className={`pill ${vol.locked ? 'pill-warn' : 'pill-info'}`}>
                                {vol.locked ? 'FileVault 已锁定' : 'FileVault 已解锁'}
                              </span>
                            )}
                          </div>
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

      {/* APFS Local Snapshots Panel */}
      {isMounted && (apfsVolumes.length > 0 || Boolean(status?.active_snapshot)) && (
        <section className="card">
          <div className="card-header">
            <div className="title-with-icon">
              <IconCamera size={18} />
              <div>
                <h2 className="card-title">APFS 本地快照</h2>
                <p className="card-subtitle">
                  列出、创建 APFS 本地快照，支持一键切换为只读快照视图或切回实时可读写卷。
                </p>
              </div>
            </div>

            <div className="btn-row">
              {apfsVolumes.length > 1 && (
                <select
                  aria-label="选择 APFS 卷"
                  className="input input-compact mono"
                  value={selectedSnapDev}
                  onChange={(e) => setSelectedSnapDev(e.target.value)}
                >
                  {apfsVolumes.map((v) => (
                    <option key={v.dev} value={v.dev}>
                      {v.name || v.dev} ({v.dev})
                    </option>
                  ))}
                </select>
              )}
              {status?.active_snapshot && (
                <button
                  type="button"
                  className="btn btn-primary btn-sm"
                  disabled={snapMountBusy || unmountBusy}
                  onClick={() => handleMountSnapshot(null)}
                >
                  {snapMountBusy ? '切换中...' : '切回实时卷'}
                </button>
              )}
              <button
                type="button"
                className="btn btn-secondary btn-sm"
                disabled={snapshotsLoading || !selectedSnapDev}
                onClick={() => fetchSnapshots(selectedSnapDev)}
              >
                <IconRefresh size={14} className={snapshotsLoading ? 'spin' : ''} />
                <span>{snapshotsLoading ? '刷新中...' : '刷新快照'}</span>
              </button>
            </div>
          </div>

          <form onSubmit={handleCreateSnapshot} className="snapshot-create-form">
            <div className="field field-grow">
              <label htmlFor="new-snapshot-name">新建本地快照名称</label>
              <input
                id="new-snapshot-name"
                className="input mono"
                value={newSnapName}
                onChange={(e) => setNewSnapName(e.target.value)}
                placeholder="例如 r3_snap_1 或 com.anymacfs.backup"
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
                title={
                  status?.active_snapshot || effectiveReadOnly
                    ? '只读模式或快照视图下无法创建新快照，请先切回实时卷'
                    : '在当前 APFS 卷创建本地快照'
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
            <div className="empty-box">
              {snapshotsLoading ? '正在加载 APFS 快照列表...' : '当前 APFS 卷暂无本地快照。'}
            </div>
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
                        <td>
                          <strong className="mono">{snap.name}</strong>
                          {isActiveSnap && (
                            <span className="pill pill-warn snapshot-active-pill">当前挂载</span>
                          )}
                        </td>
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
                              onClick={() => handleMountSnapshot(null)}
                            >
                              切回实时卷
                            </button>
                          ) : (
                            <button
                              type="button"
                              className="btn btn-primary btn-xs"
                              disabled={snapMountBusy || unmountBusy}
                              onClick={() => handleMountSnapshot(snap.name)}
                            >
                              只读挂载快照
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

      {/* Locked State Interactive Unlock Card */}
      {isLocked && (
        <section className="card card-warn">
          <div className="card-header">
            <div className="title-with-icon">
              <IconLock size={18} />
              <div>
                <h2 className="card-title">FileVault 卷解锁</h2>
                <p className="card-subtitle">
                  VM 已就绪但目标卷处于加密锁定状态。输入密码解锁后将继续挂载（密码提交后立即清空）。
                </p>
              </div>
            </div>
          </div>

          <form onSubmit={handleUnlockSubmit} className="unlock-inline-form">
            <div className="field">
              <label htmlFor="unlock-device">Guest 设备 ID</label>
              <input
                id="unlock-device"
                className="input mono"
                value={unlockDevice}
                onChange={(e) => setUnlockDevice(e.target.value)}
                placeholder="例如 disk2s1"
                required
              />
            </div>
            <div className="field field-grow">
              <label htmlFor="unlock-passphrase">FileVault 密码</label>
              <input
                id="unlock-passphrase"
                type="password"
                className="input"
                value={unlockPassphrase}
                onChange={(e) => setUnlockPassphrase(e.target.value)}
                placeholder="输入加密卷密码（绝不保存或回显）"
                autoComplete="off"
                required
              />
            </div>
            <div className="field field-btn">
              <button type="submit" className="btn btn-primary" disabled={unlockBusy}>
                <IconUnlock size={15} />
                <span>{unlockBusy ? '解锁中...' : '解锁加密卷'}</span>
              </button>
            </div>
          </form>
        </section>
      )}

      {/* Main Two-Column Grid: Left = Disk Scanner + Mount Form, Right = Host Usage */}
      <div className="grid-two-col">
        <div className="col-stack">
          {/* Disk Scanner */}
          <section className="card">
            <div className="card-header">
              <div className="title-with-icon">
                <IconDisk size={18} />
                <div>
                  <h2 className="card-title">物理块设备与镜像扫描</h2>
                  <p className="card-subtitle">
                    免启动 VM 扫描宿主机块设备与 GPT 分区，点击设备一键填入挂载目标。
                  </p>
                </div>
              </div>
              <button
                type="button"
                className="btn btn-secondary btn-sm"
                onClick={scanDisks}
                disabled={disksLoading}
              >
                <IconRefresh size={14} className={disksLoading ? 'spin' : ''} />
                <span>{disksLoading ? '扫描中...' : '扫描磁盘'}</span>
              </button>
            </div>

            {disksError && (
              <div className="alert alert-danger">
                <IconAlert size={15} />
                <span>{disksError}</span>
              </div>
            )}

            {!disksLoading && (!disksData || disksData.disks.length === 0) ? (
              <div className="empty-box">
                <p>未检测到物理磁盘设备，可在下方挂载表单手动输入镜像路径（如 <code>/disks/test.img</code>）。</p>
              </div>
            ) : (
              <div className="disk-list">
                {disksData?.disks.map((disk) => (
                  <div
                    key={disk.path}
                    className={`disk-item ${target === disk.path ? 'selected' : ''} ${
                      disk.has_apple_fs ? 'has-apple' : ''
                    }`}
                  >
                    <div className="disk-item-top">
                      <div className="disk-item-main">
                        <code className="disk-path mono">{disk.path}</code>
                        <span className="mono disk-size">{formatBytes(disk.size_bytes)}</span>
                        {disk.model && <span className="muted-text">{disk.model}</span>}
                      </div>
                      <div className="badge-group">
                        {disk.has_apple_fs && <span className="pill pill-success">含 Apple 分区</span>}
                        {disk.usb_external && <span className="pill pill-info">USB</span>}
                        {disk.is_4kn && (
                          <span
                            className="pill pill-warn"
                            title={`逻辑扇区 ${disk.logical_sector_size ?? 4096} B / 物理扇区 ${disk.physical_sector_size ?? 4096} B`}
                          >
                            4Kn
                          </span>
                        )}
                        {disk.removable && !disk.usb_external && <span className="pill">可移动</span>}
                        {disk.read_only && <span className="pill pill-warn">硬件只读</span>}
                        {disk.mounted_on_host && (
                          <span className="pill pill-danger">宿主机已挂载</span>
                        )}
                        <button
                          type="button"
                          className="btn btn-primary btn-xs"
                          onClick={() => handleSelectDisk(disk)}
                        >
                          选择此盘
                        </button>
                      </div>
                    </div>

                    {disk.partitions && disk.partitions.length > 0 && (
                      <div className="part-list">
                        {disk.partitions.map((part) => (
                          <div key={`${disk.path}-${part.index}`} className="part-row">
                            <span className="mono muted-text">#{part.index}</span>
                            <span className="part-name">{part.name || '未命名分区'}</span>
                            <span className="pill">{normalizeFsLabel(part.fs_type)}</span>
                            {part.encrypted && (
                              <span className="pill pill-warn">
                                <IconLock size={11} /> FileVault
                              </span>
                            )}
                            <span className="mono muted-text">{formatBytes(part.size_bytes)}</span>
                            <button
                              type="button"
                              className="btn btn-ghost btn-xs"
                              onClick={() => handleSelectDisk(disk, part.name)}
                            >
                              填入
                            </button>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                ))}
              </div>
            )}

            {disksData?.guest_disks &&
              ((disksData.guest_disks.containers?.length ?? 0) > 0 ||
                (disksData.guest_disks.disks?.length ?? 0) > 0) && (
                <div className="guest-disks-box">
                  <div className="section-label">macOS Guest 实时识别到的磁盘与 APFS 容器</div>

                  {disksData.guest_disks.containers &&
                    disksData.guest_disks.containers.length > 0 &&
                    disksData.guest_disks.containers.map((container, cIdx) => (
                      <div
                        key={container.uuid || container.container_dev || cIdx}
                        className="guest-disk-row"
                      >
                        <span className="mono">{container.container_dev}</span>
                        {container.physical_store && (
                          <span className="muted-mono">store: {container.physical_store}</span>
                        )}
                        <span className="mono">
                          可用 {formatBytes(container.free_bytes)} / 共{' '}
                          {formatBytes(container.capacity_bytes)}
                        </span>
                        <div className="badge-group">
                          {container.volumes?.map((vol, vIdx) => (
                            <span
                              key={vol.dev_id || vol.uuid || vIdx}
                              className={`pill ${
                                vol.locked
                                  ? 'pill-warn'
                                  : vol.encrypted
                                    ? 'pill-info'
                                    : 'pill-muted'
                              }`}
                              title={
                                vol.capacity_bytes
                                  ? `${vol.dev_id} · 可用 ${formatBytes(vol.free_bytes)} / 共 ${formatBytes(vol.capacity_bytes)}`
                                  : vol.dev_id
                              }
                            >
                              {vol.name || vol.dev_id} ({vol.dev_id} ·{' '}
                              {normalizeFsLabel(vol.fs_type)}
                              {vol.role && vol.role !== 'None' ? ` · ${vol.role}` : ''}
                              {vol.encrypted ? (vol.locked ? ' · 已锁定' : ' · 已解锁') : ''}
                              {vol.capacity_bytes ? ` · ${formatBytes(vol.capacity_bytes)}` : ''})
                            </span>
                          ))}
                        </div>
                      </div>
                    ))}

                  {disksData.guest_disks.disks &&
                    disksData.guest_disks.disks.length > 0 &&
                    disksData.guest_disks.disks.map((gd) => (
                      <div key={gd.dev_id} className="guest-disk-row">
                        <span className="mono">{gd.dev_id}</span>
                        <span>{gd.media_name || gd.protocol || ''}</span>
                        <span className="mono">{formatBytes(gd.size_bytes)}</span>
                        {gd.partitions && gd.partitions.length > 0 && (
                          <div className="badge-group">
                            {gd.partitions.map((gp, i) => (
                              <span
                                key={gp.dev_id || gp.uuid || i}
                                className={`pill ${gp.locked ? 'pill-warn' : 'pill-muted'}`}
                                title={
                                  gp.capacity_bytes
                                    ? `${gp.dev_id} · 可用 ${formatBytes(gp.free_bytes)} / 共 ${formatBytes(gp.capacity_bytes)}`
                                    : gp.dev_id
                                }
                              >
                                {gp.name || gp.dev_id} ({gp.dev_id} ·{' '}
                                {normalizeFsLabel(gp.fs_type)}
                                {gp.encrypted ? (gp.locked ? ' · 已锁定' : ' · 已加密') : ''}
                                {gp.capacity_bytes ? ` · ${formatBytes(gp.capacity_bytes)}` : ''})
                              </span>
                            ))}
                          </div>
                        )}
                      </div>
                    ))}
                </div>
              )}
          </section>

          {/* Mount Configuration Form */}
          <section className="card">
            <div className="card-header">
              <div className="title-with-icon">
                <IconShield size={18} />
                <div>
                  <h2 className="card-title">挂载与 FileVault 解锁配置</h2>
                  <p className="card-subtitle">
                    支持物理块设备与 `.img`/`.qcow2` 镜像。FileVault 密码提交后立即从内存状态清空。
                  </p>
                </div>
              </div>
            </div>

            <form onSubmit={handleMountSubmit} className="form-grid">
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
                <label htmlFor="mount-point">
                  {isNative ? '挂载点 (MOUNT_POINT)' : '容器挂载点 (MOUNT_POINT)'}
                </label>
                <input
                  id="mount-point"
                  className="input mono"
                  value={mountPoint}
                  onChange={(e) => {
                    formTouched.current = true;
                    setMountPoint(e.target.value);
                  }}
                  placeholder={status?.mount_point || '/mnt/apfs'}
                />
              </div>

              <div className="field">
                <label htmlFor="mount-volume">指定卷名 / UUID (VOLUME，可选)</label>
                <input
                  id="mount-volume"
                  className="input"
                  value={volume}
                  onChange={(e) => setVolume(e.target.value)}
                  placeholder="留空则自动挂载所有数据卷"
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
                  <option value="auto">auto（自动选择最优总线）</option>
                  <option value="nvme">nvme（高速直通）</option>
                  <option value="virtio-blk">virtio-blk</option>
                  <option value="sata">sata</option>
                  <option value="usb">usb（热插拔模式）</option>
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
                    <strong>只读隔离模式 (READ_ONLY)</strong>
                    <small>QEMU + macOS + FUSE3 三层只读写保护</small>
                  </span>
                </label>

                <label className="switch-item">
                  <input
                    type="checkbox"
                    checked={ignorePermissions}
                    onChange={(e) => setIgnorePermissions(e.target.checked)}
                  />
                  <span>
                    <strong>忽略 macOS 权限 (IGNORE_PERMISSIONS)</strong>
                    <small>映射文件属主为下方 PUID / PGID</small>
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
                    <strong>快速启动 (FAST_BOOT)</strong>
                    <small>使用快照恢复与热插拔（需已缓存快照）</small>
                  </span>
                </label>
              </div>

              {ignorePermissions && (
                <>
                  <div className="field">
                    <label htmlFor="mount-puid">映射用户 ID (PUID)</label>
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
                    <label htmlFor="mount-pgid">映射组 ID (PGID)</label>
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
                <label htmlFor="mount-passphrase">FileVault 解锁密码（可选）</label>
                <input
                  id="mount-passphrase"
                  type="password"
                  className="input"
                  value={passphrase}
                  onChange={(e) => setPassphrase(e.target.value)}
                  placeholder="仅在内存瞬时传递，提交后立即清空"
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
                  placeholder="例如 /secrets/apfs.key"
                />
              </div>

              <div className="form-actions col-span-2">
                {!canMount && (
                  <span className="muted-text">
                    当前会话处于 <code>{status?.state}</code> 状态，请先「安全弹出并卸载 VM」后再挂载新磁盘。
                  </span>
                )}
                <div className="spacer" />
                <button
                  type="submit"
                  className="btn btn-primary"
                  disabled={mountBusy || isBooting || !canMount}
                >
                  {mountBusy ? '正在提交挂载...' : '启动 VM 并挂载'}
                </button>
              </div>
            </form>
          </section>
        </div>

        {/* Right Column: Host Read/Write Usage Panel + Logs */}
        <div className="col-stack">
          <section className="card">
            <div className="card-header">
              <div className="title-with-icon">
                <IconFolder size={18} />
                <div>
                  <h2 className="card-title">{usage?.title_zh || '宿主机目录读写使用方式'}</h2>
                  <p className="card-subtitle">
                    {usage?.summary_zh ||
                      status?.host_usage_hint ||
                      (isNative
                        ? '通过 Linux 原生 FUSE3 挂载，宿主机可直接原生读写以下目录路径。'
                        : '通过 FUSE3 + :rshared 挂载传播，宿主机可直接原生读写以下目录路径。')}
                  </p>
                </div>
              </div>
            </div>

            <div className="usage-summary-grid">
              <div className="stat-box">
                <span className="stat-label">读写权限模式</span>
                <span className={`stat-value ${effectiveReadOnly ? 'text-warn' : 'text-success'}`}>
                  {effectiveReadOnly ? '只读隔离 (RO)' : '可读写 (RW)'}
                </span>
              </div>
              <div className="stat-box">
                <span className="stat-label">权限映射 (PUID : PGID)</span>
                <span className="stat-value mono">
                  {effectiveIgnorePerms
                    ? `${effectivePuid} : ${effectivePgid}`
                    : '保留 macOS 原生属主'}
                </span>
              </div>
              <div className="stat-box">
                <span className="stat-label">挂载传播方式</span>
                <span className="stat-value mono">
                  {usage?.host_propagation || (isNative ? 'direct' : 'rshared')}
                </span>
              </div>
            </div>

            <div className="section-block">
              <div className="section-label">宿主机可直接访问的目录路径</div>
              <div className="path-list">
                {volumeHostPaths.map((vp) => (
                  <div key={`${vp.name}-${vp.path}`} className="path-card">
                    <div className="path-card-meta">
                      <span className="path-vol-name">{vp.name}</span>
                      <span className={`pill ${vp.readOnly ? 'pill-warn' : 'pill-success'}`}>
                        {vp.readOnly ? '只读' : '可读写'}
                      </span>
                    </div>
                    <div className="path-card-cmd">
                      <code className="mono">{vp.path}</code>
                      <CopyButton text={vp.path} />
                    </div>
                  </div>
                ))}
              </div>
            </div>

            {usage?.notes_zh && usage.notes_zh.length > 0 && (
              <div className="section-block">
                <div className="section-label">挂载注意事项</div>
                <ul className="note-list">
                  {usage.notes_zh.map((note, idx) => (
                    <li key={idx}>{note}</li>
                  ))}
                </ul>
              </div>
            )}

            <div className="section-block">
              <div className="section-label">常用宿主机操作命令</div>
              <div className="cmd-list">
                {hostCommands.map((cmd, idx) => (
                  <div key={idx} className="cmd-box">
                    <div className="cmd-box-head">
                      <span>{cmd.label_zh || cmd.label_en || '命令示例'}</span>
                      <CopyButton text={cmd.command} />
                    </div>
                    <pre className="cmd-pre mono">{cmd.command}</pre>
                  </div>
                ))}
              </div>
            </div>
          </section>

          {/* Idle Auto-Sleep Settings Card */}
          <section className="card">
            <div className="card-header idle-card-header">
              <div className="title-with-icon">
                <IconClock size={18} />
                <div>
                  <h2 className="card-title">空闲自动休眠与内存释放</h2>
                  <p className="card-subtitle">
                    无 FUSE I/O 且无活跃网页终端达到设定时长后，自动安全卸载并停止 QEMU 释放内存，支持一键热唤醒。
                  </p>
                </div>
              </div>
              <div className="idle-select-wrap">
                <label htmlFor="idle-timeout-select" className="muted-text">
                  超时时间
                </label>
                <select
                  id="idle-timeout-select"
                  className="input input-compact"
                  value={String(idleTimeoutSecs)}
                  disabled={idleSaving}
                  onChange={(e) => handleIdleTimeoutChange(Number(e.target.value))}
                >
                  <option value="0">关闭</option>
                  <option value="300">5 分钟</option>
                  <option value="900">15 分钟</option>
                  <option value="1800">30 分钟</option>
                  {![0, 300, 900, 1800].includes(idleTimeoutSecs) && (
                    <option value={String(idleTimeoutSecs)}>
                      自定义 ({idleTimeoutSecs} 秒)
                    </option>
                  )}
                </select>
              </div>
            </div>
          </section>

          {/* Runtime Sanitized Logs */}
          <section className="card">
            <div className="card-header">
              <div>
                <h2 className="card-title">运行日志（已脱敏）</h2>
                <p className="card-subtitle">
                  {isNative
                    ? '查看宿主机运行时、QEMU 与 macOS Guest 挂载状态输出。'
                    : '查看容器、QEMU 与 macOS Guest 挂载状态输出。'}
                </p>
              </div>
              <div className="btn-row">
                {showLogs && (
                  <button
                    type="button"
                    className="btn btn-secondary btn-xs"
                    onClick={fetchLogs}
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
        </div>
      </div>
    </div>
  );
};
