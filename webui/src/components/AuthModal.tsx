import React, { useEffect, useState } from 'react';
import { IconKey, IconShield } from './Icons';

interface AuthModalProps {
  open: boolean;
  required: boolean;
  initialToken: string;
  onSave: (token: string) => void;
  onClear: () => void;
  onClose: () => void;
}

export const AuthModal: React.FC<AuthModalProps> = ({
  open,
  required,
  initialToken,
  onSave,
  onClear,
  onClose,
}) => {
  const [value, setValue] = useState(initialToken);
  const [showPlain, setShowPlain] = useState(false);

  useEffect(() => {
    if (open) {
      setValue(initialToken);
      setShowPlain(false);
    }
  }, [open, initialToken]);

  if (!open) return null;

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    onSave(value.trim());
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="auth-modal-title">
      <div className="modal-card">
        <div className="modal-header">
          <div className="modal-title-row">
            <IconKey size={18} />
            <h2 id="auth-modal-title">WebUI 访问令牌 (Bearer Token)</h2>
          </div>
          <button type="button" className="btn btn-ghost btn-sm" onClick={onClose}>
            关闭
          </button>
        </div>

        <form onSubmit={handleSubmit} className="modal-body">
          {required ? (
            <div className="alert alert-warn">
              <IconShield size={16} />
              <span>
                当前后端开启了访问鉴权（返回 401 或 <code>auth_required=true</code>）。请输入启动日志输出的{' '}
                <code>WEB_TOKEN</code> 以访问管理接口与终端。
              </span>
            </div>
          ) : (
            <p className="muted-text">
              设置 <code>Authorization: Bearer &lt;token&gt;</code> 请求头（WebSocket 终端将通过{' '}
              <code>?token=</code> 参数传递）。令牌仅保存在浏览器当前标签页的{' '}
              <code>sessionStorage</code> 中，关闭页面后自动清除。
            </p>
          )}

          <div className="field">
            <label htmlFor="web-token-input">Bearer Token</label>
            <div className="input-group">
              <input
                id="web-token-input"
                type={showPlain ? 'text' : 'password'}
                className="input mono"
                value={value}
                onChange={(e) => setValue(e.target.value)}
                placeholder="输入 24 位或自定义 WEB_TOKEN"
                autoFocus
                autoComplete="off"
                spellCheck={false}
              />
              <button
                type="button"
                className="btn btn-secondary btn-sm"
                onClick={() => setShowPlain((v) => !v)}
              >
                {showPlain ? '隐藏' : '显示'}
              </button>
            </div>
          </div>

          <div className="modal-actions">
            {initialToken && (
              <button
                type="button"
                className="btn btn-danger-outline"
                onClick={() => {
                  setValue('');
                  onClear();
                }}
              >
                清除当前 Token
              </button>
            )}
            <div className="spacer" />
            <button type="button" className="btn btn-secondary" onClick={onClose}>
              取消
            </button>
            <button type="submit" className="btn btn-primary">
              保存到会话并重试
            </button>
          </div>
        </form>
      </div>
    </div>
  );
};
