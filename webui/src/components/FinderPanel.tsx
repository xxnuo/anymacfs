import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api, ApiError } from '../api';
import type {
  FinderEntry,
  FinderPreviewResponse,
  MountedDiskSessionInfo,
  StatusResponse,
} from '../types';
import { formatBytes } from '../utils';
import {
  IconAlert,
  IconChevronLeft,
  IconCopy,
  IconDisk,
  IconDownload,
  IconEdit,
  IconExternal,
  IconEye,
  IconFile,
  IconFolder,
  IconGrid,
  IconList,
  IconPlus,
  IconRefresh,
  IconSearch,
  IconShield,
  IconTrash,
  IconUpload,
  IconX,
} from './Icons';

interface FinderPanelProps {
  status: StatusResponse | null;
  initialPath: string;
  navSeq?: number;
  active: boolean;
  onGoToStorage: () => void;
}

interface CopyDestinationOption {
  key: string;
  diskKey: string;
  diskName: string;
  volName?: string;
  finderRoot: string;
}

function formatTime(ms: number): string {
  if (!ms) return '-';
  try {
    const d = new Date(ms);
    return d.toLocaleString('zh-CN', {
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
    });
  } catch {
    return '-';
  }
}

function joinPath(dir: string, name: string): string {
  const cleanDir = dir.replace(/\/+$/, '') || '';
  return `${cleanDir}/${name}`.replace(/\/+/g, '/');
}

function pathStartsWithRoot(path: string, root: string): boolean {
  if (!root || root === '/') return true;
  const cleanRoot = root.replace(/\/+$/, '');
  return path === cleanRoot || path.startsWith(`${cleanRoot}/`);
}

function findOwnerDisk(
  path: string,
  disks: MountedDiskSessionInfo[]
): MountedDiskSessionInfo | null {
  let best: MountedDiskSessionInfo | null = null;
  let bestLen = -1;
  for (const d of disks) {
    const root = (d.finder_root || '/').replace(/\/+$/, '') || '/';
    if (pathStartsWithRoot(path, root) && root.length > bestLen) {
      best = d;
      bestLen = root.length;
    }
  }
  return best;
}

export const FinderPanel: React.FC<FinderPanelProps> = ({
  status,
  initialPath,
  navSeq,
  active,
  onGoToStorage,
}) => {
  const mountedDisks = useMemo<MountedDiskSessionInfo[]>(() => {
    if (status?.mounts && status.mounts.length > 0) {
      return status.mounts.filter((m) => (m.phase || '').toLowerCase() === 'mounted');
    }
    if ((status?.state || 'idle').toLowerCase() === 'mounted' && status) {
      const targetPath = status.target || '';
      return [
        {
          mount_id: '',
          phase: 'mounted',
          target: targetPath,
          display_name: targetPath.split('/').filter(Boolean).pop() || 'Mac 硬盘',
          mount_point: status.mount_point || '',
          finder_root: '/',
          read_only: Boolean(status.read_only),
          ignore_permissions: Boolean(status.ignore_permissions),
          active_snapshot: status.active_snapshot ?? null,
          volumes: status.volumes ?? [],
          stats: status.stats ?? { read_bytes: 0, write_bytes: 0, ops_total: 0 },
        },
      ];
    }
    return [];
  }, [status]);

  const isMounted = mountedDisks.length >= 1;
  const isMultiDisk = mountedDisks.length >= 2;

  const [currentPath, setCurrentPath] = useState<string>('/');
  const [showHidden, setShowHidden] = useState<boolean>(false);
  const [viewMode, setViewMode] = useState<'list' | 'grid'>('list');
  const [filterText, setFilterText] = useState<string>('');

  const [entries, setEntries] = useState<FinderEntry[]>([]);
  const [parentPath, setParentPath] = useState<string | null>(null);
  const [readOnly, setReadOnly] = useState<boolean>(false);
  const [totalBytes, setTotalBytes] = useState<number>(0);
  const [freeBytes, setFreeBytes] = useState<number>(0);
  const [truncated, setTruncated] = useState<boolean>(false);

  const [loading, setLoading] = useState<boolean>(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [noticeMsg, setNoticeMsg] = useState<{ text: string; jumpPath?: string } | null>(null);

  const [selectedPaths, setSelectedPaths] = useState<Set<string>>(new Set());

  // Upload state
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const [dragOver, setDragOver] = useState<boolean>(false);
  const [uploadState, setUploadState] = useState<{
    active: boolean;
    currentName: string;
    doneCount: number;
    totalCount: number;
    pct: number;
  } | null>(null);

  // Modals
  const [previewData, setPreviewData] = useState<FinderPreviewResponse | null>(null);
  const [previewLoading, setPreviewLoading] = useState<boolean>(false);

  const [mkdirModalOpen, setMkdirModalOpen] = useState<boolean>(false);
  const [newFolderName, setNewFolderName] = useState<string>('');

  const [renameTarget, setRenameTarget] = useState<FinderEntry | null>(null);
  const [renameValue, setRenameValue] = useState<string>('');

  const [crossCopyTarget, setCrossCopyTarget] = useState<FinderEntry | null>(null);
  const [crossCopyDestRoot, setCrossCopyDestRoot] = useState<string>('');

  const [deleteTargets, setDeleteTargets] = useState<string[]>([]);
  const [opBusy, setOpBusy] = useState<boolean>(false);

  const currentDisk = useMemo(() => {
    if (isMultiDisk && currentPath === '/') return null;
    return findOwnerDisk(currentPath, mountedDisks);
  }, [isMultiDisk, currentPath, mountedDisks]);

  const isVirtualRoot = isMultiDisk && currentPath === '/';
  const effectiveReadOnly = readOnly || isVirtualRoot;

  // Compute writable destination roots on OTHER mounted disks for cross-disk copy
  const getWritableOtherTargets = useCallback(
    (sourcePath: string): CopyDestinationOption[] => {
      if (!isMultiDisk) return [];
      const srcDisk = findOwnerDisk(sourcePath, mountedDisks);
      const srcKey = srcDisk ? srcDisk.mount_id || srcDisk.finder_root : '';
      const opts: CopyDestinationOption[] = [];

      for (const d of mountedDisks) {
        const dKey = d.mount_id || d.finder_root;
        if (srcKey && dKey === srcKey) continue;
        if (d.read_only) continue;

        const diskRoot = d.finder_root || '/';
        const writableVols = (d.volumes ?? []).filter((v) => !v.read_only);
        if (writableVols.length > 1) {
          for (const v of writableVols) {
            const vRoot = v.finder_path || v.mount_subpath || diskRoot;
            opts.push({
              key: `${dKey}:${v.dev}:${vRoot}`,
              diskKey: dKey,
              diskName: d.display_name || '目标硬盘',
              volName: v.name || v.dev,
              finderRoot: vRoot,
            });
          }
        } else {
          const singleVol = writableVols[0];
          const targetRoot = singleVol?.finder_path || diskRoot;
          opts.push({
            key: `${dKey}:${targetRoot}`,
            diskKey: dKey,
            diskName: d.display_name || '目标硬盘',
            volName:
              singleVol?.name && singleVol.name !== d.display_name ? singleVol.name : undefined,
            finderRoot: targetRoot,
          });
        }
      }
      return opts;
    },
    [isMultiDisk, mountedDisks]
  );

  const crossCopyOptions = useMemo(
    () => (crossCopyTarget ? getWritableOtherTargets(crossCopyTarget.path) : []),
    [crossCopyTarget, getWritableOtherTargets]
  );

  const currentDirWritableOtherTargets = useMemo(
    () => (isVirtualRoot ? [] : getWritableOtherTargets(currentPath)),
    [isVirtualRoot, currentPath, getWritableOtherTargets]
  );

  useEffect(() => {
    if (!crossCopyTarget) return;
    if (crossCopyOptions.length === 0) {
      setCrossCopyDestRoot('');
    } else if (!crossCopyOptions.some((o) => o.finderRoot === crossCopyDestRoot)) {
      setCrossCopyDestRoot(crossCopyOptions[0].finderRoot);
    }
  }, [crossCopyTarget, crossCopyOptions, crossCopyDestRoot]);

  const loadDirectory = useCallback(
    async (targetPath: string, includeHidden: boolean) => {
      if (!isMounted) return;
      setLoading(true);
      setErrorMsg(null);
      try {
        const res = await api.fsList(targetPath, includeHidden);
        setCurrentPath(res.path || '/');
        setParentPath(res.parent_path ?? null);
        setReadOnly(Boolean(res.read_only));
        setTotalBytes(res.total_bytes || 0);
        setFreeBytes(res.free_bytes || 0);
        setEntries(res.entries || []);
        setTruncated(Boolean(res.truncated));
        setSelectedPaths(new Set());
      } catch (err) {
        setErrorMsg(
          err instanceof ApiError
            ? err.message
            : err instanceof Error
              ? err.message
              : '读取目录内容失败'
        );
      } finally {
        setLoading(false);
      }
    },
    [isMounted]
  );

  useEffect(() => {
    if (isMounted && initialPath) {
      setCurrentPath(initialPath);
    }
  }, [initialPath, navSeq, isMounted]);

  // If currently viewed disk was ejected, fall back cleanly to valid root
  useEffect(() => {
    if (!isMounted || currentPath === '/') return;
    const owner = findOwnerDisk(currentPath, mountedDisks);
    if (!owner) {
      setCurrentPath(isMultiDisk ? '/' : mountedDisks[0]?.finder_root || '/');
    }
  }, [isMounted, isMultiDisk, mountedDisks, currentPath]);

  useEffect(() => {
    if (active && isMounted) {
      void loadDirectory(currentPath, showHidden);
    }
  }, [active, isMounted, currentPath, showHidden, loadDirectory]);

  const filteredEntries = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    if (!q) return entries;
    return entries.filter((e) => e.name.toLowerCase().includes(q));
  }, [entries, filterText]);

  const breadcrumbs = useMemo(() => {
    const parts = currentPath.split('/').filter(Boolean);
    const items: Array<{ label: string; path: string }> = [
      { label: isMultiDisk ? '全部硬盘' : '硬盘根目录', path: '/' },
    ];
    let acc = '';
    for (const part of parts) {
      acc += `/${part}`;
      items.push({ label: part, path: acc });
    }
    return items;
  }, [currentPath, isMultiDisk]);

  const selectedEntries = useMemo(
    () => filteredEntries.filter((e) => selectedPaths.has(e.path)),
    [filteredEntries, selectedPaths]
  );

  const toggleSelect = (path: string) => {
    setSelectedPaths((prev) => {
      const next = new Set(prev);
      if (next.has(path)) {
        next.delete(path);
      } else {
        next.add(path);
      }
      return next;
    });
  };

  const handleOpenEntry = async (entry: FinderEntry) => {
    if (entry.kind === 'dir') {
      setFilterText('');
      setCurrentPath(entry.path);
      return;
    }
    if (entry.kind === 'file') {
      setPreviewLoading(true);
      setErrorMsg(null);
      try {
        const res = await api.fsPreview(entry.path);
        setPreviewData(res);
      } catch (err) {
        setErrorMsg(err instanceof Error ? err.message : '加载预览失败');
      } finally {
        setPreviewLoading(false);
      }
    }
  };

  const handleUploadFiles = async (files: FileList | File[]) => {
    if (effectiveReadOnly) {
      setErrorMsg(
        isVirtualRoot
          ? '根目录汇总了多块硬盘，请先进入具体硬盘后再上传文件'
          : '当前处于只读保护模式，无法上传文件'
      );
      return;
    }
    const list = Array.from(files);
    if (list.length === 0) return;

    setErrorMsg(null);
    setNoticeMsg(null);
    setUploadState({
      active: true,
      currentName: list[0].name,
      doneCount: 0,
      totalCount: list.length,
      pct: 0,
    });

    let uploaded = 0;
    try {
      for (let i = 0; i < list.length; i++) {
        const file = list[i];
        setUploadState({
          active: true,
          currentName: file.name,
          doneCount: i,
          totalCount: list.length,
          pct: 0,
        });
        await api.fsUpload(currentPath, file, true, (pct) => {
          setUploadState((prev) => (prev ? { ...prev, pct } : null));
        });
        uploaded += 1;
      }
      setNoticeMsg({ text: `已完成上传 ${uploaded} 个文件` });
      await loadDirectory(currentPath, showHidden);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '上传文件失败');
    } finally {
      setUploadState(null);
      if (fileInputRef.current) {
        fileInputRef.current.value = '';
      }
    }
  };

  const handleCreateFolder = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = newFolderName.trim();
    if (!trimmed) return;
    setOpBusy(true);
    setErrorMsg(null);
    try {
      await api.fsMkdir(joinPath(currentPath, trimmed));
      setMkdirModalOpen(false);
      setNewFolderName('');
      setNoticeMsg({ text: `已新建文件夹「${trimmed}」` });
      await loadDirectory(currentPath, showHidden);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '新建文件夹失败');
    } finally {
      setOpBusy(false);
    }
  };

  const handleRenameSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!renameTarget) return;
    const trimmed = renameValue.trim();
    if (!trimmed || trimmed === renameTarget.name) {
      setRenameTarget(null);
      return;
    }
    setOpBusy(true);
    setErrorMsg(null);
    try {
      await api.fsRename(renameTarget.path, joinPath(currentPath, trimmed), false);
      setRenameTarget(null);
      setNoticeMsg({ text: `已重命名为「${trimmed}」` });
      await loadDirectory(currentPath, showHidden);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '重命名失败');
    } finally {
      setOpBusy(false);
    }
  };

  const handleCopyEntry = async (entry: FinderEntry) => {
    if (effectiveReadOnly) return;
    setOpBusy(true);
    setErrorMsg(null);
    try {
      const res = await api.fsCopy(entry.path);
      const msLabel = typeof res.elapsed_ms === 'number' ? `（耗时 ${res.elapsed_ms} ms）` : '';
      setNoticeMsg({ text: `已创建副本：${res.path}${msLabel}` });
      await loadDirectory(currentPath, showHidden);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '复制失败');
    } finally {
      setOpBusy(false);
    }
  };

  const openCrossDiskCopyModal = (entry: FinderEntry) => {
    const opts = getWritableOtherTargets(entry.path);
    setCrossCopyTarget(entry);
    setCrossCopyDestRoot(opts[0]?.finderRoot || '');
  };

  const handleCrossDiskCopySubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!crossCopyTarget || !crossCopyDestRoot) return;
    setOpBusy(true);
    setErrorMsg(null);
    try {
      const res = await api.fsCopy(crossCopyTarget.path, undefined, crossCopyDestRoot);
      const msLabel = typeof res.elapsed_ms === 'number' ? `（耗时 ${res.elapsed_ms} ms）` : '';
      setNoticeMsg({
        text: `已复制到其他硬盘：${res.path}${msLabel}`,
        jumpPath: crossCopyDestRoot,
      });
      setCrossCopyTarget(null);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '跨盘复制失败');
    } finally {
      setOpBusy(false);
    }
  };

  const handleConfirmDelete = async () => {
    if (deleteTargets.length === 0) return;
    setOpBusy(true);
    setErrorMsg(null);
    try {
      const res = await api.fsDelete(deleteTargets);
      setDeleteTargets([]);
      setNoticeMsg({ text: `已删除 ${res.deleted} 项` });
      await loadDirectory(currentPath, showHidden);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '删除失败');
    } finally {
      setOpBusy(false);
    }
  };

  const handleOpenDesktopFolder = async () => {
    setErrorMsg(null);
    try {
      await api.openSystemFolder(currentPath, currentDisk?.mount_id || undefined);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '无法打开系统文件管理器');
    }
  };

  if (!isMounted) {
    return (
      <section className="card finder-empty-state">
        <IconFolder size={36} />
        <h2>尚未挂载 Mac 硬盘</h2>
        <p className="muted-text">
          挂载硬盘后，您可以像在 macOS 访达 (Finder) 中一样直接浏览、预览、拖拽上传与下载硬盘中的文件。
        </p>
        <button type="button" className="btn btn-primary" onClick={onGoToStorage}>
          <IconDisk size={15} />
          <span>前往选择并挂载硬盘</span>
        </button>
      </section>
    );
  }

  const usedBytes = totalBytes > 0 && freeBytes <= totalBytes ? totalBytes - freeBytes : 0;
  const usedPct = totalBytes > 0 ? Math.min(100, Math.round((usedBytes / totalBytes) * 100)) : 0;

  return (
    <div
      className={`finder-shell ${dragOver ? 'finder-drag-over' : ''}`}
      onDragOver={(e) => {
        e.preventDefault();
        if (!effectiveReadOnly) setDragOver(true);
      }}
      onDragLeave={(e) => {
        if (e.currentTarget === e.target) setDragOver(false);
      }}
      onDrop={(e) => {
        e.preventDefault();
        setDragOver(false);
        if (!effectiveReadOnly && e.dataTransfer.files?.length) {
          void handleUploadFiles(e.dataTransfer.files);
        }
      }}
    >
      {/* Left Sidebar: Grouped Mounted Disks & Volumes */}
      <aside className="finder-sidebar card">
        <div className="finder-sidebar-section">
          <div className="section-label">
            {isMultiDisk ? `已挂载硬盘 (${mountedDisks.length})` : '已挂载硬盘与卷'}
          </div>
          <div className="finder-vol-list">
            {isMultiDisk && (
              <button
                type="button"
                className={`finder-vol-item finder-disk-root-item ${currentPath === '/' ? 'active' : ''}`}
                onClick={() => setCurrentPath('/')}
              >
                <IconDisk size={15} />
                <span className="finder-vol-name">全部硬盘 (/)</span>
              </button>
            )}

            {mountedDisks.map((disk) => {
              const diskKey = disk.mount_id || disk.finder_root || disk.display_name;
              const diskRoot = disk.finder_root || '/';
              const diskActive =
                diskRoot === '/'
                  ? currentPath === '/'
                  : currentPath === diskRoot;
              const vols = disk.volumes ?? [];

              return (
                <div key={diskKey} className="finder-disk-group">
                  <button
                    type="button"
                    className={`finder-vol-item finder-disk-root-item ${diskActive ? 'active' : ''}`}
                    onClick={() => setCurrentPath(diskRoot)}
                    title={disk.target || disk.display_name}
                  >
                    <IconDisk size={15} />
                    <span className="finder-vol-name">{disk.display_name || 'Mac 硬盘'}</span>
                    {disk.read_only && (
                      <span className="finder-vol-item-meta" title="只读保护中">
                        <IconShield size={12} className="text-warn" />
                      </span>
                    )}
                  </button>

                  {vols.map((v, idx) => {
                    const volPath = v.finder_path || v.mount_subpath || diskRoot;
                    // Avoid redundant nested button if there is only one volume pointing to the exact same path and name
                    if (
                      vols.length === 1 &&
                      volPath === diskRoot &&
                      (!v.name || v.name === disk.display_name)
                    ) {
                      return null;
                    }
                    const volActive =
                      volPath === '/'
                        ? currentPath === '/'
                        : currentPath === volPath ||
                          (volPath !== diskRoot && currentPath.startsWith(`${volPath}/`));
                    const volReadOnly = Boolean(v.read_only ?? disk.read_only);
                    return (
                      <button
                        key={`${v.dev}-${v.uuid || idx}`}
                        type="button"
                        className={`finder-vol-item finder-vol-item-nested ${volActive ? 'active' : ''}`}
                        onClick={() => setCurrentPath(volPath)}
                        title={volPath}
                      >
                        <IconFolder size={14} />
                        <span className="finder-vol-name">{v.name || '未命名卷'}</span>
                        {volReadOnly && (
                          <span className="finder-vol-item-meta" title="只读保护中">
                            <IconShield size={11} className="text-warn" />
                          </span>
                        )}
                      </button>
                    );
                  })}
                </div>
              );
            })}
          </div>
        </div>

        <div className="finder-sidebar-section">
          <div className="section-label">安全与空间</div>
          <div className="finder-meta-box">
            <div className="badge-group">
              {isVirtualRoot ? (
                <span className="pill pill-muted">
                  <IconShield size={11} /> 根目录 (只读视图)
                </span>
              ) : effectiveReadOnly ? (
                <span className="pill pill-warn">
                  <IconShield size={11} /> 只读保护中
                </span>
              ) : (
                <span className="pill pill-success">可读写</span>
              )}
              {(currentDisk?.active_snapshot || (!isMultiDisk && status?.active_snapshot)) && (
                <span className="pill pill-warn">快照视图</span>
              )}
            </div>
            {totalBytes > 0 && (
              <div className="finder-space-box">
                <div className="cap-text mono">
                  可用 {formatBytes(freeBytes)} / 共 {formatBytes(totalBytes)}
                </div>
                <div className="progress-track">
                  <div className="progress-fill" style={{ width: `${usedPct}%` }} />
                </div>
              </div>
            )}
          </div>
        </div>

        {status?.desktop_gui && (
          <div className="finder-sidebar-section">
            <button
              type="button"
              className="btn btn-secondary btn-sm finder-full-btn"
              onClick={() => void handleOpenDesktopFolder()}
            >
              <IconExternal size={14} />
              <span>在系统文件管理器中打开</span>
            </button>
          </div>
        )}
      </aside>

      {/* Main Content Area */}
      <section className="finder-main card">
        {/* Top Toolbar */}
        <div className="finder-toolbar">
          <div className="finder-nav-group">
            <button
              type="button"
              className="btn btn-secondary btn-xs"
              disabled={!parentPath}
              onClick={() => parentPath && setCurrentPath(parentPath)}
              title="返回上一级目录"
            >
              <IconChevronLeft size={14} />
              <span>上一级</span>
            </button>

            <nav className="finder-breadcrumbs" aria-label="目录路径">
              {breadcrumbs.map((bc, idx) => (
                <React.Fragment key={bc.path}>
                  {idx > 0 && <span className="bc-sep">/</span>}
                  <button
                    type="button"
                    className={`bc-item ${idx === breadcrumbs.length - 1 ? 'current' : ''}`}
                    onClick={() => setCurrentPath(bc.path)}
                  >
                    {bc.label}
                  </button>
                </React.Fragment>
              ))}
            </nav>
          </div>

          <div className="finder-action-group">
            <div className="finder-search-wrap">
              <IconSearch size={13} />
              <input
                type="text"
                className="input finder-search-input"
                value={filterText}
                onChange={(e) => setFilterText(e.target.value)}
                placeholder="筛选当前目录..."
              />
            </div>

            <label className="finder-hidden-toggle" title="默认隐藏 .DS_Store 等 macOS 系统隐藏文件">
              <input
                type="checkbox"
                checked={showHidden}
                onChange={(e) => setShowHidden(e.target.checked)}
              />
              <span>隐藏文件</span>
            </label>

            <div className="segmented">
              <button
                type="button"
                className={`seg-btn ${viewMode === 'list' ? 'active' : ''}`}
                onClick={() => setViewMode('list')}
                title="列表视图"
              >
                <IconList size={13} />
              </button>
              <button
                type="button"
                className={`seg-btn ${viewMode === 'grid' ? 'active' : ''}`}
                onClick={() => setViewMode('grid')}
                title="图标网格视图"
              >
                <IconGrid size={13} />
              </button>
            </div>

            <button
              type="button"
              className="btn btn-secondary btn-xs"
              onClick={() => void loadDirectory(currentPath, showHidden)}
              disabled={loading}
              title="刷新目录"
            >
              <IconRefresh size={13} className={loading ? 'spin' : ''} />
            </button>
          </div>
        </div>

        {/* Write / Selection Action Bar */}
        <div className="finder-subbar">
          <div className="btn-row">
            <input
              ref={fileInputRef}
              type="file"
              multiple
              style={{ display: 'none' }}
              onChange={(e) => e.target.files && void handleUploadFiles(e.target.files)}
            />
            <button
              type="button"
              className="btn btn-primary btn-xs"
              disabled={effectiveReadOnly || Boolean(uploadState?.active)}
              onClick={() => fileInputRef.current?.click()}
              title={
                isVirtualRoot
                  ? '请先点击进入具体硬盘后再上传文件'
                  : effectiveReadOnly
                    ? '只读保护模式下禁止上传'
                    : '上传文件到当前目录（也可直接拖拽文件到窗口）'
              }
            >
              <IconUpload size={13} />
              <span>上传文件</span>
            </button>
            <button
              type="button"
              className="btn btn-secondary btn-xs"
              disabled={effectiveReadOnly || opBusy}
              onClick={() => {
                setNewFolderName('');
                setMkdirModalOpen(true);
              }}
              title={
                isVirtualRoot
                  ? '请先点击进入具体硬盘后再新建文件夹'
                  : effectiveReadOnly
                    ? '只读保护模式下禁止新建文件夹'
                    : '新建文件夹'
              }
            >
              <IconPlus size={13} />
              <span>新建文件夹</span>
            </button>

            {isMultiDisk && !isVirtualRoot && selectedEntries.length === 1 && (
              <button
                type="button"
                className="btn btn-secondary btn-xs"
                disabled={opBusy || currentDirWritableOtherTargets.length === 0}
                onClick={() => openCrossDiskCopyModal(selectedEntries[0])}
                title={
                  currentDirWritableOtherTargets.length === 0
                    ? '当前没有其他可写入的已挂载硬盘'
                    : '将所选项目复制到其他已挂载硬盘'
                }
              >
                <IconCopy size={13} />
                <span>复制到其他硬盘...</span>
              </button>
            )}

            {selectedPaths.size > 0 && !effectiveReadOnly && (
              <button
                type="button"
                className="btn btn-danger-outline btn-xs"
                disabled={opBusy}
                onClick={() => setDeleteTargets(Array.from(selectedPaths))}
              >
                <IconTrash size={13} />
                <span>删除已选 ({selectedPaths.size})</span>
              </button>
            )}
          </div>

          <span className="muted-text">
            共 {filteredEntries.length} 项
            {truncated ? '（目录文件过多，仅显示前 5,000 项）' : ''}
            {isVirtualRoot
              ? ' · 点击硬盘目录进入浏览'
              : !effectiveReadOnly
                ? ' · 支持将电脑文件直接拖入窗口上传'
                : currentDirWritableOtherTargets.length > 0
                  ? ' · 只读保护模式（仍可复制到其他可写硬盘）'
                  : ' · 只读保护模式'}
          </span>
        </div>

        {uploadState?.active && (
          <div className="alert alert-info finder-banner">
            <IconUpload size={15} />
            <div className="finder-upload-progress">
              <div>
                正在上传 ({uploadState.doneCount + 1}/{uploadState.totalCount})：
                <strong>{uploadState.currentName}</strong> ({uploadState.pct}%)
              </div>
              <div className="progress-track">
                <div className="progress-fill" style={{ width: `${uploadState.pct}%` }} />
              </div>
            </div>
          </div>
        )}

        {errorMsg && (
          <div className="alert alert-danger finder-banner">
            <IconAlert size={15} />
            <span>{errorMsg}</span>
            <button
              type="button"
              className="btn btn-ghost btn-xs alert-close"
              onClick={() => setErrorMsg(null)}
            >
              关闭
            </button>
          </div>
        )}

        {noticeMsg && (
          <div className="alert alert-success finder-banner">
            <span>{noticeMsg.text}</span>
            <div className="btn-row alert-close">
              {noticeMsg.jumpPath && (
                <button
                  type="button"
                  className="btn btn-primary btn-xs"
                  onClick={() => {
                    const dest = noticeMsg.jumpPath!;
                    setNoticeMsg(null);
                    setFilterText('');
                    setCurrentPath(dest);
                  }}
                >
                  前往查看
                </button>
              )}
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                onClick={() => setNoticeMsg(null)}
              >
                关闭
              </button>
            </div>
          </div>
        )}

        {/* File Listing */}
        {loading && entries.length === 0 ? (
          <div className="empty-box">正在读取 Mac 硬盘目录...</div>
        ) : filteredEntries.length === 0 ? (
          <div className="empty-box">
            {filterText
              ? '没有匹配筛选条件的文件。'
              : effectiveReadOnly
                ? '当前目录为空。'
                : '当前文件夹为空，可点击「上传文件」或直接拖拽文件到此区域。'}
          </div>
        ) : viewMode === 'list' ? (
          <div className="table-wrap finder-table-wrap">
            <table className="data-table finder-table">
              <thead>
                <tr>
                  <th style={{ width: 32 }}>
                    <input
                      type="checkbox"
                      aria-label="全选"
                      checked={
                        filteredEntries.length > 0 &&
                        filteredEntries.every((e) => selectedPaths.has(e.path))
                      }
                      onChange={(e) => {
                        if (e.target.checked) {
                          setSelectedPaths(new Set(filteredEntries.map((x) => x.path)));
                        } else {
                          setSelectedPaths(new Set());
                        }
                      }}
                    />
                  </th>
                  <th>名称</th>
                  <th style={{ width: 105 }}>大小</th>
                  <th style={{ width: 155 }}>修改时间</th>
                  <th style={{ width: isMultiDisk && !isVirtualRoot ? 290 : 210 }}>操作</th>
                </tr>
              </thead>
              <tbody>
                {filteredEntries.map((entry) => {
                  const checked = selectedPaths.has(entry.path);
                  const canCrossCopy =
                    isMultiDisk &&
                    !isVirtualRoot &&
                    (entry.kind === 'file' || entry.kind === 'dir');
                  const otherWritableCount = canCrossCopy
                    ? currentDirWritableOtherTargets.length
                    : 0;
                  return (
                    <tr key={entry.path} className={checked ? 'finder-row-selected' : ''}>
                      <td>
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={() => toggleSelect(entry.path)}
                          aria-label={`选择 ${entry.name}`}
                        />
                      </td>
                      <td>
                        <button
                          type="button"
                          className="finder-name-btn"
                          onClick={() => void handleOpenEntry(entry)}
                        >
                          {entry.kind === 'dir' ? (
                            <IconFolder size={16} className="finder-icon-dir" />
                          ) : (
                            <IconFile size={16} className="finder-icon-file" />
                          )}
                          <span>{entry.name}</span>
                          {entry.kind === 'symlink' && (
                            <span className="pill pill-muted">替身/链接</span>
                          )}
                        </button>
                      </td>
                      <td className="mono muted-text">
                        {entry.kind === 'dir' ? '-' : formatBytes(entry.size_bytes)}
                      </td>
                      <td className="mono muted-text">{formatTime(entry.modified_ms)}</td>
                      <td>
                        <div
                          className={`finder-row-actions ${
                            canCrossCopy ? 'finder-row-actions-multi' : ''
                          }`}
                        >
                          {entry.kind === 'file' && (
                            <>
                              <button
                                type="button"
                                className="btn btn-ghost btn-xs"
                                onClick={() => void handleOpenEntry(entry)}
                                title="快速预览"
                              >
                                <IconEye size={13} />
                              </button>
                              <a
                                className="btn btn-ghost btn-xs"
                                href={api.fsDownloadUrl(entry.path, false)}
                                download={entry.name}
                                title="下载到本机"
                              >
                                <IconDownload size={13} />
                              </a>
                            </>
                          )}
                          {canCrossCopy && (
                            <button
                              type="button"
                              className="btn btn-secondary btn-xs finder-cross-copy-btn"
                              disabled={opBusy || otherWritableCount === 0}
                              onClick={() => openCrossDiskCopyModal(entry)}
                              title={
                                otherWritableCount === 0
                                  ? '没有其他可写入的已挂载硬盘'
                                  : '复制到其他硬盘...'
                              }
                            >
                              <IconCopy size={12} />
                              <span>复制到其他盘</span>
                            </button>
                          )}
                          {!effectiveReadOnly && (
                            <>
                              <button
                                type="button"
                                className="btn btn-ghost btn-xs"
                                disabled={opBusy}
                                onClick={() => void handleCopyEntry(entry)}
                                title="盘内秒级克隆/复制副本"
                              >
                                <IconCopy size={13} />
                              </button>
                              <button
                                type="button"
                                className="btn btn-ghost btn-xs"
                                disabled={opBusy}
                                onClick={() => {
                                  setRenameTarget(entry);
                                  setRenameValue(entry.name);
                                }}
                                title="重命名"
                              >
                                <IconEdit size={13} />
                              </button>
                              <button
                                type="button"
                                className="btn btn-ghost btn-xs text-danger"
                                disabled={opBusy}
                                onClick={() => setDeleteTargets([entry.path])}
                                title="删除"
                              >
                                <IconTrash size={13} />
                              </button>
                            </>
                          )}
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        ) : (
          <div className="finder-grid">
            {filteredEntries.map((entry) => (
              <div
                key={entry.path}
                className={`finder-grid-item ${selectedPaths.has(entry.path) ? 'selected' : ''}`}
                onClick={() => toggleSelect(entry.path)}
                onDoubleClick={() => void handleOpenEntry(entry)}
              >
                <div className="finder-grid-icon">
                  {entry.kind === 'dir' ? (
                    <IconFolder size={30} className="finder-icon-dir" />
                  ) : (
                    <IconFile size={30} className="finder-icon-file" />
                  )}
                </div>
                <div className="finder-grid-name" title={entry.name}>
                  {entry.name}
                </div>
                <div className="muted-mono">
                  {entry.kind === 'dir' ? '文件夹' : formatBytes(entry.size_bytes)}
                </div>
              </div>
            ))}
          </div>
        )}
      </section>

      {/* Quick Look Preview Modal */}
      {(previewLoading || previewData) && (
        <div
          className="modal-backdrop"
          onClick={() => {
            if (!previewLoading) setPreviewData(null);
          }}
        >
          <div className="modal-card modal-wide" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <div className="modal-title-row">
                <IconEye size={16} />
                <h2>{previewData?.name || '正在加载预览...'}</h2>
              </div>
              <div className="btn-row">
                {previewData && (
                  <a
                    className="btn btn-primary btn-xs"
                    href={api.fsDownloadUrl(previewData.path, false)}
                    download={previewData.name}
                  >
                    <IconDownload size={13} />
                    <span>下载文件 ({formatBytes(previewData.size_bytes)})</span>
                  </a>
                )}
                <button
                  type="button"
                  className="btn btn-ghost btn-xs"
                  onClick={() => setPreviewData(null)}
                >
                  <IconX size={14} />
                </button>
              </div>
            </div>

            <div className="modal-body">
              {previewLoading ? (
                <div className="empty-box">正在读取文件预览...</div>
              ) : previewData ? (
                <>
                  {previewData.preview_kind === 'image' && (
                    <div className="finder-preview-media">
                      <img
                        src={api.fsDownloadUrl(previewData.path, true)}
                        alt={previewData.name}
                      />
                    </div>
                  )}
                  {previewData.preview_kind === 'video' && (
                    <div className="finder-preview-media">
                      <video controls src={api.fsDownloadUrl(previewData.path, true)} />
                    </div>
                  )}
                  {previewData.preview_kind === 'audio' && (
                    <div className="finder-preview-media">
                      <audio controls src={api.fsDownloadUrl(previewData.path, true)} />
                    </div>
                  )}
                  {previewData.preview_kind === 'pdf' && (
                    <iframe
                      title={previewData.name}
                      className="finder-preview-pdf"
                      src={api.fsDownloadUrl(previewData.path, true)}
                    />
                  )}
                  {previewData.preview_kind === 'text' && (
                    <>
                      {previewData.truncated && (
                        <div className="muted-text">
                          文件较大，此处仅预览前 128 KiB，完整内容请点击右上角「下载文件」。
                        </div>
                      )}
                      <pre className="doc-pre mono">{previewData.text_content ?? ''}</pre>
                    </>
                  )}
                  {previewData.preview_kind === 'binary' && (
                    <div className="empty-box">
                      <p>该文件类型暂不支持网页直接预览，可点击上方按钮高速下载到本机查看。</p>
                      <p className="muted-mono">
                        大小：{formatBytes(previewData.size_bytes)} · 修改时间：
                        {formatTime(previewData.modified_ms)}
                      </p>
                    </div>
                  )}
                </>
              ) : null}
            </div>
          </div>
        </div>
      )}

      {/* Cross-Disk Copy Modal */}
      {crossCopyTarget && (
        <div className="modal-backdrop" onClick={() => !opBusy && setCrossCopyTarget(null)}>
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <div className="modal-title-row">
                <IconCopy size={16} />
                <h2>复制到其他硬盘...</h2>
              </div>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                disabled={opBusy}
                onClick={() => setCrossCopyTarget(null)}
              >
                <IconX size={14} />
              </button>
            </div>
            <form onSubmit={handleCrossDiskCopySubmit} className="modal-body">
              <div>
                <div className="muted-text" style={{ marginBottom: 4 }}>
                  即将复制{crossCopyTarget.kind === 'dir' ? '文件夹' : '文件'}：
                </div>
                <div className="mono" style={{ fontWeight: 600, wordBreak: 'break-all' }}>
                  {crossCopyTarget.path}
                </div>
              </div>

              {crossCopyOptions.length === 0 ? (
                <div className="alert alert-warn">
                  <IconAlert size={15} />
                  <span>当前没有其他可写入的已挂载硬盘，请先以读写模式挂载目标硬盘。</span>
                </div>
              ) : (
                <div className="field">
                  <label>选择目标硬盘 / 卷</label>
                  <div className="copy-dest-list">
                    {crossCopyOptions.map((opt) => {
                      const selected = crossCopyDestRoot === opt.finderRoot;
                      return (
                        <label
                          key={opt.key}
                          className={`copy-dest-item ${selected ? 'selected' : ''}`}
                        >
                          <input
                            type="radio"
                            name="cross-copy-dest"
                            checked={selected}
                            onChange={() => setCrossCopyDestRoot(opt.finderRoot)}
                          />
                          <div className="copy-dest-info">
                            <span className="copy-dest-title">
                              {opt.diskName}
                              {opt.volName ? ` / ${opt.volName}` : ''}
                            </span>
                            <span className="muted-mono">{opt.finderRoot}</span>
                          </div>
                        </label>
                      );
                    })}
                  </div>
                </div>
              )}

              <div className="modal-actions">
                <div className="spacer" />
                <button
                  type="button"
                  className="btn btn-secondary btn-sm"
                  disabled={opBusy}
                  onClick={() => setCrossCopyTarget(null)}
                >
                  取消
                </button>
                <button
                  type="submit"
                  className="btn btn-primary btn-sm"
                  disabled={opBusy || !crossCopyDestRoot || crossCopyOptions.length === 0}
                >
                  {opBusy ? '正在复制...' : '开始复制'}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* New Folder Modal */}
      {mkdirModalOpen && (
        <div className="modal-backdrop" onClick={() => setMkdirModalOpen(false)}>
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <div className="modal-title-row">
                <IconFolder size={16} />
                <h2>新建文件夹</h2>
              </div>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                onClick={() => setMkdirModalOpen(false)}
              >
                <IconX size={14} />
              </button>
            </div>
            <form onSubmit={handleCreateFolder} className="modal-body">
              <div className="field">
                <label htmlFor="finder-new-folder">文件夹名称</label>
                <input
                  id="finder-new-folder"
                  className="input"
                  value={newFolderName}
                  onChange={(e) => setNewFolderName(e.target.value)}
                  placeholder="例如 未命名文件夹"
                  autoFocus
                  required
                />
              </div>
              <div className="modal-actions">
                <div className="spacer" />
                <button
                  type="button"
                  className="btn btn-secondary btn-sm"
                  onClick={() => setMkdirModalOpen(false)}
                >
                  取消
                </button>
                <button type="submit" className="btn btn-primary btn-sm" disabled={opBusy}>
                  创建
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* Rename Modal */}
      {renameTarget && (
        <div className="modal-backdrop" onClick={() => setRenameTarget(null)}>
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <div className="modal-title-row">
                <IconEdit size={16} />
                <h2>重命名</h2>
              </div>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                onClick={() => setRenameTarget(null)}
              >
                <IconX size={14} />
              </button>
            </div>
            <form onSubmit={handleRenameSubmit} className="modal-body">
              <div className="field">
                <label htmlFor="finder-rename-input">新名称</label>
                <input
                  id="finder-rename-input"
                  className="input"
                  value={renameValue}
                  onChange={(e) => setRenameValue(e.target.value)}
                  autoFocus
                  required
                />
              </div>
              <div className="modal-actions">
                <div className="spacer" />
                <button
                  type="button"
                  className="btn btn-secondary btn-sm"
                  onClick={() => setRenameTarget(null)}
                >
                  取消
                </button>
                <button type="submit" className="btn btn-primary btn-sm" disabled={opBusy}>
                  确定重命名
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* Delete Confirm Modal */}
      {deleteTargets.length > 0 && (
        <div className="modal-backdrop" onClick={() => setDeleteTargets([])}>
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <div className="modal-title-row">
                <IconTrash size={16} />
                <h2>确认永久删除</h2>
              </div>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                onClick={() => setDeleteTargets([])}
              >
                <IconX size={14} />
              </button>
            </div>
            <div className="modal-body">
              <p style={{ margin: 0 }}>
                即将从 Mac 硬盘永久删除 <strong>{deleteTargets.length}</strong> 项文件/文件夹（此操作无法撤销）：
              </p>
              <div className="finder-delete-list mono">
                {deleteTargets.slice(0, 8).map((p) => (
                  <div key={p}>{p}</div>
                ))}
                {deleteTargets.length > 8 && <div>... 共 {deleteTargets.length} 项</div>}
              </div>
              <div className="modal-actions">
                <div className="spacer" />
                <button
                  type="button"
                  className="btn btn-secondary btn-sm"
                  onClick={() => setDeleteTargets([])}
                >
                  取消
                </button>
                <button
                  type="button"
                  className="btn btn-danger btn-sm"
                  disabled={opBusy}
                  onClick={() => void handleConfirmDelete()}
                >
                  {opBusy ? '删除中...' : '确认永久删除'}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
