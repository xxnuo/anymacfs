import React, { useCallback, useEffect, useMemo, useState } from 'react';
import { api } from '../api';
import type { LlmGuideResponse } from '../types';
import { CopyButton } from './CopyButton';
import { IconBook, IconDownload, IconPlay, IconRefresh } from './Icons';

type DocSubTab = 'llms' | 'guide' | 'docs' | 'openapi';

export const LlmDocsPanel: React.FC = () => {
  const [subTab, setSubTab] = useState<DocSubTab>('llms');
  const [llmsTxt, setLlmsTxt] = useState<string>('');
  const [llmGuide, setLlmGuide] = useState<LlmGuideResponse | null>(null);
  const [docsMarkdown, setDocsMarkdown] = useState<string>('');
  const [openApiRaw, setOpenApiRaw] = useState<string>('');
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);

  const [probeBusy, setProbeBusy] = useState(false);
  const [probeResult, setProbeResult] = useState<{
    httpStatus: number;
    latencyMs: number;
    bodyText: string;
  } | null>(null);
  const [probeError, setProbeError] = useState<string | null>(null);

  const loadAllDocs = useCallback(async () => {
    setLoading(true);
    setLoadError(null);
    try {
      const [llmsRes, guideRes, docsRes, openApiRes] = await Promise.allSettled([
        api.getLlmsTxt(),
        api.getLlmGuide(),
        api.getDocsMarkdown(),
        api.getOpenApiRaw(),
      ]);

      if (llmsRes.status === 'fulfilled') setLlmsTxt(llmsRes.value);
      if (guideRes.status === 'fulfilled') setLlmGuide(guideRes.value);
      if (docsRes.status === 'fulfilled') setDocsMarkdown(docsRes.value);
      if (openApiRes.status === 'fulfilled') {
        try {
          setOpenApiRaw(JSON.stringify(JSON.parse(openApiRes.value), null, 2));
        } catch {
          setOpenApiRaw(openApiRes.value);
        }
      }

      if (
        llmsRes.status === 'rejected' &&
        guideRes.status === 'rejected' &&
        docsRes.status === 'rejected'
      ) {
        setLoadError('无法拉取 LLM API 文档端点，请确认 anymacfs Web 服务已启动。');
      }
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void loadAllDocs();
  }, [loadAllDocs]);

  const handleProbeStatus = async () => {
    setProbeBusy(true);
    setProbeError(null);
    try {
      const result = await api.probeStatusRaw();
      setProbeResult(result);
    } catch (err) {
      setProbeError(err instanceof Error ? err.message : '请求失败');
    } finally {
      setProbeBusy(false);
    }
  };

  const baseOrigin = typeof window !== 'undefined' ? window.location.origin : 'http://127.0.0.1:8080';

  const curlSnippets = useMemo(
    () => [
      {
        title: '1. 扫描宿主机磁盘与镜像 (GET /api/v1/disks)',
        cmd: `curl -sS -H "Authorization: Bearer $WEB_TOKEN" "${baseOrigin}/api/v1/disks" | jq .`,
      },
      {
        title: '2. 挂载 APFS / HFS+ 或解锁 FileVault (POST /api/v1/mount)',
        cmd: `curl -sS -X POST "${baseOrigin}/api/v1/mount" \\\n  -H "Authorization: Bearer $WEB_TOKEN" \\\n  -H "Content-Type: application/json" \\\n  -d '{"target":"/dev/sdb","mount_point":"/mnt/apfs","read_only":false,"ignore_permissions":true}'`,
      },
      {
        title: '3. 查询会话状态与挂载卷 (GET /api/v1/status)',
        cmd: `curl -sS -H "Authorization: Bearer $WEB_TOKEN" "${baseOrigin}/api/v1/status" | jq .`,
      },
      {
        title: '4. 获取宿主机读写目录使用方式 (GET /api/v1/usage)',
        cmd: `curl -sS -H "Authorization: Bearer $WEB_TOKEN" "${baseOrigin}/api/v1/usage" | jq .`,
      },
      {
        title: '5. 查询与创建 APFS 本地快照 (GET /api/v1/snapshots, POST /api/v1/snapshots/create)',
        cmd: `curl -sS -H "Authorization: Bearer $WEB_TOKEN" "${baseOrigin}/api/v1/snapshots?device=disk2s1" | jq .\ncurl -sS -X POST "${baseOrigin}/api/v1/snapshots/create" \\\n  -H "Authorization: Bearer $WEB_TOKEN" \\\n  -H "Content-Type: application/json" \\\n  -d '{"device":"disk2s1","snapshot_name":"r3_snap_1"}'`,
      },
      {
        title: '6. 只读挂载 APFS 快照或切回实时卷 (POST /api/v1/snapshots/mount)',
        cmd: `# 只读挂载快照\ncurl -sS -X POST "${baseOrigin}/api/v1/snapshots/mount" \\\n  -H "Authorization: Bearer $WEB_TOKEN" \\\n  -H "Content-Type: application/json" \\\n  -d '{"device":"disk2s1","snapshot_name":"r3_snap_1"}'\n# 切回实时读写卷 (snapshot_name 置空)\ncurl -sS -X POST "${baseOrigin}/api/v1/snapshots/mount" \\\n  -H "Authorization: Bearer $WEB_TOKEN" \\\n  -H "Content-Type: application/json" \\\n  -d '{"device":"disk2s1","snapshot_name":null}'`,
      },
      {
        title: '7. 空闲自动休眠设置与热唤醒 (POST /api/v1/settings/idle, POST /api/v1/wake)',
        cmd: `curl -sS -X POST "${baseOrigin}/api/v1/settings/idle" \\\n  -H "Authorization: Bearer $WEB_TOKEN" \\\n  -H "Content-Type: application/json" \\\n  -d '{"idle_timeout_secs":300}'\ncurl -sS -X POST -H "Authorization: Bearer $WEB_TOKEN" "${baseOrigin}/api/v1/wake"`,
      },
      {
        title: '8. 安全弹出并卸载 VM (POST /api/v1/unmount)',
        cmd: `curl -sS -X POST "${baseOrigin}/api/v1/unmount" \\\n  -H "Authorization: Bearer $WEB_TOKEN" \\\n  -H "Content-Type: application/json" \\\n  -d '{"force":false}'`,
      },
    ],
    [baseOrigin]
  );

  const guideFormatted = useMemo(
    () => (llmGuide ? JSON.stringify(llmGuide, null, 2) : ''),
    [llmGuide]
  );

  return (
    <div className="page-stack">
      {/* Live API Probe Card */}
      <section className="card">
        <div className="card-header">
          <div className="title-with-icon">
            <IconBook size={18} />
            <div>
              <h2 className="card-title">面向 LLM 与自动化的 API 操作说明</h2>
              <p className="card-subtitle">
                内置 <code>/llms.txt</code>、<code>/api/v1/llm-guide</code>、
                <code>/api/v1/docs</code> 与 <code>/openapi.json</code>，支持 AI Agent 与脚本自动化调用。
              </p>
            </div>
          </div>

          <div className="btn-row">
            <button
              type="button"
              className="btn btn-primary btn-sm"
              onClick={handleProbeStatus}
              disabled={probeBusy}
            >
              <IconPlay size={14} />
              <span>{probeBusy ? '测试中...' : '实时测试 /api/v1/status'}</span>
            </button>
            <a
              href="/openapi.json"
              download="anymacfs-openapi.json"
              className="btn btn-secondary btn-sm"
            >
              <IconDownload size={14} />
              <span>下载 openapi.json</span>
            </a>
            <button
              type="button"
              className="btn btn-secondary btn-sm"
              onClick={loadAllDocs}
              disabled={loading}
            >
              <IconRefresh size={14} className={loading ? 'spin' : ''} />
              <span>刷新文档</span>
            </button>
          </div>
        </div>

        {probeError && <div className="alert alert-danger">{probeError}</div>}

        {probeResult && (
          <div className="probe-result">
            <div className="probe-meta">
              <span>
                HTTP 状态码：
                <strong className={probeResult.httpStatus < 400 ? 'text-success' : 'text-danger'}>
                  {probeResult.httpStatus}
                </strong>
              </span>
              <span className="mono">耗时：{probeResult.latencyMs} ms</span>
              <div className="spacer" />
              <CopyButton text={probeResult.bodyText} label="复制响应 JSON" />
            </div>
            <pre className="code-pre mono">{probeResult.bodyText}</pre>
          </div>
        )}
      </section>

      <div className="grid-two-col">
        {/* Left: Interactive Docs Viewer */}
        <section className="card">
          <div className="card-header">
            <div className="segmented" role="tablist" aria-label="文档视图切换">
              <button
                type="button"
                className={`seg-btn ${subTab === 'llms' ? 'active' : ''}`}
                onClick={() => setSubTab('llms')}
              >
                /llms.txt
              </button>
              <button
                type="button"
                className={`seg-btn ${subTab === 'guide' ? 'active' : ''}`}
                onClick={() => setSubTab('guide')}
              >
                /api/v1/llm-guide
              </button>
              <button
                type="button"
                className={`seg-btn ${subTab === 'docs' ? 'active' : ''}`}
                onClick={() => setSubTab('docs')}
              >
                /api/v1/docs
              </button>
              <button
                type="button"
                className={`seg-btn ${subTab === 'openapi' ? 'active' : ''}`}
                onClick={() => setSubTab('openapi')}
              >
                /openapi.json
              </button>
            </div>

            <CopyButton
              text={
                subTab === 'llms'
                  ? llmsTxt
                  : subTab === 'guide'
                    ? guideFormatted
                    : subTab === 'docs'
                      ? docsMarkdown
                      : openApiRaw
              }
              label="复制全文"
            />
          </div>

          {loadError && <div className="alert alert-danger">{loadError}</div>}

          <pre className="doc-pre mono">
            {subTab === 'llms' && (llmsTxt || '加载中或暂无内容...')}
            {subTab === 'guide' && (guideFormatted || '加载中或暂无内容...')}
            {subTab === 'docs' && (docsMarkdown || '加载中或暂无内容...')}
            {subTab === 'openapi' && (openApiRaw || '加载中或暂无内容...')}
          </pre>
        </section>

        {/* Right: Quick curl Examples */}
        <section className="card">
          <div className="card-header">
            <div>
              <h2 className="card-title">标准调用流程与 curl 示例</h2>
              <p className="card-subtitle">
                若未开启免密模式（<code>WEB_NO_AUTH=true</code>），请先导出环境变量{' '}
                <code>export WEB_TOKEN=&quot;...&quot;</code>。
              </p>
            </div>
          </div>

          <div className="cmd-list">
            {curlSnippets.map((item, idx) => (
              <div key={idx} className="cmd-box">
                <div className="cmd-box-head">
                  <span>{item.title}</span>
                  <CopyButton text={item.cmd} />
                </div>
                <pre className="cmd-pre mono">{item.cmd}</pre>
              </div>
            ))}
          </div>
        </section>
      </div>
    </div>
  );
};
