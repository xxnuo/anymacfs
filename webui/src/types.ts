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
  mount_id?: string;
  target?: string;
  mount_point?: string;
  finder_path?: string;
  read_only?: boolean;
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

export interface MountedDiskSessionInfo {
  mount_id: string;
  slot_serial?: string;
  disk_bus?: string;
  phase: SessionState; // 'booting' | 'locked' | 'mounted' | 'unmounting' | 'error'
  target: string;
  display_name: string;
  mount_point: string;
  finder_root: string; // e.g. '/TestPlain'
  host_usage_hint?: string;
  read_only: boolean;
  ignore_permissions: boolean;
  active_snapshot?: string | null;
  locked_devices?: string[];
  stage?: string | null;
  stage_detail?: string | null;
  stage_pct?: number | null;
  volumes: MountedVolumeInfo[];
  stats: StatusStats;
  error?: string | null;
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
  active_snapshot?: string | null;
  idle_timeout_secs?: number;
  auto_slept?: boolean;
  last_target?: string | null;
  recent_hotplug?: string | null;
  stage?: string | null;
  stage_detail?: string | null;
  stage_pct?: number | null;
  desktop_gui?: boolean;
  snapshot_cached?: boolean;
  volumes: MountedVolumeInfo[];
  mounts?: MountedDiskSessionInfo[];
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
  is_system_disk?: boolean;
  has_apple_fs?: boolean;
  is_4kn?: boolean;
  usb_external?: boolean;
  logical_sector_size?: number;
  physical_sector_size?: number;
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
  snapshot?: string | null;
  passphrase?: string | null;
  key_file?: string | null;
  fast_boot?: boolean;
  macos_version?: string;
  disk_bus?: string;
}

export interface MountResponse {
  ok: boolean;
  mount_id?: string;
  state?: string;
  message?: string;
  error?: string;
}

export interface UnlockRequest {
  mount_id?: string;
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
  mount_id?: string;
  target?: string;
  all?: boolean;
  force?: boolean;
  stop_vm?: boolean;
}

export interface BusyProcessInfo {
  pid: number;
  comm: string;
  kind: string;
}

export interface MountBusyResponse {
  busy?: boolean;
  mount_id?: string;
  busy_processes?: BusyProcessInfo[];
}

export interface UnmountResponse {
  ok: boolean;
  state?: string;
  message?: string;
  warnings?: string[];
  busy_processes?: BusyProcessInfo[];
  error?: string;
}

export interface FinderEntry {
  name: string;
  path: string;
  kind: 'dir' | 'file' | 'symlink' | 'other';
  size_bytes: number;
  modified_ms: number;
  symlink_target?: string | null;
  ext: string;
}

export interface FinderListResponse {
  ok: boolean;
  path: string;
  parent_path?: string | null;
  read_only: boolean;
  total_bytes: number;
  free_bytes: number;
  entries: FinderEntry[];
  truncated: boolean;
}

export interface FinderPreviewResponse {
  ok: boolean;
  name: string;
  path: string;
  size_bytes: number;
  modified_ms: number;
  mime: string;
  preview_kind: 'text' | 'image' | 'pdf' | 'audio' | 'video' | 'binary';
  text_content?: string | null;
  truncated: boolean;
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

export interface ApfsSnapshotInfo {
  name: string;
  uuid?: string;
  xid?: number | null;
  purgeable?: boolean | null;
}

export interface ListSnapshotsResponse {
  dev_id: string;
  snapshots: ApfsSnapshotInfo[];
}

export interface CreateSnapshotRequest {
  device: string;
  snapshot_name: string;
}

export interface CreateSnapshotResponse {
  ok?: boolean;
  dev_id: string;
  snapshot_name: string;
  created: boolean;
}

export interface MountSnapshotRequest {
  device?: string | null;
  snapshot_name?: string | null;
}

export interface IdleSettingsResponse {
  ok?: boolean;
  idle_timeout_secs: number;
  auto_slept?: boolean;
  last_target?: string | null;
}

export interface WakeResponse {
  ok: boolean;
  state?: string;
  target?: string | null;
  message?: string;
  error?: string;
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
