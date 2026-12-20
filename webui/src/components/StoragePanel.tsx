import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api, ApiError } from '../api';
import type {
  ApfsSnapshotInfo,
  BusyProcessInfo,
  DiskEntry,
  DisksResponse,
  MountedDiskSessionInfo,
  MountedVolumeInfo,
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

interface EjectedNotice {
  id: string;
  label: string;
  target?: string;
  warnings?: string[];
}

interface SnapshotVolumeOption {
  key: string;
  dev: string;
  name: string;
  diskDisplayName: string;
  mountId: string;
  diskReadOnly: boolean;
  diskSnapshot?: string | null;
}

function getMountKey(m: MountedDiskSessionInfo): string {
  return m.mount_id || m.target || '__legacy__';
}

function isApfsVolume(v: MountedVolumeInfo): boolean {
  return (v.fs_type || '').toLowerCase().includes('apfs');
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

  // Per-target mount submit busy state (does not lock unrelated disks)
  const [mountBusyKeys, setMountBusyKeys] = useState<Record<string, boolean>>({});
  const [actionMsg, setActionMsg] = useState<{ type: 'ok' | 'err' | 'warn'; text: string } | null>(
    null
  );

  // Per-disk unmount / busy-process / unlock / error states
  const [unmountBusyByKey, setUnmountBusyByKey] = useState<Record<string, boolean>>({});
  const [busyProcessesByKey, setBusyProcessesByKey] = useState<Record<string, BusyProcessInfo[]>>(
    {}
  );
  const [cardErrorByKey, setCardErrorByKey] = useState<Record<string, string>>({});
  const [unlockDeviceByKey, setUnlockDeviceByKey] = useState<Record<string, string>>({});
  const [unlockPassphraseByKey, setUnlockPassphraseByKey] = useState<Record<string, string>>({});
  const [unlockBusyByKey, setUnlockBusyByKey] = useState<Record<string, boolean>>({});

  // Eject-all state & safe-to-unplug notices
  const [ejectAllBusy, setEjectAllBusy] = useState(false);
  const [ejectAllBusyProcesses, setEjectAllBusyProcesses] = useState<BusyProcessInfo[]>([]);
  const [ejectedNotices, setEjectedNotices] = useState<EjectedNotice[]>([]);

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
  const [selectedSnapKey, setSelectedSnapKey] = useState('');
  const [snapshots, setSnapshots] = useState<ApfsSnapshotInfo[]>([]);
  const [snapshotsLoading, setSnapshotsLoading] = useState(false);
  const [snapshotsError, setSnapshotsError] = useState<string | null>(null);
  const [newSnapName, setNewSnapName] = useState('');
  const [snapCreateBusy, setSnapCreateBusy] = useState(false);
  const [snapMountBusy, setSnapMountBusy] = useState(false);

  // Normalize active disks from status.mounts, falling back to legacy single-session fields
  const activeMounts = useMemo<MountedDiskSessionInfo[]>(() => {
    if (status?.mounts && status.mounts.length > 0) {
      return status.mounts.filter((m) => (m.phase || '').toLowerCase() !== 'idle');
    }
    const st = (status?.state || 'idle').toLowerCase();
    if (st !== 'idle' && status) {
      const targetPath = status.target || '';
      const displayName =
        targetPath.split('/').filter(Boolean).pop() ||
        (st === 'mounted' ? 'Mac 硬盘' : '目标硬盘');
      const lockedDevs = (status.volumes ?? []).filter((v) => v.locked).map((v) => v.dev);
      return [
        {
          mount_id: '',
          disk_bus: status.disk_bus ?? undefined,
          phase: st,
          target: targetPath,
          display_name: displayName,
          mount_point: status.mount_point || '',
          finder_root: '/',
          host_usage_hint: status.host_usage_hint ?? undefined,
          read_only: Boolean(status.read_only),
          ignore_permissions: Boolean(status.ignore_permissions),
          active_snapshot: status.active_snapshot ?? null,
          locked_devices: lockedDevs,
          stage: status.stage ?? null,
          stage_detail: status.stage_detail ?? null,
          stage_pct: status.stage_pct ?? null,
          volumes: status.volumes ?? [],
          stats: status.stats ?? { read_bytes: 0, write_bytes: 0, ops_total: 0 },
          error: status.error ?? null,
        },
      ];
    }
    return [];
  }, [status]);

  const mountedDisks = useMemo(
    () => activeMounts.filter((m) => (m.phase || '').toLowerCase() === 'mounted'),
    [activeMounts]
  );

  const activeMountByTarget = useMemo(() => {
    const map = new Map<string, MountedDiskSessionInfo>();
    for (const m of activeMounts) {
      if (m.target) {
        map.set(m.target, m);
      }
    }
    return map;
  }, [activeMounts]);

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
  }, [status?.state, mountedDisks.length, status?.mount_point, status?.read_only, fetchUsage]);

  useEffect(() => {
    if (showLogs && advancedMode) {
      void fetchLogs();
    }
  }, [showLogs, advancedMode, status?.state, activeMounts.length, fetchLogs]);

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

  // Clear stale busy process alerts for disks no longer mounted
  useEffect(() => {
    const validKeys = new Set(activeMounts.map(getMountKey));
    setBusyProcessesByKey((prev) => {
      let changed = false;
      const next: Record<string, BusyProcessInfo[]> = {};
      for (const [k, v] of Object.entries(prev)) {
        if (validKeys.has(k)) next[k] = v;
        else changed = true;
      }
      return changed ? next : prev;
    });
    if (activeMounts.length === 0) {
      setEjectAllBusyProcesses([]);
    }
  }, [activeMounts]);

  // Pre-fill locked device per locked disk card
  useEffect(() => {
    setUnlockDeviceByKey((prev) => {
      let changed = false;
      const next = { ...prev };
      for (const m of activeMounts) {
        if ((m.phase || '').toLowerCase() !== 'locked') continue;
        const key = getMountKey(m);
        const candidates = [
          ...(m.locked_devices ?? []),
          ...(m.volumes ?? []).filter((v) => v.locked).map((v) => v.dev),
        ].filter(Boolean);
        const unique = Array.from(new Set(candidates));
        if (unique.length > 0 && (!next[key] || !unique.includes(next[key]))) {
          next[key] = unique[0];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [activeMounts]);

  // APFS volumes across all mounted disks (advanced mode)
  const snapshotVolumeOptions = useMemo<SnapshotVolumeOption[]>(() => {
    const list: SnapshotVolumeOption[] = [];
    for (const m of mountedDisks) {
      for (const v of m.volumes ?? []) {
        if (!isApfsVolume(v)) continue;
        list.push({
          key: `${m.mount_id || 'legacy'}:${v.dev}`,
          dev: v.dev,
          name: v.name || 'APFS 卷',
          diskDisplayName: m.display_name || 'Mac 硬盘',
          mountId: m.mount_id,
          diskReadOnly: Boolean(v.read_only ?? m.read_only),
          diskSnapshot: m.active_snapshot ?? null,
        });
      }
    }
    return list;
  }, [mountedDisks]);

  const selectedSnapOption = useMemo(
    () =>
      snapshotVolumeOptions.find((o) => o.key === selectedSnapKey) ??
      snapshotVolumeOptions[0] ??
      null,
    [snapshotVolumeOptions, selectedSnapKey]
  );

  useEffect(() => {
    if (snapshotVolumeOptions.length === 0) {
      setSnapshots([]);
      setSnapshotsError(null);
      if (selectedSnapKey) setSelectedSnapKey('');
      return;
    }
    if (!selectedSnapKey || !snapshotVolumeOptions.some((o) => o.key === selectedSnapKey)) {
      setSelectedSnapKey(snapshotVolumeOptions[0].key);
    }
  }, [snapshotVolumeOptions, selectedSnapKey]);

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
    if (advancedMode && selectedSnapOption?.dev) {
      void fetchSnapshots(selectedSnapOption.dev);
    }
  }, [advancedMode, selectedSnapOption?.dev, selectedSnapOption?.diskSnapshot, fetchSnapshots]);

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
      busyKey?: string;
      readOnlyOverride?: boolean;
      passphraseOverride?: string | null;
      advancedOverrides?: boolean;
    }
  ): Promise<boolean> => {
    const trimmedTarget = targetPath.trim();
    if (!trimmedTarget) {
      setActionMsg({ type: 'err', text: '请先选择要挂载的硬盘或镜像路径。' });
      return false;
    }

    const busyKey = opts?.busyKey || trimmedTarget;
    setMountBusyKeys((prev) => ({ ...prev, [busyKey]: true }));
    setActionMsg(null);
    setEjectAllBusyProcesses([]);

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

      const res = await api.mount(payload);
      setInlineUnlockTarget(null);
      setInlinePassphrase('');
      // Clear any previous safe-eject banner for this target
      setEjectedNotices((prev) =>
        prev.filter((n) => n.target !== trimmedTarget && !n.label.includes(trimmedTarget))
      );
      if (res.message) {
        setActionMsg({ type: 'ok', text: res.message });
      }
      await onRefreshStatus();
      return true;
    } catch (err) {
      const msg =
        err instanceof ApiError
          ? err.message
          : err instanceof Error
            ? err.message
            : '挂载请求失败';
      setActionMsg({ type: 'err', text: msg });
      return false;
    } finally {
      setMountBusyKeys((prev) => {
        const next = { ...prev };
        delete next[busyKey];
        return next;
      });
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
      busyKey: disk.path,
      readOnlyOverride: readOnly || Boolean(disk.read_only),
      passphraseOverride: secret || null,
    });
  };

  const handleImageMountSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const imgPath = imagePathInput.trim();
    if (!imgPath) return;
    const ok = await startMount(imgPath, {
      busyKey: '__image__',
      readOnlyOverride: readOnly,
    });
    if (ok) {
      setImagePathInput('');
    }
  };

  const handleAdvancedMountSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const secret = passphrase;
    setPassphrase('');
    await startMount(target, {
      busyKey: '__custom__',
      readOnlyOverride: readOnly,
      passphraseOverride: secret || null,
      advancedOverrides: true,
    });
  };

  const handleUnlockDisk = async (e: React.FormEvent, m: MountedDiskSessionInfo) => {
    e.preventDefault();
    const key = getMountKey(m);
    const defaultDev =
      m.locked_devices?.[0] || (m.volumes ?? []).find((v) => v.locked)?.dev || '';
    const dev = (unlockDeviceByKey[key] || defaultDev).trim();
    const secret = unlockPassphraseByKey[key] || '';
    setUnlockPassphraseByKey((prev) => ({ ...prev, [key]: '' }));

    if (!dev || !secret) {
      setCardErrorByKey((prev) => ({ ...prev, [key]: '请输入 FileVault 解锁密码。' }));
      return;
    }

    setUnlockBusyByKey((prev) => ({ ...prev, [key]: true }));
    setCardErrorByKey((prev) => {
      const next = { ...prev };
      delete next[key];
      return next;
    });
    try {
      const payload = m.mount_id
        ? { mount_id: m.mount_id, device: dev, passphrase: secret }
        : { device: dev, passphrase: secret };
      const res = await api.unlock(payload);
      setActionMsg({
        type: 'ok',
        text: res.message || `「${m.display_name}」密码验证通过，正在打开加密硬盘...`,
      });
      await onRefreshStatus();
    } catch (err) {
      setCardErrorByKey((prev) => ({
        ...prev,
        [key]: err instanceof Error ? err.message : '密码错误或解锁失败，请重试',
      }));
    } finally {
      setUnlockBusyByKey((prev) => ({ ...prev, [key]: false }));
    }
  };

  const handleUnmountDisk = async (
    m: MountedDiskSessionInfo,
    force: boolean,
    opts?: { suppressNotice?: boolean }
  ) => {
    const key = getMountKey(m);
    setUnmountBusyByKey((prev) => ({ ...prev, [key]: true }));
    setBusyProcessesByKey((prev) => {
      const next = { ...prev };
      delete next[key];
      return next;
    });
    setCardErrorByKey((prev) => {
      const next = { ...prev };
      delete next[key];
      return next;
    });

    try {
      const payload = m.mount_id
        ? { mount_id: m.mount_id, force }
        : { force, stop_vm: true };
      const res = await api.unmount(payload);
      if (res.ok && !opts?.suppressNotice) {
        const noticeId = `${key}-${Date.now()}`;
        setEjectedNotices((prev) => [
          {
            id: noticeId,
            label: m.display_name || m.target || '硬盘',
            target: m.target || undefined,
            warnings: res.warnings && res.warnings.length > 0 ? res.warnings : undefined,
          },
          ...prev.slice(0, 4),
        ]);
      }
      await onRefreshStatus();
      await scanDisks();
    } catch (err) {
      if (err instanceof ApiError && err.code === 'mount_busy' && err.busyProcesses?.length) {
        setBusyProcessesByKey((prev) => ({ ...prev, [key]: err.busyProcesses || [] }));
      } else {
        setCardErrorByKey((prev) => ({
          ...prev,
          [key]: err instanceof Error ? err.message : '安全弹出失败',
        }));
      }
    } finally {
      setUnmountBusyByKey((prev) => ({ ...prev, [key]: false }));
    }
  };

  const handleUnmountAll = async (force: boolean) => {
    setEjectAllBusy(true);
    setEjectAllBusyProcesses([]);
    setActionMsg(null);
    const prevCount = activeMounts.length;
    try {
      const res = await api.unmount({ all: true, force });
      if (res.ok) {
        setEjectedNotices([
          {
            id: `all-${Date.now()}`,
            label: prevCount >= 2 ? `全部 ${prevCount} 块硬盘` : '硬盘',
            warnings: res.warnings && res.warnings.length > 0 ? res.warnings : undefined,
          },
        ]);
      }
      await onRefreshStatus();
      await scanDisks();
    } catch (err) {
      if (err instanceof ApiError && err.code === 'mount_busy' && err.busyProcesses?.length) {
        setEjectAllBusyProcesses(err.busyProcesses);
      } else {
        setActionMsg({
          type: 'err',
          text: err instanceof Error ? err.message : '全部安全弹出失败',
        });
      }
    } finally {
      setEjectAllBusy(false);
    }
  };

  const handleOpenSystemFolder = async (m: MountedDiskSessionInfo, subpath?: string) => {
    const key = getMountKey(m);
    setCardErrorByKey((prev) => {
      const next = { ...prev };
      delete next[key];
      return next;
    });
    try {
      await api.openSystemFolder(subpath || m.finder_root || '/', m.mount_id || undefined);
    } catch (err) {
      setCardErrorByKey((prev) => ({
        ...prev,
        [key]: err instanceof Error ? err.message : '无法打开系统文件管理器',
      }));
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
    const dev = selectedSnapOption?.dev || '';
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

  const handleMountSnapshot = async (dev: string | null, snapshotName: string | null) => {
    setSnapMountBusy(true);
    setActionMsg(null);
    try {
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

  const defaultMountPointHint =
    status?.mount_point || usage?.mount_point || mountPoint || '~/MacDrives';

  const renderActiveDiskCard = (m: MountedDiskSessionInfo) => {
    const key = getMountKey(m);
    const phase = (m.phase || 'idle').toLowerCase();
    const cardBusyUnmount = Boolean(unmountBusyByKey[key]) || ejectAllBusy;
    const cardBusyProcs = busyProcessesByKey[key] ?? [];
    const cardError = cardErrorByKey[key];
    const displayName = m.display_name || m.target.split('/').filter(Boolean).pop() || 'Mac 硬盘';

    if (phase === 'booting' || phase === 'unmounting') {
      const isUnmounting = phase === 'unmounting';
      const stagePct = m.stage_pct ?? (isUnmounting ? 45 : 35);
      const stageDetail =
        m.stage_detail ||
        (isUnmounting
          ? '正在将缓存数据安全刷入物理硬盘并断电保护，请勿拔出数据线...'
          : status?.snapshot_cached
            ? '正在通过极速快照连接此 Mac 硬盘（约 1~2 秒）...'
            : '正在初始化苹果原版驱动引擎，请稍候...');
      const isFirstTimeSetup =
        !isUnmounting &&
        (!status?.snapshot_cached ||
          m.stage === 'downloading_recovery' ||
          m.stage === 'building_snapshot');

      return (
        <section key={key} className="card progress-hero-card">
          <div className="card-header">
            <div className="title-with-icon">
              <IconRefresh size={18} className="spin" />
              <div>
                <h2 className="card-title">
                  {isUnmounting
                    ? `正在安全弹出「${displayName}」...`
                    : isFirstTimeSetup
                      ? `首次初始化驱动引擎并连接「${displayName}」`
                      : `正在极速连接「${displayName}」...`}
                </h2>
                <p className="card-subtitle">{stageDetail}</p>
                <div className="active-disk-meta-row">
                  {m.target && <span className="muted-mono">{m.target}</span>}
                  {m.read_only && (
                    <span className="pill pill-warn">
                      <IconShield size={11} /> 只读保护
                    </span>
                  )}
                  {advancedMode && m.slot_serial && (
                    <span className="pill pill-muted mono">{m.slot_serial}</span>
                  )}
                </div>
              </div>
            </div>
            <span className="mono muted-text">{stagePct}%</span>
          </div>

          <div className="progress-track progress-track-lg">
            <div className="progress-fill" style={{ width: `${stagePct}%` }} />
          </div>

          {isFirstTimeSetup && (
            <>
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
              <p className="muted-text" style={{ margin: '10px 0 0' }}>
                仅首次使用需要约 1 分钟完成初始化与本地缓存，今后每次插盘仅需 1~2 秒即可打开。
              </p>
            </>
          )}
        </section>
      );
    }

    if (phase === 'locked') {
      const lockedDevs = Array.from(
        new Set([
          ...(m.locked_devices ?? []),
          ...(m.volumes ?? []).filter((v) => v.locked).map((v) => v.dev),
        ])
      ).filter(Boolean);
      const lockedVolumes = (m.volumes ?? []).filter((v) => v.locked);
      const devVal = unlockDeviceByKey[key] ?? lockedDevs[0] ?? '';
      const pwVal = unlockPassphraseByKey[key] ?? '';
      const isUnlocking = Boolean(unlockBusyByKey[key]);
      const inputId = `unlock-pw-${key}`;
      const selectId = `unlock-dev-${key}`;

      return (
        <section key={key} className="card card-warn">
          <div className="card-header">
            <div className="title-with-icon">
              <IconLock size={18} />
              <div>
                <h2 className="card-title">「{displayName}」已开启 FileVault 加密保护</h2>
                <p className="card-subtitle">
                  请输入该硬盘在 macOS 中设置的解锁密码（密码仅用于本次解锁，绝不保存或记录；其他已挂载硬盘不受影响）。
                </p>
                {m.target && (
                  <div className="active-disk-meta-row">
                    <span className="muted-mono">{m.target}</span>
                    {m.read_only && (
                      <span className="pill pill-warn">
                        <IconShield size={11} /> 只读保护
                      </span>
                    )}
                  </div>
                )}
              </div>
            </div>
            <button
              type="button"
              className="btn btn-secondary btn-sm"
              disabled={cardBusyUnmount}
              onClick={() => void handleUnmountDisk(m, true, { suppressNotice: true })}
            >
              取消挂载此盘
            </button>
          </div>

          {cardError && (
            <div className="alert alert-danger" style={{ marginBottom: 12 }}>
              <IconAlert size={15} />
              <span>{cardError}</span>
            </div>
          )}

          <form onSubmit={(e) => void handleUnlockDisk(e, m)} className="unlock-inline-form">
            {(lockedDevs.length > 1 || advancedMode || lockedDevs.length === 0) && (
              <div className="field">
                <label htmlFor={selectId}>加密卷</label>
                {lockedDevs.length > 0 ? (
                  <select
                    id={selectId}
                    className="input"
                    value={devVal}
                    onChange={(e) =>
                      setUnlockDeviceByKey((prev) => ({ ...prev, [key]: e.target.value }))
                    }
                  >
                    {lockedDevs.map((dev) => {
                      const volInfo = lockedVolumes.find((v) => v.dev === dev);
                      return (
                        <option key={dev} value={dev}>
                          {volInfo?.name || dev}
                          {volInfo?.capacity_bytes
                            ? ` (${formatBytes(volInfo.capacity_bytes)})`
                            : ''}
                          {advancedMode && volInfo?.name ? ` · ${dev}` : ''}
                        </option>
                      );
                    })}
                  </select>
                ) : (
                  <input
                    id={selectId}
                    className="input mono"
                    value={devVal}
                    onChange={(e) =>
                      setUnlockDeviceByKey((prev) => ({ ...prev, [key]: e.target.value }))
                    }
                    placeholder="disk2s1"
                    required
                  />
                )}
              </div>
            )}
            <div className="field field-grow">
              <label htmlFor={inputId}>
                {lockedVolumes.length === 1 && lockedVolumes[0].name
                  ? `「${lockedVolumes[0].name}」解锁密码`
                  : 'FileVault 密码'}
              </label>
              <input
                id={inputId}
                type="password"
                className="input"
                value={pwVal}
                onChange={(e) =>
                  setUnlockPassphraseByKey((prev) => ({ ...prev, [key]: e.target.value }))
                }
                placeholder="输入密码后按回车解锁"
                autoComplete="off"
                required
              />
            </div>
            <div className="field field-btn">
              <button type="submit" className="btn btn-primary" disabled={isUnlocking}>
                <IconUnlock size={15} />
                <span>{isUnlocking ? '正在解锁...' : '解锁并打开此盘'}</span>
              </button>
            </div>
          </form>
        </section>
      );
    }

    if (phase === 'error') {
      return (
        <section key={key} className="card card-danger">
          <div className="card-header" style={{ marginBottom: 0 }}>
            <div className="title-with-icon">
              <IconAlert size={18} />
              <div>
                <h2 className="card-title">「{displayName}」挂载失败</h2>
                <p className="card-subtitle">
                  {m.error || cardError || '连接此硬盘时发生异常，请移除提示后重试。'}
                </p>
                {m.target && (
                  <div className="active-disk-meta-row">
                    <span className="muted-mono">{m.target}</span>
                    {advancedMode && m.slot_serial && (
                      <span className="pill pill-muted mono">{m.slot_serial}</span>
                    )}
                  </div>
                )}
              </div>
            </div>
            <button
              type="button"
              className="btn btn-secondary btn-sm"
              disabled={cardBusyUnmount}
              onClick={() => void handleUnmountDisk(m, true, { suppressNotice: true })}
            >
              移除提示 / 重试
            </button>
          </div>
        </section>
      );
    }

    // Mounted state card
    const effectiveFinderRoot = m.finder_root || '/';
    const effectiveMountPoint = m.mount_point || defaultMountPointHint;
    const diskVolumes = m.volumes ?? [];

    return (
      <section key={key} className={`card ${cardBusyProcs.length > 0 ? 'card-warn' : 'card-highlight'}`}>
        <div className="card-header">
          <div className="title-with-icon">
            <IconDisk size={20} />
            <div>
              <h2 className="card-title">{displayName}</h2>
              <div className="active-disk-meta-row">
                {m.read_only ? (
                  <span className="pill pill-warn">
                    <IconShield size={11} /> 只读保护
                  </span>
                ) : (
                  <span className="pill pill-success">可读写</span>
                )}
                {m.active_snapshot && (
                  <span className="pill pill-warn">
                    <IconCamera size={11} /> 快照: {m.active_snapshot}
                  </span>
                )}
                {m.target && <span className="muted-mono">{m.target}</span>}
                {advancedMode && m.disk_bus && (
                  <span className="pill pill-muted mono">{m.disk_bus}</span>
                )}
                {advancedMode && m.slot_serial && (
                  <span className="pill pill-muted mono">{m.slot_serial}</span>
                )}
              </div>
            </div>
          </div>

          <div className="btn-row">
            <button
              type="button"
              className="btn btn-primary btn-sm"
              onClick={() => onOpenFinder(effectiveFinderRoot)}
            >
              <IconFolder size={15} />
              <span>浏览与管理文件 (Finder)</span>
            </button>

            {status?.desktop_gui && (
              <button
                type="button"
                className="btn btn-secondary btn-sm"
                onClick={() => void handleOpenSystemFolder(m, effectiveFinderRoot)}
              >
                <IconExternal size={14} />
                <span>在系统文件管理器中打开</span>
              </button>
            )}

            <button
              type="button"
              className="btn btn-danger btn-sm"
              disabled={cardBusyUnmount}
              onClick={() => void handleUnmountDisk(m, false)}
            >
              <IconEject size={15} />
              <span>{cardBusyUnmount ? '正在弹出...' : '安全弹出此盘'}</span>
            </button>
          </div>
        </div>

        {m.active_snapshot && (
          <div className="alert alert-warn snapshot-banner">
            <IconCamera size={15} />
            <span>
              当前正在只读查看本地时间快照：<strong>{m.active_snapshot}</strong>
            </span>
            <button
              type="button"
              className="btn btn-primary btn-xs alert-close"
              disabled={snapMountBusy || cardBusyUnmount}
              onClick={() =>
                void handleMountSnapshot(diskVolumes.find(isApfsVolume)?.dev ?? null, null)
              }
            >
              切回实时可读写卷
            </button>
          </div>
        )}

        {cardError && (
          <div className="alert alert-danger active-disk-card-error">
            <IconAlert size={15} />
            <span>{cardError}</span>
            <button
              type="button"
              className="btn btn-ghost btn-xs alert-close"
              onClick={() =>
                setCardErrorByKey((prev) => {
                  const next = { ...prev };
                  delete next[key];
                  return next;
                })
              }
            >
              关闭
            </button>
          </div>
        )}

        {cardBusyProcs.length > 0 && (
          <div className="active-disk-card-busy">
            <div className="active-disk-card-busy-title">
              <IconAlert size={15} />
              <span>此硬盘正在被以下程序使用，已暂停安全弹出</span>
            </div>
            <p className="muted-text" style={{ margin: '0 0 8px' }}>
              为防止文件损坏，请先关闭下方正在访问此盘目录的窗口或程序，再点击重试弹出。
            </p>
            <div className="busy-proc-list">
              {cardBusyProcs.map((p) => (
                <span key={p.pid} className="pill pill-warn mono">
                  {p.comm} (PID {p.pid})
                </span>
              ))}
            </div>
            <div className="btn-row" style={{ marginTop: 10 }}>
              <button
                type="button"
                className="btn btn-primary btn-xs"
                disabled={cardBusyUnmount}
                onClick={() => void handleUnmountDisk(m, false)}
              >
                我已关闭程序，重试安全弹出
              </button>
              <button
                type="button"
                className="btn btn-danger-outline btn-xs"
                disabled={cardBusyUnmount}
                onClick={() => void handleUnmountDisk(m, true)}
              >
                强制弹出此盘
              </button>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                onClick={() =>
                  setBusyProcessesByKey((prev) => {
                    const next = { ...prev };
                    delete next[key];
                    return next;
                  })
                }
              >
                取消
              </button>
            </div>
          </div>
        )}

        {diskVolumes.length > 0 && (
          <div className="volume-card-grid" style={{ marginTop: cardBusyProcs.length > 0 ? 12 : 0 }}>
            {diskVolumes.map((vol, idx) => {
              const cap = vol.capacity_bytes ?? 0;
              const free = vol.free_bytes ?? 0;
              const used = cap > 0 && free <= cap ? cap - free : 0;
              const usedPct = cap > 0 ? Math.min(100, Math.round((used / cap) * 100)) : 0;
              const volFinderPath = vol.finder_path || vol.mount_subpath || effectiveFinderRoot;
              const volReadOnly = Boolean(vol.read_only ?? m.read_only);
              return (
                <div key={`${vol.dev}-${vol.uuid || idx}`} className="volume-card">
                  <div className="volume-card-top">
                    <div>
                      <div className="volume-card-title">{vol.name || 'Mac 数据卷'}</div>
                      <div className="badge-group" style={{ marginTop: 4 }}>
                        <span className="pill">{normalizeFsLabel(vol.fs_type)}</span>
                        {volReadOnly ? (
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
                      onClick={() => onOpenFinder(volFinderPath)}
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
        )}

        <div className="mount-path-strip">
          <span className="muted-text">
            {isNative ? '本机访问目录：' : '容器挂载目录（Docker）：'}
          </span>
          <code className="mono">{effectiveMountPoint}</code>
          <CopyButton text={effectiveMountPoint} />
        </div>
      </section>
    );
  };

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

      {/* Per-disk safe-to-unplug notices */}
      {ejectedNotices.map((notice) => (
        <div key={notice.id} className="alert alert-success safe-eject-banner">
          <IconCheck size={18} />
          <div>
            <strong>「{notice.label}」已安全弹出，现在可以放心拔下数据线</strong>
            <div className="muted-text">
              {notice.warnings?.length
                ? `提示：${notice.warnings.join('；')}`
                : '所有文件缓存已完整写入物理硬盘并完成断电保护。'}
            </div>
          </div>
          <button
            type="button"
            className="btn btn-ghost btn-xs alert-close"
            onClick={() => setEjectedNotices((prev) => prev.filter((n) => n.id !== notice.id))}
          >
            知道了
          </button>
        </div>
      ))}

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

      {/* Eject-all 409 busy process guard */}
      {ejectAllBusyProcesses.length > 0 && (
        <section className="card card-warn">
          <div className="card-header">
            <div className="title-with-icon">
              <IconAlert size={18} />
              <div>
                <h2 className="card-title">部分硬盘正在被其他程序使用，已暂停全部安全弹出</h2>
                <p className="card-subtitle">
                  为防止文件损坏，请先关闭下方正在访问硬盘目录的窗口或程序，再点击重试弹出。
                </p>
              </div>
            </div>
          </div>
          <div className="busy-proc-list">
            {ejectAllBusyProcesses.map((p) => (
              <span key={p.pid} className="pill pill-warn mono">
                {p.comm} (PID {p.pid})
              </span>
            ))}
          </div>
          <div className="btn-row" style={{ marginTop: 12 }}>
            <button
              type="button"
              className="btn btn-primary btn-sm"
              disabled={ejectAllBusy}
              onClick={() => void handleUnmountAll(false)}
            >
              我已关闭程序，重试全部安全弹出
            </button>
            <button
              type="button"
              className="btn btn-danger-outline btn-xs"
              disabled={ejectAllBusy}
              onClick={() => void handleUnmountAll(true)}
            >
              强制全部弹出（可能导致未保存修改丢失）
            </button>
            <button
              type="button"
              className="btn btn-ghost btn-xs"
              onClick={() => setEjectAllBusyProcesses([])}
            >
              取消
            </button>
          </div>
        </section>
      )}

      {/* Hotplug Notification */}
      {status?.recent_hotplug && status.recent_hotplug !== dismissedHotplug && (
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
      {status?.auto_slept && activeMounts.length === 0 && (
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

      {status?.error && activeMounts.length === 0 && (
        <div className="alert alert-danger">
          <IconAlert size={16} />
          <span>{status.error}</span>
        </div>
      )}

      {/* Active Disks Section (Multi-Disk Independent Cards) */}
      {activeMounts.length > 0 && (
        <div className="active-mounts-section">
          {activeMounts.length >= 2 && (
            <div className="multi-mount-toolbar">
              <div className="multi-mount-summary">
                <IconDisk size={16} />
                <span>
                  {mountedDisks.length === activeMounts.length
                    ? `已同时挂载 ${mountedDisks.length} 块 Mac 硬盘`
                    : `当前活跃 ${activeMounts.length} 块 Mac 硬盘（已就绪 ${mountedDisks.length} 块）`}
                </span>
              </div>
              <div className="btn-row">
                {mountedDisks.length >= 2 && (
                  <button
                    type="button"
                    className="btn btn-secondary btn-sm"
                    onClick={() => onOpenFinder('/')}
                  >
                    <IconFolder size={14} />
                    <span>浏览全部硬盘</span>
                  </button>
                )}
                <button
                  type="button"
                  className="btn btn-danger btn-sm"
                  disabled={ejectAllBusy}
                  onClick={() => void handleUnmountAll(false)}
                >
                  <IconEject size={14} />
                  <span>{ejectAllBusy ? '正在全部弹出...' : '全部安全弹出'}</span>
                </button>
              </div>
            </div>
          )}

          {activeMounts.map(renderActiveDiskCard)}
        </div>
      )}

      {/* Available Physical Disks List & Local Image Picker (Always Available for Multi-Disk Mounting) */}
      <section className="card">
        <div className="card-header">
          <div className="title-with-icon">
            <IconDisk size={18} />
            <div>
              <h2 className="card-title">
                {activeMounts.length > 0 ? '继续挂载更多 Mac 硬盘' : '选择要连接的 Mac 硬盘'}
              </h2>
              <p className="card-subtitle">
                {activeMounts.length > 0
                  ? '支持在同一引擎中同时挂载多块硬盘或镜像，彼此独立管理与安全弹出。'
                  : status?.snapshot_cached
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
              请将您的 Mac 移动硬盘（APFS / HFS+ / FileVault）插入电脑 USB 接口，或点击下方挂载本地镜像文件。
            </p>
          </div>
        ) : (
          <div className="disk-list">
            {visibleDisks.map((disk) => {
              const matchedMount = activeMountByTarget.get(disk.path);
              const matchedPhase = (matchedMount?.phase || '').toLowerCase();
              const matchedKey = matchedMount ? getMountKey(matchedMount) : '';
              const matchedUnmounting = matchedKey ? Boolean(unmountBusyByKey[matchedKey]) || ejectAllBusy : false;

              const isEncrypted = disk.partitions?.some((p) => p.encrypted);
              const hostConflictBlocked = Boolean(disk.mounted_on_host) && !readOnly;
              const systemBlocked = Boolean(disk.is_system_disk);
              const thisDiskMounting = Boolean(mountBusyKeys[disk.path]);
              const mountDisabled = thisDiskMounting || hostConflictBlocked || systemBlocked;
              const showInlinePw = !matchedMount && inlineUnlockTarget === disk.path;

              const appleParts = (disk.partitions ?? []).filter(
                (p) =>
                  (p.fs_type || '').toLowerCase().includes('apfs') ||
                  (p.fs_type || '').toLowerCase().includes('hfs')
              );

              return (
                <div
                  key={disk.path}
                  className={`disk-item consumer-disk-card ${disk.has_apple_fs ? 'has-apple' : ''} ${
                    matchedPhase === 'mounted' ? 'selected' : ''
                  }`}
                >
                  <div className="disk-item-top">
                    <div className="consumer-disk-info">
                      <div className="consumer-disk-title-row">
                        <strong className="consumer-disk-name">
                          {disk.model?.trim() || '外接存储设备'}
                        </strong>
                        <span className="disk-size mono">{formatBytes(disk.size_bytes)}</span>
                        {disk.has_apple_fs && <span className="pill pill-success">Mac 硬盘</span>}
                        {isEncrypted && (
                          <span className="pill pill-warn">
                            <IconLock size={11} /> FileVault 加密
                          </span>
                        )}
                        {disk.usb_external && <span className="pill pill-info">USB 外置</span>}
                        {disk.is_system_disk && (
                          <span className="pill pill-danger">本机系统盘（已锁定保护）</span>
                        )}
                        {disk.mounted_on_host && !disk.is_system_disk && !matchedMount && (
                          <span className="pill pill-warn">系统已挂载</span>
                        )}

                        {matchedMount && matchedPhase === 'mounted' && (
                          <span className="pill pill-success">
                            已挂载{matchedMount.read_only ? ' · 只读' : ''}
                          </span>
                        )}
                        {matchedMount && matchedPhase === 'booting' && (
                          <span className="pill pill-info">正在连接...</span>
                        )}
                        {matchedMount && matchedPhase === 'locked' && (
                          <span className="pill pill-warn">等待密码解锁</span>
                        )}
                        {matchedMount && matchedPhase === 'unmounting' && (
                          <span className="pill pill-info">正在弹出...</span>
                        )}
                        {matchedMount && matchedPhase === 'error' && (
                          <span className="pill pill-danger">挂载异常</span>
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

                      {!matchedMount && hostConflictBlocked && !systemBlocked && (
                        <div className="disk-safety-hint">
                          该硬盘有分区正在被本机系统占用：请先在系统文件管理器中卸载该分区，或开启右上角「只读保护模式」。
                        </div>
                      )}
                    </div>

                    <div className="btn-row">
                      {matchedMount ? (
                        matchedPhase === 'mounted' ? (
                          <>
                            <button
                              type="button"
                              className="btn btn-primary btn-sm"
                              onClick={() => onOpenFinder(matchedMount.finder_root || '/')}
                            >
                              <IconFolder size={14} />
                              <span>打开 Finder</span>
                            </button>
                            <button
                              type="button"
                              className="btn btn-danger-outline btn-sm"
                              disabled={matchedUnmounting}
                              onClick={() => void handleUnmountDisk(matchedMount, false)}
                            >
                              <IconEject size={14} />
                              <span>{matchedUnmounting ? '弹出中...' : '安全弹出'}</span>
                            </button>
                          </>
                        ) : matchedPhase === 'booting' || matchedPhase === 'unmounting' ? (
                          <span className="pill pill-info">
                            <IconRefresh size={11} className="spin" />
                            <span>{matchedPhase === 'booting' ? '挂载中' : '弹出中'}</span>
                          </span>
                        ) : matchedPhase === 'locked' ? (
                          <button
                            type="button"
                            className="btn btn-secondary btn-sm"
                            disabled={matchedUnmounting}
                            onClick={() =>
                              void handleUnmountDisk(matchedMount, true, { suppressNotice: true })
                            }
                          >
                            取消挂载
                          </button>
                        ) : (
                          <button
                            type="button"
                            className="btn btn-secondary btn-sm"
                            disabled={matchedUnmounting}
                            onClick={() =>
                              void handleUnmountDisk(matchedMount, true, { suppressNotice: true })
                            }
                          >
                            移除提示 / 重试
                          </button>
                        )
                      ) : (
                        <button
                          type="button"
                          className={`btn ${disk.has_apple_fs ? 'btn-primary' : 'btn-secondary'} btn-sm`}
                          disabled={mountDisabled}
                          onClick={() => handleQuickDiskClick(disk)}
                        >
                          {thisDiskMounting ? (
                            <span>提交中...</span>
                          ) : isEncrypted ? (
                            <>
                              <IconLock size={14} />
                              <span>{readOnly ? '只读解锁挂载' : '解锁并挂载'}</span>
                            </>
                          ) : (
                            <span>{readOnly ? '只读安全挂载' : '一键挂载'}</span>
                          )}
                        </button>
                      )}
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
                          busyKey: disk.path,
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
                      <button
                        type="submit"
                        className="btn btn-primary btn-sm"
                        disabled={thisDiskMounting}
                      >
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

        {/* Local image file picker (always available for multi-image mounting) */}
        <div className="disk-list-footer">
          <button
            type="button"
            className="btn btn-ghost btn-xs"
            onClick={() => setShowImagePicker((v) => !v)}
          >
            <IconFolder size={13} />
            <span>
              {showImagePicker
                ? '收起镜像挂载'
                : '挂载本地镜像文件（支持同时挂载多个）'}
            </span>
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
          <form className="inline-card-unlock" onSubmit={(e) => void handleImageMountSubmit(e)}>
            <input
              className="input mono"
              value={imagePathInput}
              onChange={(e) => setImagePathInput(e.target.value)}
              placeholder="输入本机磁盘镜像路径（.img / .dmg / .qcow2），例如 /disks/mac_backup.img"
              required
            />
            <button
              type="submit"
              className="btn btn-primary btn-sm"
              disabled={Boolean(mountBusyKeys['__image__'])}
            >
              {mountBusyKeys['__image__']
                ? '提交中...'
                : readOnly
                  ? '只读挂载镜像'
                  : '挂载镜像'}
            </button>
          </form>
        )}
      </section>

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
          {snapshotVolumeOptions.length > 0 && (
            <section className="card">
              <div className="card-header">
                <div className="title-with-icon">
                  <IconCamera size={18} />
                  <div>
                    <h2 className="card-title">APFS 本地快照（高级）</h2>
                    <p className="card-subtitle">
                      在全部已挂载的硬盘中选择 APFS 卷，查看、创建或只读切换时间快照。
                    </p>
                  </div>
                </div>
                <button
                  type="button"
                  className="btn btn-secondary btn-xs"
                  disabled={snapshotsLoading || !selectedSnapOption?.dev}
                  onClick={() =>
                    selectedSnapOption?.dev && void fetchSnapshots(selectedSnapOption.dev)
                  }
                >
                  <IconRefresh size={13} className={snapshotsLoading ? 'spin' : ''} />
                  <span>刷新快照</span>
                </button>
              </div>

              <form onSubmit={handleCreateSnapshot} className="snapshot-create-form">
                <div className="field snapshot-target-field">
                  <label htmlFor="snapshot-volume-select">目标 APFS 卷</label>
                  <select
                    id="snapshot-volume-select"
                    className="input"
                    value={selectedSnapOption?.key || ''}
                    onChange={(e) => setSelectedSnapKey(e.target.value)}
                  >
                    {snapshotVolumeOptions.map((opt) => (
                      <option key={opt.key} value={opt.key}>
                        {opt.diskDisplayName} / {opt.name} ({opt.dev})
                      </option>
                    ))}
                  </select>
                </div>

                <div className="field field-grow">
                  <label htmlFor="new-snapshot-name">新建快照名称</label>
                  <input
                    id="new-snapshot-name"
                    className="input mono"
                    value={newSnapName}
                    onChange={(e) => setNewSnapName(e.target.value)}
                    placeholder="例如 backup_2026"
                    disabled={
                      Boolean(selectedSnapOption?.diskSnapshot) ||
                      Boolean(selectedSnapOption?.diskReadOnly) ||
                      snapCreateBusy
                    }
                  />
                </div>
                <div className="field field-btn">
                  <button
                    type="submit"
                    className="btn btn-primary btn-sm"
                    disabled={
                      Boolean(selectedSnapOption?.diskSnapshot) ||
                      Boolean(selectedSnapOption?.diskReadOnly) ||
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
                        const isActiveSnap = selectedSnapOption?.diskSnapshot === snap.name;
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
                                  disabled={snapMountBusy}
                                  onClick={() =>
                                    void handleMountSnapshot(
                                      selectedSnapOption?.dev ?? null,
                                      null
                                    )
                                  }
                                >
                                  切回实时卷
                                </button>
                              ) : (
                                <button
                                  type="button"
                                  className="btn btn-primary btn-xs"
                                  disabled={snapMountBusy}
                                  onClick={() =>
                                    void handleMountSnapshot(
                                      selectedSnapOption?.dev ?? null,
                                      snap.name
                                    )
                                  }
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

          {/* Custom Mount Form for Power Users (always available for additional targets) */}
          <section className="card">
            <div className="card-header">
              <div className="title-with-icon">
                <IconSliders size={18} />
                <div>
                  <h2 className="card-title">自定义底层挂载参数（高级）</h2>
                  <p className="card-subtitle">
                    自定义挂载点、指定单卷、总线类型、macOS 版本与密钥文件路径；支持在已挂载硬盘时继续挂载新目标。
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
                <label htmlFor="mount-point">挂载点 (MOUNT_POINT，可选)</label>
                <input
                  id="mount-point"
                  className="input mono"
                  value={mountPoint}
                  onChange={(e) => {
                    formTouched.current = true;
                    setMountPoint(e.target.value);
                  }}
                  placeholder="留空自动分配挂载目录"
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
                  disabled={Boolean(mountBusyKeys['__custom__'])}
                >
                  {mountBusyKeys['__custom__'] ? '提交中...' : '按高级参数挂载'}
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
