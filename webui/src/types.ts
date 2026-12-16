export type SessionState =
  | 'idle'
  | 'booting'
  | 'locked'
  | 'mounted'
  | 'unmounting'
  | 'error'
  | string;

export interface MountedVolumeInfo {
  vol_id?: number;
  name: string;
  uuid?: string;
  dev: string;
  fs_type?: string;
  role?: string;
  encrypted?: boolean;
  locked?: boolean;
  mount_subpath?: string;
  capacity_bytes?: number;
  free_bytes?: number;
}

export interface StatusStats {
  read_bytes: number;
  write_bytes: number;
  ops_total: number;
}

export interface StatusResponse {
  state: SessionState;
  phase?: SessionState;
  pid?: number | null;
  target?: string | null;
  mount_point?: string | null;
  host_usage_hint?: string | null;
  read_only: boolean;
  ignore_permissions: boolean;
  puid: number;
  pgid: number;
  macos_version?: string | null;
  disk_bus?: string | null;
  network_mode?: string | null;
  mtu?: number | null;
  fast_boot?: boolean;
  volumes: MountedVolumeInfo[];
  stats: StatusStats;
  error?: string | null;
  auth_required?: boolean;
  web_mode?: boolean;
  runtime_mode?: 'native' | 'container' | string;
  kvm_available?: boolean;
}

export interface DiskPartition {
  index: number;
  name?: string | null;
  type_guid?: string;
  fs_type?: string;
  start_lba?: number;
  size_bytes: number;
  encrypted?: boolean;
}

export interface DiskEntry {
  path: string;
  kind?: string;
  size_bytes: number;
  model?: string | null;
  removable?: boolean;
  read_only?: boolean;
  mounted_on_host?: boolean;
  has_apple_fs?: boolean;
  partitions: DiskPartition[];
  recommended_mount_cmd?: string | null;
}

export interface GuestVolume {
  dev_id: string;
  name: string;
  uuid?: string;
  fs_type?: string;
  role?: string;
  encrypted?: boolean;
  locked?: boolean;
  mount_point?: string | null;
  capacity_bytes?: number;
  free_bytes?: number;
}

export interface GuestDisk {
  dev_id: string;
  media_name?: string;
  size_bytes?: number;
  sector_size?: number;
  protocol?: string;
  removable?: boolean;
  internal?: boolean;
  ejectable?: boolean;
  partitions?: GuestVolume[];
}

export interface GuestApfsContainer {
  container_dev: string;
  uuid?: string;
  physical_store?: string;
  capacity_bytes?: number;
  free_bytes?: number;
  volumes?: GuestVolume[];
}

export interface GuestDiskList {
  disks: GuestDisk[];
  containers?: GuestApfsContainer[];
}

export interface DisksResponse {
  disks: DiskEntry[];
  guest_disks?: GuestDiskList | null;
}

export interface MountRequest {
  target: string;
  mount_point?: string;
  read_only?: boolean;
  ignore_permissions?: boolean;
  puid?: number;
  pgid?: number;
  volume?: string | null;
  passphrase?: string | null;
  key_file?: string | null;
  fast_boot?: boolean;
  macos_version?: string;
  disk_bus?: string;
}

export interface MountResponse {
  ok: boolean;
  state?: string;
  message?: string;
  error?: string;
}

export interface UnlockRequest {
  device: string;
  passphrase: string;
}

export interface UnlockResponse {
  ok: boolean;
  unlocked?: boolean;
  device?: string;
  message?: string;
  error?: string;
}

export interface UnmountRequest {
  force?: boolean;
  stop_vm?: boolean;
}

export interface UnmountResponse {
  ok: boolean;
  state?: string;
  message?: string;
  warnings?: string[];
  error?: string;
}

export interface UsageCommand {
  label_zh?: string;
  label_en?: string;
  command: string;
}

export interface UsageResponse {
  mount_point?: string;
  read_only?: boolean;
  ignore_permissions?: boolean;
  puid?: number;
  pgid?: number;
  host_propagation?: string;
  title_zh?: string;
  title_en?: string;
  summary_zh?: string;
  summary_en?: string;
  notes_zh?: string[];
  notes_en?: string[];
  commands?: UsageCommand[];
}

export interface LogsResponse {
  lines: string[];
}

export interface LlmGuideResponse {
  name?: string;
  version?: string;
  description?: string;
  safety_rules?: string[];
  workflow?: unknown[];
  tools?: unknown[];
  curl_examples?: Record<string, string> | Array<{ title?: string; command?: string }>;
  [key: string]: unknown;
}
