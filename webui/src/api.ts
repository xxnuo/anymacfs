import type {
  BusyProcessInfo,
  CreateSnapshotRequest,
  CreateSnapshotResponse,
  DisksResponse,
  FinderListResponse,
  FinderPreviewResponse,
  IdleSettingsResponse,
  ListSnapshotsResponse,
  LlmGuideResponse,
  LogsResponse,
  MountBusyResponse,
  MountRequest,
  MountResponse,
  MountSnapshotRequest,
  StatusResponse,
  UnlockRequest,
  UnlockResponse,
  UnmountRequest,
  UnmountResponse,
  UsageResponse,
  WakeResponse,
} from './types';

const TOKEN_STORAGE_KEY = 'anymacfs_web_token';

export function getStoredToken(): string {
  try {
    return window.sessionStorage.getItem(TOKEN_STORAGE_KEY) ?? '';
  } catch {
    return '';
  }
}

export function setStoredToken(token: string): void {
  try {
    const trimmed = token.trim();
    if (trimmed) {
      window.sessionStorage.setItem(TOKEN_STORAGE_KEY, trimmed);
    } else {
      window.sessionStorage.removeItem(TOKEN_STORAGE_KEY);
    }
  } catch {
    // Ignore storage restriction
  }
}

export function clearStoredToken(): void {
  try {
    window.sessionStorage.removeItem(TOKEN_STORAGE_KEY);
  } catch {
    // Ignore storage restriction
  }
}

export class ApiError extends Error {
  status: number;
  code?: string;
  busyProcesses?: BusyProcessInfo[];

  constructor(status: number, message: string, code?: string, busyProcesses?: BusyProcessInfo[]) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
    this.busyProcesses = busyProcesses;
  }
}

let onUnauthorizedHandler: (() => void) | null = null;

export function registerUnauthorizedHandler(fn: () => void): void {
  onUnauthorizedHandler = fn;
}

async function requestJson<T>(url: string, init: RequestInit = {}, auth = true): Promise<T> {
  const headers = new Headers(init.headers);
  if (init.body && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json');
  }
  if (auth) {
    const token = getStoredToken();
    if (token) {
      headers.set('Authorization', `Bearer ${token}`);
    }
  }

  const res = await fetch(url, { ...init, headers });
  const text = await res.text();
  let parsed: unknown = null;
  if (text) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = null;
    }
  }

  if (!res.ok) {
    if (res.status === 401 && onUnauthorizedHandler) {
      onUnauthorizedHandler();
    }
    const errObj = (parsed && typeof parsed === 'object' ? parsed : {}) as {
      message?: string;
      error?: string;
      busy_processes?: BusyProcessInfo[];
    };
    const msg = errObj.message || errObj.error || `HTTP ${res.status} ${res.statusText}`;
    throw new ApiError(res.status, msg, errObj.error, errObj.busy_processes);
  }

  return (parsed ?? {}) as T;
}

async function requestText(url: string): Promise<string> {
  const res = await fetch(url);
  if (!res.ok) {
    throw new ApiError(res.status, `HTTP ${res.status} ${res.statusText}`);
  }
  return res.text();
}

export const api = {
  getStatus(): Promise<StatusResponse> {
    return requestJson<StatusResponse>('/api/v1/status');
  },

  getDisks(): Promise<DisksResponse> {
    return requestJson<DisksResponse>('/api/v1/disks');
  },

  mount(payload: MountRequest): Promise<MountResponse> {
    return requestJson<MountResponse>('/api/v1/mount', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  unlock(payload: UnlockRequest): Promise<UnlockResponse> {
    return requestJson<UnlockResponse>('/api/v1/unlock', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  getMountBusy(mountId?: string): Promise<MountBusyResponse> {
    const query = mountId ? `?mount_id=${encodeURIComponent(mountId)}` : '';
    return requestJson<MountBusyResponse>(`/api/v1/mount/busy${query}`);
  },

  unmount(payload: UnmountRequest = {}): Promise<UnmountResponse> {
    return requestJson<UnmountResponse>('/api/v1/unmount', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  listSnapshots(device?: string): Promise<ListSnapshotsResponse> {
    const query = device ? `?device=${encodeURIComponent(device)}` : '';
    return requestJson<ListSnapshotsResponse>(`/api/v1/snapshots${query}`);
  },

  createSnapshot(payload: CreateSnapshotRequest): Promise<CreateSnapshotResponse> {
    return requestJson<CreateSnapshotResponse>('/api/v1/snapshots/create', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  mountSnapshot(payload: MountSnapshotRequest): Promise<MountResponse> {
    return requestJson<MountResponse>('/api/v1/snapshots/mount', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  getIdleSettings(): Promise<IdleSettingsResponse> {
    return requestJson<IdleSettingsResponse>('/api/v1/settings/idle');
  },

  setIdleSettings(idle_timeout_secs: number): Promise<IdleSettingsResponse> {
    return requestJson<IdleSettingsResponse>('/api/v1/settings/idle', {
      method: 'POST',
      body: JSON.stringify({ idle_timeout_secs }),
    });
  },

  wake(): Promise<WakeResponse> {
    return requestJson<WakeResponse>('/api/v1/wake', {
      method: 'POST',
    });
  },

  getUsage(): Promise<UsageResponse> {
    return requestJson<UsageResponse>('/api/v1/usage');
  },

  getLogs(tail = 120): Promise<LogsResponse> {
    return requestJson<LogsResponse>(`/api/v1/logs?tail=${tail}`);
  },

  fsList(path = '/', showHidden = false): Promise<FinderListResponse> {
    const params = new URLSearchParams({
      path: path || '/',
      show_hidden: showHidden ? 'true' : 'false',
    });
    return requestJson<FinderListResponse>(`/api/v1/fs/list?${params.toString()}`);
  },

  fsPreview(path: string): Promise<FinderPreviewResponse> {
    const params = new URLSearchParams({ path });
    return requestJson<FinderPreviewResponse>(`/api/v1/fs/preview?${params.toString()}`);
  },

  fsDownloadUrl(path: string, inline = false): string {
    const params = new URLSearchParams({
      path,
      inline: inline ? 'true' : 'false',
    });
    const token = getStoredToken();
    if (token) {
      params.set('token', token);
    }
    return `/api/v1/fs/download?${params.toString()}`;
  },

  fsMkdir(path: string): Promise<{ ok: boolean; path: string }> {
    return requestJson<{ ok: boolean; path: string }>('/api/v1/fs/mkdir', {
      method: 'POST',
      body: JSON.stringify({ path }),
    });
  },

  fsRename(
    from: string,
    to: string,
    overwrite = false
  ): Promise<{ ok: boolean; path: string }> {
    return requestJson<{ ok: boolean; path: string }>('/api/v1/fs/rename', {
      method: 'POST',
      body: JSON.stringify({ from, to, overwrite }),
    });
  },

  fsCopy(
    src: string,
    dst?: string,
    dstDir?: string,
    overwrite?: boolean
  ): Promise<{ ok: boolean; path: string; elapsed_ms?: number }> {
    const body: { src: string; dst?: string; dst_dir?: string; overwrite?: boolean } = { src };
    if (dst) body.dst = dst;
    if (dstDir) body.dst_dir = dstDir;
    if (typeof overwrite === 'boolean') body.overwrite = overwrite;
    return requestJson<{ ok: boolean; path: string; elapsed_ms?: number }>('/api/v1/fs/copy', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },

  fsDelete(paths: string[]): Promise<{ ok: boolean; deleted: number }> {
    return requestJson<{ ok: boolean; deleted: number }>('/api/v1/fs/delete', {
      method: 'POST',
      body: JSON.stringify({ paths }),
    });
  },

  fsUpload(
    dir: string,
    file: File,
    overwrite = false,
    onProgress?: (pct: number) => void
  ): Promise<{ ok: boolean; path: string; size_bytes: number }> {
    return new Promise((resolve, reject) => {
      const params = new URLSearchParams({
        dir: dir || '/',
        name: file.name,
        overwrite: overwrite ? 'true' : 'false',
      });
      const xhr = new XMLHttpRequest();
      xhr.open('POST', `/api/v1/fs/upload?${params.toString()}`);
      const token = getStoredToken();
      if (token) {
        xhr.setRequestHeader('Authorization', `Bearer ${token}`);
      }
      xhr.upload.onprogress = (ev) => {
        if (onProgress && ev.lengthComputable && ev.total > 0) {
          onProgress(Math.min(100, Math.round((ev.loaded / ev.total) * 100)));
        }
      };
      xhr.onload = () => {
        let parsed: Record<string, unknown> = {};
        try {
          parsed = JSON.parse(xhr.responseText || '{}') as Record<string, unknown>;
        } catch {
          // ignore
        }
        if (xhr.status >= 200 && xhr.status < 300) {
          resolve(parsed as { ok: boolean; path: string; size_bytes: number });
        } else {
          if (xhr.status === 401 && onUnauthorizedHandler) {
            onUnauthorizedHandler();
          }
          const msg =
            (typeof parsed.message === 'string' && parsed.message) ||
            (typeof parsed.error === 'string' && parsed.error) ||
            `上传失败 (HTTP ${xhr.status})`;
          reject(new ApiError(xhr.status, msg, typeof parsed.error === 'string' ? parsed.error : undefined));
        }
      };
      xhr.onerror = () => reject(new ApiError(0, '上传过程中网络连接中断'));
      xhr.send(file);
    });
  },

  openSystemFolder(
    path?: string,
    mountId?: string
  ): Promise<{ ok: boolean; opened_path: string }> {
    const body: { path?: string; mount_id?: string } = {};
    if (path) body.path = path;
    if (mountId) body.mount_id = mountId;
    return requestJson<{ ok: boolean; opened_path: string }>('/api/v1/system/open-folder', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },

  getLlmsTxt(): Promise<string> {
    return requestText('/llms.txt');
  },

  getLlmGuide(): Promise<LlmGuideResponse> {
    return requestJson<LlmGuideResponse>('/api/v1/llm-guide', {}, false);
  },

  getDocsMarkdown(): Promise<string> {
    return requestText('/api/v1/docs');
  },

  getOpenApiRaw(): Promise<string> {
    return requestText('/openapi.json');
  },

  async probeStatusRaw(): Promise<{
    httpStatus: number;
    latencyMs: number;
    bodyText: string;
  }> {
    const headers = new Headers();
    const token = getStoredToken();
    if (token) {
      headers.set('Authorization', `Bearer ${token}`);
    }
    const start = performance.now();
    const res = await fetch('/api/v1/status', { headers });
    const bodyText = await res.text();
    const latencyMs = Math.round(performance.now() - start);
    let formatted = bodyText;
    try {
      formatted = JSON.stringify(JSON.parse(bodyText), null, 2);
    } catch {
      // Keep plain text
    }
    return {
      httpStatus: res.status,
      latencyMs,
      bodyText: formatted,
    };
  },
};

export function buildTerminalWsUrl(
  target: 'container' | 'guest',
  cols: number,
  rows: number
): string {
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
  const params = new URLSearchParams({
    target,
    cols: String(cols),
    rows: String(rows),
  });
  const token = getStoredToken();
  if (token) {
    params.set('token', token);
  }
  return `${proto}//${window.location.host}/ws/terminal?${params.toString()}`;
}
