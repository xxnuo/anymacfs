import type {
  CreateSnapshotRequest,
  CreateSnapshotResponse,
  DisksResponse,
  IdleSettingsResponse,
  ListSnapshotsResponse,
  LlmGuideResponse,
  LogsResponse,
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

  constructor(status: number, message: string, code?: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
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
    };
    const msg = errObj.message || errObj.error || `HTTP ${res.status} ${res.statusText}`;
    throw new ApiError(res.status, msg, errObj.error);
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
