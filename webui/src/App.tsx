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
import { IconAlert, IconKey } from './components/Icons';
import { LlmDocsPanel } from './components/LlmDocsPanel';
import { StoragePanel } from './components/StoragePanel';
import { TerminalPanel } from './components/TerminalPanel';
import { TopBar, type ActiveTab, type ThemeMode } from './components/TopBar';
import type { StatusResponse } from './types';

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

export const App: React.FC = () => {
  const [activeTab, setActiveTab] = useState<ActiveTab>('storage');
  const [terminalMounted, setTerminalMounted] = useState(false);
  const [theme, setTheme] = useState<ThemeMode>(getInitialTheme);

  const [status, setStatus] = useState<StatusResponse | null>(null);
  const [statusError, setStatusError] = useState<string | null>(null);
  const [ioRate, setIoRate] = useState({ readBps: 0, writeBps: 0 });

  const [token, setToken] = useState<string>(() => getStoredToken());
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
      const readBytes = data.stats?.read_bytes ?? 0;
      const writeBytes = data.stats?.write_bytes ?? 0;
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
        setStatusError('访问受限：需要配置有效的 Bearer Token');
        setAuthRequiredFlag(true);
      } else {
        setStatusError(err instanceof Error ? err.message : '无法连接到 anymacfs 后端');
      }
    }
  }, []);

  useEffect(() => {
    void refreshStatus();
    const timer = window.setInterval(() => {
      void refreshStatus();
    }, 2000);
    return () => window.clearInterval(timer);
  }, [refreshStatus]);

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

  const stateLower = (status?.state || 'idle').toLowerCase();
  const guestAvailable =
    stateLower === 'mounted' || stateLower === 'locked' || stateLower === 'booting';

  return (
    <div className="app-shell">
      <TopBar
        activeTab={activeTab}
        onSelectTab={setActiveTab}
        status={status}
        ioRate={ioRate}
        hasToken={Boolean(token)}
        authPromptActive={authRequiredFlag && !token}
        onOpenAuth={() => setAuthModalOpen(true)}
        theme={theme}
        onToggleTheme={() => setTheme((t) => (t === 'dark' ? 'light' : 'dark'))}
      />

      <main className="main-container">
        {authRequiredFlag && !token && (
          <div className="alert alert-warn auth-banner">
            <IconKey size={16} />
            <span>
              后端已启用 Token 鉴权（<code>WEB_TOKEN</code>）。请点击右侧按钮填入访问令牌后继续操作。
            </span>
            <button
              type="button"
              className="btn btn-primary btn-xs alert-close"
              onClick={() => setAuthModalOpen(true)}
            >
              填写 Token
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
          <StoragePanel status={status} onRefreshStatus={refreshStatus} />
        </div>

        {terminalMounted && (
          <div className={activeTab === 'terminal' ? '' : 'tab-hidden'}>
            <TerminalPanel guestAvailable={guestAvailable} runtimeMode={status?.runtime_mode} />
          </div>
        )}

        <div className={activeTab === 'docs' ? '' : 'tab-hidden'}>
          <LlmDocsPanel />
        </div>
      </main>

      <footer className="app-footer">
        <div className="footer-inner">
          <span>anymacfs WebUI · macOS 原版 APFS / HFS+ 存储挂载网关</span>
          <span className="mono muted-text">
            {status?.pid ? `PID ${status.pid}` : '未挂载'}
            {status?.macos_version ? ` · macOS ${status.macos_version}` : ''}
            {status?.network_mode ? ` · ${status.network_mode}` : ''}
            {status?.mtu ? ` · MTU ${status.mtu}` : ''}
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
