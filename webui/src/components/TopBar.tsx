import React from 'react';
import type { StatusResponse } from '../types';
import { formatCount, formatRate, getStateMeta } from '../utils';
import {
  IconBook,
  IconDisk,
  IconFolder,
  IconKey,
  IconMoon,
  IconSliders,
  IconSun,
  IconTerminal,
} from './Icons';

export type ActiveTab = 'storage' | 'finder' | 'terminal' | 'docs';
export type ThemeMode = 'dark' | 'light';

interface TopBarProps {
  activeTab: ActiveTab;
  onSelectTab: (tab: ActiveTab) => void;
  status: StatusResponse | null;
  ioRate: { readBps: number; writeBps: number };
  hasToken: boolean;
  authRequired: boolean;
  authPromptActive: boolean;
  onOpenAuth: () => void;
  theme: ThemeMode;
  onToggleTheme: () => void;
  advancedMode: boolean;
  onToggleAdvanced: () => void;
}

export const TopBar: React.FC<TopBarProps> = ({
  activeTab,
  onSelectTab,
  status,
  ioRate,
  hasToken,
  authRequired,
  authPromptActive,
  onOpenAuth,
  theme,
  onToggleTheme,
  advancedMode,
  onToggleAdvanced,
}) => {
  const stateLower = (status?.state || 'idle').toLowerCase();
  const mounts = status?.mounts ?? [];
  const activeMounts = mounts.filter((m) => (m.phase || '').toLowerCase() !== 'idle');
  const mountedMounts = activeMounts.filter((m) => (m.phase || '').toLowerCase() === 'mounted');
  const bootingCount = activeMounts.filter((m) => (m.phase || '').toLowerCase() === 'booting').length;
  const lockedCount = activeMounts.filter((m) => (m.phase || '').toLowerCase() === 'locked').length;
  const unmountingCount = activeMounts.filter(
    (m) => (m.phase || '').toLowerCase() === 'unmounting'
  ).length;
  const errorCount = activeMounts.filter((m) => (m.phase || '').toLowerCase() === 'error').length;

  const hasMountEntries = mounts.length > 0;
  const mountedCount = hasMountEntries ? mountedMounts.length : stateLower === 'mounted' ? 1 : 0;
  const activeCount = hasMountEntries ? activeMounts.length : stateLower !== 'idle' ? 1 : 0;
  const isMounted = mountedCount >= 1;
  const allMountedReadOnly =
    mountedMounts.length > 0
      ? mountedMounts.every((m) => m.read_only)
      : Boolean(status?.read_only);
  const snapshotMounts = mountedMounts.filter((m) => Boolean(m.active_snapshot));
  const stats = status?.stats;
  const totalOps =
    stats?.ops_total ??
    mounts.reduce((acc, m) => acc + (m.stats?.ops_total ?? 0), 0);

  const badgeTone: ReturnType<typeof getStateMeta>['tone'] = (() => {
    if (hasMountEntries) {
      if (lockedCount > 0) return 'warn';
      if (mountedCount > 0) return 'success';
      if (bootingCount > 0 || unmountingCount > 0) return 'info';
      if (errorCount > 0) return 'danger';
      return 'neutral';
    }
    return getStateMeta(status?.state).tone;
  })();

  const friendlyStateLabel = (() => {
    if (mountedCount >= 2) {
      const roSuffix = allMountedReadOnly ? ' · 只读保护' : '';
      return `已挂载 ${mountedCount} 块硬盘${roSuffix}`;
    }
    if (mountedCount === 1) {
      if (lockedCount > 0) return '已挂载 1 块 · 有硬盘待解锁';
      if (bootingCount > 0) return '已挂载 1 块 · 连接新盘中';
      return allMountedReadOnly ? '已挂载 · 只读保护' : '已挂载 · 可读写';
    }
    if (unmountingCount > 0) {
      return unmountingCount >= 2
        ? `正在安全弹出 ${unmountingCount} 块硬盘...`
        : '正在安全弹出...';
    }
    if (bootingCount > 0 || stateLower === 'booting') {
      return bootingCount >= 2 ? `正在连接 ${bootingCount} 块硬盘...` : '正在连接硬盘...';
    }
    if (lockedCount > 0 || stateLower === 'locked') {
      return lockedCount >= 2 ? `${lockedCount} 块硬盘等待解锁` : '等待密码解锁';
    }
    if (errorCount > 0 || stateLower === 'error') return '需要处理';
    return '待机就绪';
  })();

  const stateTitle = (() => {
    if (activeCount >= 2) {
      const parts = [`当前共 ${activeCount} 块硬盘活跃`];
      if (mountedCount > 0) parts.push(`已就绪 ${mountedCount}`);
      if (bootingCount > 0) parts.push(`连接中 ${bootingCount}`);
      if (lockedCount > 0) parts.push(`待解锁 ${lockedCount}`);
      if (unmountingCount > 0) parts.push(`弹出中 ${unmountingCount}`);
      if (errorCount > 0) parts.push(`异常 ${errorCount}`);
      return parts.join('，');
    }
    return friendlyStateLabel;
  })();

  return (
    <header className="topbar">
      <div className="topbar-inner">
        <div className="topbar-left">
          <div className="brand">
            <span className="brand-mark">
              <IconDisk size={18} />
            </span>
            <div className="brand-text">
              <span className="brand-name">anymacfs</span>
              <span className="brand-sub">Mac 硬盘读写助手</span>
            </div>
          </div>

          <nav className="nav-tabs" aria-label="主导航">
            <button
              type="button"
              className={`nav-tab ${activeTab === 'storage' ? 'active' : ''}`}
              onClick={() => onSelectTab('storage')}
            >
              <IconDisk size={15} />
              <span>我的硬盘</span>
            </button>
            <button
              type="button"
              className={`nav-tab ${activeTab === 'finder' ? 'active' : ''}`}
              disabled={!isMounted}
              onClick={() => onSelectTab('finder')}
              title={isMounted ? '浏览与管理已挂载的 Mac 硬盘文件' : '请先挂载至少一块 Mac 硬盘'}
            >
              <IconFolder size={15} />
              <span>文件管理 (Finder)</span>
              {mountedCount >= 2 ? (
                <span className="tab-count-badge" title={`已挂载 ${mountedCount} 块硬盘`}>
                  {mountedCount}
                </span>
              ) : (
                isMounted && <span className="tab-live-dot" aria-hidden="true" />
              )}
            </button>
            {advancedMode && (
              <>
                <button
                  type="button"
                  className={`nav-tab ${activeTab === 'terminal' ? 'active' : ''}`}
                  onClick={() => onSelectTab('terminal')}
                >
                  <IconTerminal size={15} />
                  <span>网页终端</span>
                </button>
                <button
                  type="button"
                  className={`nav-tab ${activeTab === 'docs' ? 'active' : ''}`}
                  onClick={() => onSelectTab('docs')}
                >
                  <IconBook size={15} />
                  <span>自动化 API</span>
                </button>
              </>
            )}
          </nav>
        </div>

        <div className="topbar-right">
          {isMounted && (
            <div className="telemetry-strip" title="当前实时硬盘读写速度">
              <div className="telemetry-item">
                <span className="telemetry-label">读</span>
                <span className="telemetry-value mono">{formatRate(ioRate.readBps)}</span>
              </div>
              <div className="telemetry-sep" />
              <div className="telemetry-item">
                <span className="telemetry-label">写</span>
                <span className="telemetry-value mono">{formatRate(ioRate.writeBps)}</span>
              </div>
              {advancedMode && (
                <>
                  <div className="telemetry-sep" />
                  <div className="telemetry-item">
                    <span className="telemetry-label">Ops</span>
                    <span className="telemetry-value mono">{formatCount(totalOps)}</span>
                  </div>
                </>
              )}
            </div>
          )}

          {snapshotMounts.length >= 2 ? (
            <span
              className="pill pill-warn"
              title={`当前有 ${snapshotMounts.length} 块硬盘处于只读快照视图`}
            >
              {snapshotMounts.length} 块快照只读
            </span>
          ) : snapshotMounts.length === 1 && snapshotMounts[0].active_snapshot ? (
            <span
              className="pill pill-warn"
              title={`当前处于只读 APFS 本地快照视图: ${snapshotMounts[0].active_snapshot}`}
            >
              快照只读: {snapshotMounts[0].active_snapshot}
            </span>
          ) : (
            !hasMountEntries &&
            status?.active_snapshot && (
              <span
                className="pill pill-warn"
                title={`当前处于只读 APFS 本地快照视图: ${status.active_snapshot}`}
              >
                快照只读: {status.active_snapshot}
              </span>
            )
          )}

          {status?.auto_slept && activeCount === 0 && (
            <span className="pill pill-info" title="空闲自动休眠已释放内存">
              已休眠省电
            </span>
          )}

          {activeCount >= 2 && mountedCount < activeCount && (
            <span className="pill pill-info" title={stateTitle}>
              活跃 {activeCount} 块
            </span>
          )}

          <span className={`state-badge tone-${badgeTone}`} title={stateTitle}>
            <span className="state-dot" />
            <span>{friendlyStateLabel}</span>
          </span>

          {(authRequired || authPromptActive || hasToken) && (
            <button
              type="button"
              className={`btn btn-ghost btn-sm ${authPromptActive ? 'btn-warn-outline' : ''}`}
              onClick={onOpenAuth}
              title="配置访问口令"
            >
              <IconKey size={14} />
              <span>{hasToken ? '已授权' : '输入口令'}</span>
            </button>
          )}

          <button
            type="button"
            className={`btn btn-sm ${advancedMode ? 'btn-secondary' : 'btn-ghost'}`}
            onClick={onToggleAdvanced}
            title="切换高级模式（显示网页终端、自动化 API 与底层参数）"
          >
            <IconSliders size={14} />
            <span>{advancedMode ? '高级模式' : '高级'}</span>
          </button>

          <button
            type="button"
            className="btn btn-ghost btn-icon"
            onClick={onToggleTheme}
            title={theme === 'dark' ? '切换为亮色模式' : '切换为暗色模式'}
            aria-label="切换主题"
          >
            {theme === 'dark' ? <IconSun size={15} /> : <IconMoon size={15} />}
          </button>
        </div>
      </div>
    </header>
  );
};
