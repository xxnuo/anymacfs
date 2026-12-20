import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  api,
  ApiError,
  clearStoredToken,
  getStoredToken,
  registerUnauthorizedHandler,
  setStoredToken,
} from './api';
import { AuthModal } from './components/AuthModal';
import { FinderPanel } from './components/FinderPanel';
import { IconAlert, IconKey } from './components/Icons';
import { LlmDocsPanel } from './components/LlmDocsPanel';
import { StoragePanel } from './components/StoragePanel';
import { TerminalPanel } from './components/TerminalPanel';
import { TopBar, type ActiveTab, type ThemeMode } from './components/TopBar';
import type { StatusResponse } from './types';

function consumeUrlTokenOnce(): string {
  try {
    const url = new URL(window.location.href);
    const tok = url.searchParams.get('token')?.trim();
    if (tok) {
      setStoredToken(tok);
      url.searchParams.delete('token');
      const clean = `${url.pathname}${url.search}${url.hash}`;
      window.history.replaceState({}, '', clean);
      return tok;
    }
  } catch {
    // ignore
  }
  return getStoredToken();
}

function getInitialTheme(): ThemeMode {
  try {
    const saved = window.localStorage.getItem('anymacfs_theme');
    if (saved === 'light' || saved === 'dark') return saved;
  } catch {
    // ignore
  }
  if (typeof window !== 'undefined' && window.matchMedia?.('(prefers-color-scheme: light)').matches) {
    return 'light';
  }
  return 'dark';
}

function getInitialAdvancedMode(): boolean {
  try {
    return window.localStorage.getItem('anymacfs_advanced_mode') === '1';
  } catch {
    return false;
  }
}

export const App: React.FC = () => {
  const [activeTab, setActiveTab] = useState<ActiveTab>('storage');
  const [finderNav, setFinderNav] = useState<{ path: string; seq: number }>({ path: '/', seq: 0 });
  const [terminalMounted, setTerminalMounted] = useState(false);
  const [theme, setTheme] = useState<ThemeMode>(getInitialTheme);
  const [advancedMode, setAdvancedMode] = useState<boolean>(getInitialAdvancedMode);

  const [status, setStatus] = useState<StatusResponse | null>(null);
  const [statusError, setStatusError] = useState<string | null>(null);
  const [ioRate, setIoRate] = useState({ readBps: 0, writeBps: 0 });

  const [token, setToken] = useState<string>(() => consumeUrlTokenOnce());
  const [authModalOpen, setAuthModalOpen] = useState(false);
  const [authRequiredFlag, setAuthRequiredFlag] = useState(false);
  const autoPromptedRef = useRef(false);

  const prevStatsRef = useRef<{
    readBytes: number;
    writeBytes: number;
    ts: number;
  } | null>(null);

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme);
    try {
      window.localStorage.setItem('anymacfs_theme', theme);
    } catch {
      // ignore
    }
  }, [theme]);

  useEffect(() => {
    try {
      window.localStorage.setItem('anymacfs_advanced_mode', advancedMode ? '1' : '0');
    } catch {
      // ignore
    }
    if (!advancedMode && (activeTab === 'terminal' || activeTab === 'docs')) {
      setActiveTab('storage');
    }
  }, [advancedMode, activeTab]);

  useEffect(() => {
    if (activeTab === 'terminal') {
      setTerminalMounted(true);
    }
  }, [activeTab]);

  useEffect(() => {
    registerUnauthorizedHandler(() => {
      setAuthRequiredFlag(true);
      if (!autoPromptedRef.current) {
        autoPromptedRef.current = true;
        setAuthModalOpen(true);
      }
    });
  }, []);

  const refreshStatus = useCallback(async () => {
    try {
      const data = await api.getStatus();
      setStatus(data);
      setStatusError(null);

      if (data.auth_required && !getStoredToken()) {
        setAuthRequiredFlag(true);
        if (!autoPromptedRef.current) {
          autoPromptedRef.current = true;
          setAuthModalOpen(true);
        }
      } else if (!data.auth_required) {
        setAuthRequiredFlag(false);
      }

      const now = Date.now();
      const readBytes =
        data.stats?.read_bytes ??
        (data.mounts ?? []).reduce((acc, m) => acc + (m.stats?.read_bytes ?? 0), 0);
      const writeBytes =
        data.stats?.write_bytes ??
        (data.mounts ?? []).reduce((acc, m) => acc + (m.stats?.write_bytes ?? 0), 0);
      const prev = prevStatsRef.current;

      if (prev && now > prev.ts) {
        const dtSec = (now - prev.ts) / 1000;
        const dRead = Math.max(0, readBytes - prev.readBytes);
        const dWrite = Math.max(0, writeBytes - prev.writeBytes);
        setIoRate({
          readBps: dRead / dtSec,
          writeBps: dWrite / dtSec,
        });
      }
      prevStatsRef.current = { readBytes, writeBytes, ts: now };
    } catch (err) {
      if (err instanceof ApiError && err.status === 401) {
        setStatusError('需要输入访问口令以继续操作');
        setAuthRequiredFlag(true);
      } else {
        setStatusError(err instanceof Error ? err.message : '无法连接到 anymacfs 后台服务');
      }
    }
  }, []);

  const hasTransitionalMount =
    (status?.mounts ?? []).some((m) => {
      const p = (m.phase || '').toLowerCase();
      return p === 'booting' || p === 'unmounting';
    }) ||
    (status?.state || 'idle').toLowerCase() === 'booting' ||
    (status?.state || 'idle').toLowerCase() === 'unmounting';

  useEffect(() => {
    void refreshStatus();
    const intervalMs = hasTransitionalMount ? 800 : 2000;
    const timer = window.setInterval(() => {
      void refreshStatus();
    }, intervalMs);
    return () => window.clearInterval(timer);
  }, [refreshStatus, hasTransitionalMount]);

  const handleSaveToken = (nextToken: string) => {
    setStoredToken(nextToken);
    setToken(nextToken);
    setAuthModalOpen(false);
    autoPromptedRef.current = false;
    void refreshStatus();
  };

  const handleClearToken = () => {
    clearStoredToken();
    setToken('');
    setAuthModalOpen(false);
    void refreshStatus();
  };

  const handleOpenFinder = useCallback((subpath?: string) => {
    setFinderNav((prev) => ({ path: subpath || '/', seq: prev.seq + 1 }));
    setActiveTab('finder');
  }, []);

  const mounts = status?.mounts ?? [];
  const stateLower = (status?.state || 'idle').toLowerCase();
  const hasMountedDisk =
    mounts.some((m) => (m.phase || '').toLowerCase() === 'mounted') || stateLower === 'mounted';
  const guestAvailable =
    mounts.some((m) => {
      const p = (m.phase || '').toLowerCase();
      return p === 'mounted' || p === 'locked' || p === 'booting';
    }) ||
    stateLower === 'mounted' ||
    stateLower === 'locked' ||
    stateLower === 'booting';
  const platformLabel =
    status?.runtime_mode === 'container'
      ? 'Docker 容器环境'
      : status?.desktop_gui
        ? 'Linux 桌面环境'
        : 'Linux 本机环境';

  return (
    <div className="app-shell">
      <TopBar
        activeTab={activeTab}
        onSelectTab={(tab) => {
          if (tab === 'finder' && !hasMountedDisk) return;
          setActiveTab(tab);
        }}
        status={status}
        ioRate={ioRate}
        hasToken={Boolean(token)}
        authRequired={Boolean(status?.auth_required)}
        authPromptActive={authRequiredFlag && !token}
        onOpenAuth={() => setAuthModalOpen(true)}
        theme={theme}
        onToggleTheme={() => setTheme((t) => (t === 'dark' ? 'light' : 'dark'))}
        advancedMode={advancedMode}
        onToggleAdvanced={() => setAdvancedMode((v) => !v)}
      />

      <main className="main-container">
        {authRequiredFlag && !token && (
          <div className="alert alert-warn auth-banner">
            <IconKey size={16} />
            <span>当前服务已启用访问口令保护，请点击右侧按钮填入令牌后继续。</span>
            <button
              type="button"
              className="btn btn-primary btn-xs alert-close"
              onClick={() => setAuthModalOpen(true)}
            >
              填写口令
            </button>
          </div>
        )}

        {statusError && !(authRequiredFlag && !token) && (
          <div className="alert alert-danger auth-banner">
            <IconAlert size={16} />
            <span>{statusError}</span>
          </div>
        )}

        <div className={activeTab === 'storage' ? '' : 'tab-hidden'}>
          <StoragePanel
            status={status}
            onRefreshStatus={refreshStatus}
            onOpenFinder={handleOpenFinder}
            advancedMode={advancedMode}
          />
        </div>

        <div className={activeTab === 'finder' ? '' : 'tab-hidden'}>
          <FinderPanel
            status={status}
            initialPath={finderNav.path}
            navSeq={finderNav.seq}
            active={activeTab === 'finder'}
            onGoToStorage={() => setActiveTab('storage')}
          />
        </div>

        {advancedMode && terminalMounted && (
          <div className={activeTab === 'terminal' ? '' : 'tab-hidden'}>
            <TerminalPanel guestAvailable={guestAvailable} runtimeMode={status?.runtime_mode} />
          </div>
        )}

        {advancedMode && (
          <div className={activeTab === 'docs' ? '' : 'tab-hidden'}>
            <LlmDocsPanel />
          </div>
        )}
      </main>

      <footer className="app-footer">
        <div className="footer-inner">
          <span>anymacfs · 苹果原版驱动安全读写 · 拔下数据线前请先点击「安全弹出」</span>
          <span className="muted-text">
            {platformLabel}
            {advancedMode && status?.pid ? ` · PID ${status.pid}` : ''}
            {advancedMode && status?.network_mode && status.network_mode !== 'idle'
              ? ` · ${status.network_mode}`
              : ''}
            {advancedMode && status?.mtu ? ` · MTU ${status.mtu}` : ''}
          </span>
        </div>
      </footer>

      <AuthModal
        open={authModalOpen}
        required={authRequiredFlag}
        initialToken={token}
        onSave={handleSaveToken}
        onClear={handleClearToken}
        onClose={() => setAuthModalOpen(false)}
      />
    </div>
  );
};

export default App;
