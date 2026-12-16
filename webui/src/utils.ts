export function formatBytes(bytes?: number | null): string {
  if (bytes === undefined || bytes === null || Number.isNaN(bytes) || bytes < 0) {
    return '-';
  }
  if (bytes === 0) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  const exp = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  const val = bytes / Math.pow(1024, exp);
  return `${val >= 100 || exp === 0 ? val.toFixed(0) : val >= 10 ? val.toFixed(1) : val.toFixed(2)} ${units[exp]}`;
}

export function formatRate(bytesPerSec: number): string {
  if (!Number.isFinite(bytesPerSec) || bytesPerSec <= 0) return '0 B/s';
  return `${formatBytes(bytesPerSec)}/s`;
}

export function formatCount(n?: number | null): string {
  if (n === undefined || n === null || Number.isNaN(n)) return '0';
  return n.toLocaleString('en-US');
}

export async function copyToClipboard(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fallback below
  }
  try {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.style.position = 'fixed';
    textarea.style.left = '-9999px';
    textarea.style.top = '0';
    document.body.appendChild(textarea);
    textarea.focus();
    textarea.select();
    const ok = document.execCommand('copy');
    document.body.removeChild(textarea);
    return ok;
  } catch {
    return false;
  }
}

export interface StateMeta {
  badgeText: string;
  zhLabel: string;
  tone: 'neutral' | 'info' | 'warn' | 'success' | 'danger';
}

export function getStateMeta(state?: string | null): StateMeta {
  const s = (state || 'idle').toLowerCase();
  switch (s) {
    case 'idle':
      return { badgeText: 'Idle', zhLabel: '待机中', tone: 'neutral' };
    case 'booting':
      return { badgeText: 'Booting', zhLabel: '启动中', tone: 'info' };
    case 'locked':
      return { badgeText: 'Locked', zhLabel: 'FileVault 已锁定', tone: 'warn' };
    case 'mounted':
      return { badgeText: 'Mounted', zhLabel: '已挂载就绪', tone: 'success' };
    case 'unmounting':
      return { badgeText: 'Unmounting', zhLabel: '安全卸载中', tone: 'info' };
    case 'error':
      return { badgeText: 'Error', zhLabel: '异常状态', tone: 'danger' };
    default:
      return { badgeText: state || 'Unknown', zhLabel: state || '未知', tone: 'neutral' };
  }
}

export function normalizeFsLabel(fsType?: string | null): string {
  const raw = (fsType || '').trim();
  const low = raw.toLowerCase();
  if (low.includes('apfs')) return 'APFS';
  if (low.includes('hfs')) return 'HFS+';
  if (low.includes('corestorage') || low === 'cs') return 'CoreStorage';
  if (!raw) return '未知';
  return raw.toUpperCase();
}
