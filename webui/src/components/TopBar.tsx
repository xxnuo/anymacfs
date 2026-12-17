import React from 'react';
import type { StatusResponse } from '../types';
import { formatBytes, formatCount, formatRate, getStateMeta } from '../utils';
import { IconBook, IconDisk, IconKey, IconMoon, IconSun, IconTerminal } from './Icons';

export type ActiveTab = 'storage' | 'terminal' | 'docs';
export type ThemeMode = 'dark' | 'light';

interface TopBarProps {
  activeTab: ActiveTab;
  onSelectTab: (tab: ActiveTab) => void;
  status: StatusResponse | null;
  ioRate: { readBps: number; writeBps: number };
  hasToken: boolean;
  authPromptActive: boolean;
  onOpenAuth: () => void;
  theme: ThemeMode;
  onToggleTheme: () => void;
}

export const TopBar: React.FC<TopBarProps> = ({
  activeTab,
  onSelectTab,
  status,
  ioRate,
  hasToken,
  authPromptActive,
  onOpenAuth,
  theme,
  onToggleTheme,
}) => {
  const stateMeta = getStateMeta(status?.state);
  const stats = status?.stats;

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
              <span className="brand-sub">APFS / HFS+ 存储网关</span>
            </div>
          </div>

          <nav className="nav-tabs" aria-label="主导航">
            <button
              type="button"
              className={`nav-tab ${activeTab === 'storage' ? 'active' : ''}`}
              onClick={() => onSelectTab('storage')}
            >
              <IconDisk size={15} />
              <span>存储与挂载</span>
            </button>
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
              <span>LLM API 文档</span>
            </button>
          </nav>
        </div>

        <div className="topbar-right">
          <div className="telemetry-strip" title="实时 FUSE3 吞吐与操作计数">
            <div className="telemetry-item">
              <span className="telemetry-label">读</span>
              <span className="telemetry-value mono">
                {formatRate(ioRate.readBps)}
              </span>
              <span className="telemetry-sub mono">({formatBytes(stats?.read_bytes ?? 0)})</span>
            </div>
            <div className="telemetry-sep" />
            <div className="telemetry-item">
              <span className="telemetry-label">写</span>
              <span className="telemetry-value mono">
                {formatRate(ioRate.writeBps)}
              </span>
              <span className="telemetry-sub mono">({formatBytes(stats?.write_bytes ?? 0)})</span>
            </div>
            <div className="telemetry-sep" />
            <div className="telemetry-item">
              <span className="telemetry-label">Ops</span>
              <span className="telemetry-value mono">{formatCount(stats?.ops_total ?? 0)}</span>
            </div>
          </div>

          {status?.active_snapshot && (
            <span
              className="pill pill-warn"
              title={`当前处于只读 APFS 本地快照视图: ${status.active_snapshot}`}
            >
              快照只读: {status.active_snapshot}
            </span>
          )}

          {status?.auto_slept && (status?.state || '').toLowerCase() === 'idle' && (
            <span className="pill pill-info" title="空闲自动休眠已释放 QEMU 内存">
              已休眠
            </span>
          )}

          <span className={`state-badge tone-${stateMeta.tone}`} title={stateMeta.zhLabel}>
            <span className="state-dot" />
            <span>{stateMeta.badgeText}</span>
            <span className="state-zh">· {stateMeta.zhLabel}</span>
          </span>

          <button
            type="button"
            className={`btn btn-ghost btn-sm ${authPromptActive ? 'btn-warn-outline' : ''}`}
            onClick={onOpenAuth}
            title="配置 Bearer Token（仅保存在当前会话 sessionStorage）"
          >
            <IconKey size={14} />
            <span>{hasToken ? 'Token 已配置' : '配置 Token'}</span>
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
