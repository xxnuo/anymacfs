import React, { useCallback, useEffect, useRef, useState } from 'react';
import { FitAddon } from '@xterm/addon-fit';
import { Terminal } from '@xterm/xterm';
import '@xterm/xterm/css/xterm.css';
import { buildTerminalWsUrl } from '../api';
import { IconAlert, IconRefresh, IconTerminal } from './Icons';

type ShellTarget = 'container' | 'guest';
type ConnState = 'disconnected' | 'connecting' | 'connected' | 'error';

interface TerminalPanelProps {
  guestAvailable: boolean;
  runtimeMode?: string;
}

export const TerminalPanel: React.FC<TerminalPanelProps> = ({ guestAvailable, runtimeMode }) => {
  const isNative = runtimeMode === 'native';
  const hostShellLabel = isNative ? '宿主机终端 (Host Shell)' : '容器终端 (Container Shell)';

  const [target, setTarget] = useState<ShellTarget>('container');
  const [connState, setConnState] = useState<ConnState>('disconnected');
  const [statusNote, setStatusNote] = useState<string>('尚未连接终端会话');

  const containerRef = useRef<HTMLDivElement | null>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const targetRef = useRef<ShellTarget>(target);
  const isNativeRef = useRef<boolean>(isNative);

  targetRef.current = target;
  isNativeRef.current = isNative;

  const sendResize = useCallback((cols: number, rows: number) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN && cols > 0 && rows > 0) {
      ws.send(JSON.stringify({ type: 'resize', cols, rows }));
    }
  }, []);

  const disconnect = useCallback((silent = false) => {
    const ws = wsRef.current;
    wsRef.current = null;
    if (ws) {
      try {
        ws.onopen = null;
        ws.onmessage = null;
        ws.onerror = null;
        ws.onclose = null;
        if (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) {
          ws.close(1000, 'user disconnect');
        }
      } catch {
        // Ignore close errors
      }
    }
    if (!silent) {
      setConnState('disconnected');
      setStatusNote('连接已手动断开');
    }
  }, []);

  const connect = useCallback(
    (selectedTarget: ShellTarget) => {
      disconnect(true);
      const term = termRef.current;
      const fit = fitRef.current;
      if (!term || !fit) return;

      try {
        fit.fit();
      } catch {
        // Container may still be settling
      }

      const cols = Math.max(term.cols || 80, 20);
      const rows = Math.max(term.rows || 24, 8);
      const url = buildTerminalWsUrl(selectedTarget, cols, rows);

      setConnState('connecting');
      setStatusNote(
        selectedTarget === 'container'
          ? isNativeRef.current
            ? '正在连接宿主机终端 (Host Shell)...'
            : '正在连接容器终端 (Container Shell)...'
          : '正在连接 macOS Recovery 终端 (Guest Shell)...'
      );

      const ws = new WebSocket(url);
      ws.binaryType = 'arraybuffer';
      wsRef.current = ws;

      ws.onopen = () => {
        if (wsRef.current !== ws) return;
        setConnState('connected');
        setStatusNote(
          selectedTarget === 'container'
            ? isNativeRef.current
              ? '已连接至宿主机 Linux PTY'
              : '已连接至容器 Linux PTY'
            : '已连接至 macOS Recovery PTY'
        );
        try {
          fit.fit();
        } catch {
          // ignore
        }
        sendResize(term.cols, term.rows);
        term.focus();
      };

      ws.onmessage = (ev: MessageEvent) => {
        if (wsRef.current !== ws) return;
        if (ev.data instanceof ArrayBuffer) {
          term.write(new Uint8Array(ev.data));
          return;
        }
        if (typeof ev.data === 'string') {
          try {
            const msg = JSON.parse(ev.data) as {
              type?: string;
              code?: number;
              message?: string;
            };
            if (msg && typeof msg === 'object' && msg.type) {
              if (msg.type === 'exit') {
                const code = msg.code ?? 0;
                term.writeln(`\r\n\x1b[33m[会话已结束，退出码: ${code}]\x1b[0m`);
                setStatusNote(`会话已退出（退出码 ${code}）`);
                setConnState('disconnected');
                return;
              }
              if (msg.type === 'error') {
                const errText = msg.message || '未知终端错误';
                term.writeln(`\r\n\x1b[31m[终端错误] ${errText}\x1b[0m`);
                setStatusNote(`终端错误：${errText}`);
                setConnState('error');
                return;
              }
            }
          } catch {
            // Plain text stream
          }
          term.write(ev.data);
        }
      };

      ws.onerror = () => {
        if (wsRef.current !== ws) return;
        setConnState('error');
        setStatusNote('WebSocket 连接发生错误，请检查服务状态或 Bearer Token 鉴权');
      };

      ws.onclose = (ev: CloseEvent) => {
        if (wsRef.current !== ws) return;
        wsRef.current = null;
        setConnState((prev) => (prev === 'error' ? 'error' : 'disconnected'));
        if (ev.code === 1008 || ev.code === 4401) {
          setStatusNote('连接被拒绝：请检查右上角 Bearer Token 是否有效');
        } else if (ev.code !== 1000) {
          setStatusNote(`连接已断开（关闭码 ${ev.code}${ev.reason ? `: ${ev.reason}` : ''}）`);
        } else {
          setStatusNote('终端连接已关闭');
        }
      };
    },
    [disconnect, sendResize]
  );

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      lineHeight: 1.35,
      fontFamily:
        "'JetBrains Mono', 'Fira Code', 'SFMono-Regular', Menlo, Monaco, Consolas, monospace",
      theme: {
        background: '#0d1117',
        foreground: '#e6edf3',
        cursor: '#58a6ff',
        selectionBackground: 'rgba(88, 166, 255, 0.3)',
      },
      scrollback: 5000,
    });

    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(el);
    fit.fit();

    termRef.current = term;
    fitRef.current = fit;

    const dataDisp = term.onData((data: string) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(data);
      }
    });

    const resizeDisp = term.onResize(({ cols, rows }) => {
      sendResize(cols, rows);
    });

    let resizeTimer: number | undefined;
    const observer = new ResizeObserver(() => {
      window.clearTimeout(resizeTimer);
      resizeTimer = window.setTimeout(() => {
        try {
          fit.fit();
        } catch {
          // ignore
        }
      }, 60);
    });
    observer.observe(el);

    connect(targetRef.current);

    return () => {
      window.clearTimeout(resizeTimer);
      observer.disconnect();
      dataDisp.dispose();
      resizeDisp.dispose();
      disconnect(true);
      term.dispose();
      termRef.current = null;
      fitRef.current = null;
    };
  }, [connect, disconnect, sendResize]);

  const handleSwitchTarget = (next: ShellTarget) => {
    if (next === target) return;
    setTarget(next);
    termRef.current?.clear();
    connect(next);
  };

  const handleClear = () => {
    termRef.current?.clear();
    termRef.current?.focus();
  };

  return (
    <div className="page-stack">
      <section className="card terminal-card">
        <div className="terminal-toolbar">
          <div className="terminal-left">
            <div className="title-with-icon">
              <IconTerminal size={17} />
              <strong>交互式网页终端</strong>
            </div>

            <div className="segmented" role="group" aria-label="终端目标">
              <button
                type="button"
                className={`seg-btn ${target === 'container' ? 'active' : ''}`}
                onClick={() => handleSwitchTarget('container')}
              >
                {hostShellLabel}
              </button>
              <button
                type="button"
                className={`seg-btn ${target === 'guest' ? 'active' : ''}`}
                onClick={() => handleSwitchTarget('guest')}
              >
                macOS Recovery 终端 (Guest Shell)
              </button>
            </div>
          </div>

          <div className="terminal-right">
            <span
              className={`state-badge tone-${
                connState === 'connected'
                  ? 'success'
                  : connState === 'connecting'
                    ? 'info'
                    : connState === 'error'
                      ? 'danger'
                      : 'neutral'
              }`}
            >
              <span className="state-dot" />
              <span>
                {connState === 'connected'
                  ? '已连接'
                  : connState === 'connecting'
                    ? '连接中'
                    : connState === 'error'
                      ? '连接异常'
                      : '已断开'}
              </span>
            </span>

            {connState === 'connected' ? (
              <button
                type="button"
                className="btn btn-danger-outline btn-xs"
                onClick={() => disconnect(false)}
              >
                断开
              </button>
            ) : (
              <button
                type="button"
                className="btn btn-primary btn-xs"
                onClick={() => connect(target)}
              >
                <IconRefresh size={13} />
                <span>重新连接</span>
              </button>
            )}

            <button type="button" className="btn btn-secondary btn-xs" onClick={handleClear}>
              清屏
            </button>
          </div>
        </div>

        {target === 'guest' && !guestAvailable && (
          <div className="alert alert-warn terminal-alert">
            <IconAlert size={15} />
            <span>
              当前会话尚未检测到运行中的 macOS Guest VM。请先在「存储与挂载」页启动挂载，随后点击「重新连接」。
            </span>
          </div>
        )}

        <div className="terminal-status-bar">
          <span className="mono">{statusNote}</span>
          <span className="muted-text">
            {target === 'container'
              ? isNative
                ? '常用检查：ls -la ~/anymacfs-mnt · mount · df -h · anymacfs status'
                : '常用检查：ls -la /mnt/apfs · mount · df -h · anymacfs status'
              : '常用检查：diskutil list · diskutil apfs list · fsck_apfs -n'}
          </span>
        </div>

        <div ref={containerRef} className="xterm-host" />
      </section>
    </div>
  );
};
