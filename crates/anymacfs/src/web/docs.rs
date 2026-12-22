use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use crate::web::WebAppState;

fn resolve_base_url(state: &WebAppState, headers: Option<&HeaderMap>) -> String {
    if let Some(hdrs) = headers {
        if let Some(host_val) = hdrs.get(header::HOST).and_then(|v| v.to_str().ok()) {
            let trimmed = host_val.trim();
            if !trimmed.is_empty()
                && !trimmed.contains(char::is_whitespace)
                && !trimmed.contains('/')
            {
                if let Some(port_part) = trimmed.strip_prefix("0.0.0.0:") {
                    return format!("http://127.0.0.1:{port_part}");
                }
                if trimmed == "0.0.0.0" || trimmed == "::" || trimmed == "[::]" {
                    return format!("http://127.0.0.1:{}", state.config.web_port);
                }
                if let Some(port_part) = trimmed.strip_prefix("[::]:") {
                    return format!("http://127.0.0.1:{port_part}");
                }
                return format!("http://{trimmed}");
            }
        }
    }

    let bind = state.config.web_bind;
    if bind.is_unspecified() {
        format!("http://127.0.0.1:{}", state.config.web_port)
    } else if bind.is_ipv6() {
        format!("http://[{bind}]:{}", state.config.web_port)
    } else {
        format!("http://{bind}:{}", state.config.web_port)
    }
}

pub fn build_llms_txt(base_url: &str, auth_required: bool) -> String {
    let auth_header = if auth_required {
        "-H \"Authorization: Bearer $WEB_TOKEN\" "
    } else {
        ""
    };

    format!(
        r#"# anymacfs

> Linux headless APFS & HFS+ mount orchestrator (macOS Recovery in QEMU/KVM + pure-Rust `/dev/fuse` + TAP/vhost-net + WebUI/Web Terminal).

## Safety Rules (CRITICAL)

1. **NEVER physically unplug a disk or force-kill the container before safe eject completes.**
   Always call `POST /api/v1/unmount` (or `POST /api/v1/eject` / `anymacfs unmount`) and wait for `state == "idle"` and message `"安全弹出完成，可安全拔出硬盘"`.
2. **Never persist FileVault passphrases to disk or logs.**
   Pass `passphrase` only inside the HTTPS/localhost `POST /api/v1/mount` or `POST /api/v1/unlock` JSON body (or `KEY_FILE` / `PASSPHRASE` env). It is forwarded directly to Guest `OP_UNLOCK_VOLUME` and zeroized immediately in memory.
3. **Host propagation (`direct` in native mode, `:rshared` in Docker).**
   When running natively on Linux (`runtime_mode == "native"`), `mount_point` is directly accessible via local FUSE3. When running inside Docker (`runtime_mode == "container"`), bind the mount point with `-v /mnt/apfs:/mnt/apfs:rshared` so files inside `mount_point` are visible on the Linux host.

## Prerequisites

- Linux host with `/dev/kvm`, `/dev/fuse`, `/dev/net/tun` (or SLIRP fallback).
- Docker capabilities: `--cap-add SYS_ADMIN --cap-add NET_ADMIN`.
- Base URL: `{base_url}`

## Authentication

- `WEB_BIND=127.0.0.1` (loopback) or `WEB_NO_AUTH=true`: no Bearer token required.
- Non-loopback bind (e.g. `0.0.0.0`) with `WEB_TOKEN` unset: server generates a 32-hex CSPRNG token at startup and prints `WebUI 访问令牌 (WEB_TOKEN): <token>` once to stdout.
- Protected endpoints (`/api/v1/{{status,disks,mount,unlock,unmount,eject,snapshots,snapshots/create,snapshots/mount,settings/idle,wake,usage,logs,terminal/open,terminal/poll,terminal/input,terminal/resize,terminal/close}}`, `/ws/terminal`) accept `Authorization: Bearer <token>` or `?token=<token>`.
- Public endpoints: `GET /`, `GET /api/v1/health`, `GET /llms.txt`, `GET /openapi.json`, `GET /api/v1/docs`, `GET /api/v1/llm-guide`.

## Recommended Workflow

1. **Discover disks (no VM boot)**: `GET /api/v1/disks`
2. **Mount (and optional FileVault unlock)**: `POST /api/v1/mount`
   - Returns `202 Accepted` (`state: "booting"`), or `409 Conflict` if another session is active.
3. **Poll status until ready**: `GET /api/v1/status`
   - Wait for `state == "mounted"` (or `"locked"` if interactive unlock via `POST /api/v1/unlock` is needed).
4. **Use mounted files on host**: `GET /api/v1/usage`
   - Inspect `mount_point`, `read_only`, `puid`/`pgid`, and copyable `ls`/`rsync` commands.
5. **Interactive troubleshooting**: REST PTY (`POST /api/v1/terminal/open`, `GET /api/v1/terminal/poll`, `POST /api/v1/terminal/input`, `POST /api/v1/terminal/resize`, `POST /api/v1/terminal/close`) or `WS /ws/terminal?target=container|guest&cols=80&rows=24`
6. **Safe unmount & eject**: `POST /api/v1/eject`

## Quick curl Examples

```bash
# 1. Health & OpenAPI
curl -s {base_url}/api/v1/health
curl -s {base_url}/openapi.json

# 2. Scan disks (no VM boot)
curl -s {auth_header}{base_url}/api/v1/disks

# 3. Mount APFS/HFS+ (optional FileVault passphrase)
curl -s -X POST {auth_header}-H "Content-Type: application/json" \
  -d '{{"target":"/dev/sdb","mount_point":"/mnt/apfs","read_only":false,"ignore_permissions":true}}' \
  {base_url}/api/v1/mount

# 4. Poll status
curl -s {auth_header}{base_url}/api/v1/status

# 5. Unlock locked FileVault volume (if state == "locked")
curl -s -X POST {auth_header}-H "Content-Type: application/json" \
  -d '{{"device":"disk2s1","passphrase":"<your-passphrase>"}}' \
  {base_url}/api/v1/unlock

# 6. APFS local snapshots (list / create / mount read-only / return to live R/W)
curl -s {auth_header}"{base_url}/api/v1/snapshots?device=disk2s1"
curl -s -X POST {auth_header}-H "Content-Type: application/json" \
  -d '{{"device":"disk2s1","snapshot_name":"r3_snap_1"}}' \
  {base_url}/api/v1/snapshots/create
curl -s -X POST {auth_header}-H "Content-Type: application/json" \
  -d '{{"device":"disk2s1","snapshot_name":"r3_snap_1"}}' \
  {base_url}/api/v1/snapshots/mount

# 7. Idle auto-sleep & 1.3s FAST_BOOT hot wake
curl -s -X POST {auth_header}-H "Content-Type: application/json" \
  -d '{{"idle_timeout_secs":300}}' \
  {base_url}/api/v1/settings/idle
curl -s -X POST {auth_header}{base_url}/api/v1/wake

# 8. Safe unmount & eject before unplugging drive
curl -s -X POST {auth_header}-H "Content-Type: application/json" \
  -d '{{"force":false,"stop_vm":true}}' \
  {base_url}/api/v1/eject
```

## Links

- [OpenAPI 3.1 Schema]({base_url}/openapi.json)
- [Full API & Workflow Docs]({base_url}/api/v1/docs)
- [LLM Tool-Use JSON Guide]({base_url}/api/v1/llm-guide)
"#
    )
}

pub fn build_openapi_spec() -> serde_json::Value {
    let components = serde_json::json!({
        "securitySchemes": {
            "BearerAuth": {
                "type": "http",
                "scheme": "bearer",
                "description": "WEB_TOKEN passed via Authorization: Bearer <token> or ?token=<token>."
            }
        },
        "schemas": {
            "SessionPhase": {
                "type": "string",
                "enum": ["idle", "booting", "locked", "mounted", "unmounting", "error"]
            },
            "IoStats": {
                "type": "object",
                "properties": {
                    "read_bytes": { "type": "integer", "format": "uint64" },
                    "write_bytes": { "type": "integer", "format": "uint64" },
                    "ops_total": { "type": "integer", "format": "uint64" }
                },
                "required": ["read_bytes", "write_bytes", "ops_total"]
            },
            "MountedVolumeStatus": {
                "type": "object",
                "properties": {
                    "vol_id": { "type": "integer", "format": "uint32" },
                    "name": { "type": "string" },
                    "uuid": { "type": "string" },
                    "dev": { "type": "string" },
                    "fs_type": { "type": "string" },
                    "role": { "type": "string" },
                    "encrypted": { "type": "boolean" },
                    "locked": { "type": "boolean" },
                    "mount_subpath": { "type": "string" },
                    "capacity_bytes": { "type": "integer", "format": "uint64" },
                    "free_bytes": { "type": "integer", "format": "uint64" }
                }
            },
            "StatusResponse": {
                "type": "object",
                "properties": {
                    "state": { "$ref": "#/components/schemas/SessionPhase" },
                    "phase": { "$ref": "#/components/schemas/SessionPhase" },
                    "pid": { "type": "integer" },
                    "target": { "type": ["string", "null"] },
                    "mount_point": { "type": "string" },
                    "host_usage_hint": { "type": "string" },
                    "read_only": { "type": "boolean" },
                    "ignore_permissions": { "type": "boolean" },
                    "puid": { "type": "integer" },
                    "pgid": { "type": "integer" },
                    "macos_version": { "type": "string" },
                    "disk_bus": { "type": "string" },
                    "network_mode": { "type": "string" },
                    "mtu": { "type": "integer" },
                    "fast_boot": { "type": "boolean" },
                    "active_snapshot": { "type": ["string", "null"] },
                    "idle_timeout_secs": { "type": "integer", "format": "uint64" },
                    "auto_slept": { "type": "boolean" },
                    "last_target": { "type": ["string", "null"] },
                    "recent_hotplug": { "type": ["string", "null"] },
                    "disk_topology_seq": { "type": "integer", "format": "uint64" },
                    "volumes": { "type": "array", "items": { "$ref": "#/components/schemas/MountedVolumeStatus" } },
                    "stats": { "$ref": "#/components/schemas/IoStats" },
                    "error": { "type": ["string", "null"] },
                    "auth_required": { "type": "boolean" },
                    "web_mode": { "type": "boolean" },
                    "runtime_mode": {
                        "type": "string",
                        "enum": ["native", "container"],
                        "description": "Execution environment mode: 'native' on Linux host or 'container' inside Docker/Podman."
                    },
                    "kvm_available": {
                        "type": "boolean",
                        "description": "Whether /dev/kvm is currently readable and writable by the process."
                    }
                }
            },
            "HostPartitionInfo": {
                "type": "object",
                "properties": {
                    "index": { "type": "integer" },
                    "name": { "type": "string" },
                    "type_guid": { "type": "string" },
                    "fs_type": { "type": "string" },
                    "start_lba": { "type": "integer" },
                    "size_bytes": { "type": "integer" },
                    "encrypted": { "type": "boolean" }
                },
                "required": ["index", "name", "type_guid", "fs_type", "start_lba", "size_bytes", "encrypted"]
            },
            "HostDiskInfo": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "kind": { "type": "string" },
                    "size_bytes": { "type": "integer" },
                    "model": { "type": "string" },
                    "removable": { "type": "boolean" },
                    "read_only": { "type": "boolean" },
                    "mounted_on_host": { "type": "boolean" },
                    "has_apple_fs": { "type": "boolean" },
                    "is_4kn": { "type": "boolean" },
                    "usb_external": { "type": "boolean" },
                    "logical_sector_size": { "type": "integer" },
                    "physical_sector_size": { "type": "integer" },
                    "partitions": { "type": "array", "items": { "$ref": "#/components/schemas/HostPartitionInfo" } },
                    "recommended_mount_cmd": { "type": "string" }
                }
            },
            "DiskListResponse": {
                "type": "object",
                "properties": {
                    "disks": { "type": "array", "items": { "$ref": "#/components/schemas/HostDiskInfo" } },
                    "guest_disks": { "type": ["object", "null"] }
                },
                "required": ["disks"]
            },
            "MountRequest": {
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": { "type": "string", "example": "/dev/sdb" },
                    "mount_point": { "type": "string", "example": "/mnt/apfs" },
                    "read_only": { "type": "boolean", "default": false },
                    "ignore_permissions": { "type": "boolean", "default": true },
                    "puid": { "type": "integer", "default": 0 },
                    "pgid": { "type": "integer", "default": 0 },
                    "volume": { "type": ["string", "null"] },
                    "snapshot": { "type": ["string", "null"], "description": "Optional APFS local snapshot name to mount read-only" },
                    "passphrase": { "type": ["string", "null"], "writeOnly": true },
                    "key_file": { "type": ["string", "null"] },
                    "fast_boot": { "type": "boolean", "default": true },
                    "macos_version": { "type": "string", "enum": ["sequoia", "sonoma", "ventura"] },
                    "disk_bus": { "type": "string", "enum": ["auto", "nvme", "virtio-blk", "sata", "usb"] }
                }
            },
            "UnlockRequest": {
                "type": "object",
                "required": ["device", "passphrase"],
                "properties": {
                    "device": { "type": "string", "example": "disk2s1" },
                    "passphrase": { "type": "string", "writeOnly": true }
                }
            },
            "UnmountRequest": {
                "type": "object",
                "properties": {
                    "force": { "type": "boolean", "default": false },
                    "stop_vm": { "type": "boolean", "default": true }
                }
            },
            "ErrorResponse": {
                "type": "object",
                "properties": {
                    "ok": { "type": "boolean" },
                    "error": { "type": "string" },
                    "message": { "type": "string" }
                }
            }
        }
    });

    let paths = serde_json::json!({
        "/api/v1/health": {
            "get": {
                "summary": "Health check (public)",
                "responses": { "200": { "description": "Service is healthy" } }
            }
        },
        "/api/v1/status": {
            "get": {
                "summary": "Get live mount session state, volumes, and FUSE I/O counters",
                "security": [{ "BearerAuth": [] }],
                "responses": {
                    "200": {
                        "description": "Current session snapshot",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/StatusResponse" } } }
                    },
                    "401": { "description": "Unauthorized" }
                }
            }
        },
        "/api/v1/disks": {
            "get": {
                "summary": "Scan host block devices and GPT headers without booting VM",
                "security": [{ "BearerAuth": [] }],
                "responses": {
                    "200": {
                        "description": "Discovered host and optional guest disks",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/DiskListResponse" } } }
                    },
                    "401": { "description": "Unauthorized" }
                }
            }
        },
        "/api/v1/mount": {
            "post": {
                "summary": "Start asynchronous mount flow for target disk or image",
                "security": [{ "BearerAuth": [] }],
                "requestBody": {
                    "required": true,
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/MountRequest" } } }
                },
                "responses": {
                    "202": { "description": "Mount initiated (poll /api/v1/status)" },
                    "400": { "description": "Invalid parameters" },
                    "401": { "description": "Unauthorized" },
                    "409": { "description": "Another mount session is already active" }
                }
            }
        },
        "/api/v1/unlock": {
            "post": {
                "summary": "Unlock a locked FileVault APFS volume in the active VM",
                "security": [{ "BearerAuth": [] }],
                "requestBody": {
                    "required": true,
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/UnlockRequest" } } }
                },
                "responses": {
                    "200": { "description": "Volume unlocked" },
                    "401": { "description": "Unauthorized or wrong passphrase" },
                    "503": { "description": "No active VM session" }
                }
            }
        },
        "/api/v1/unmount": {
            "post": {
                "summary": "Safely flush, unmount FUSE, unmount/eject macOS volumes, and stop VM",
                "security": [{ "BearerAuth": [] }],
                "requestBody": {
                    "required": false,
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/UnmountRequest" } } }
                },
                "responses": {
                    "200": { "description": "Safely unmounted and reset to idle (in web mode)" }
                }
            }
        },
        "/api/v1/eject": {
            "post": {
                "summary": "Alias of POST /api/v1/unmount for safe physical disk ejection",
                "security": [{ "BearerAuth": [] }],
                "requestBody": {
                    "required": false,
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/UnmountRequest" } } }
                },
                "responses": {
                    "200": { "description": "Safely ejected" }
                }
            }
        },
        "/api/v1/snapshots": {
            "get": {
                "summary": "List APFS local snapshots on a mounted APFS volume",
                "security": [{ "BearerAuth": [] }],
                "parameters": [
                    { "name": "device", "in": "query", "schema": { "type": "string" }, "description": "Guest APFS device ID (e.g. disk2s1); defaults to first mounted APFS volume" }
                ],
                "responses": {
                    "200": { "description": "List of APFS snapshots" },
                    "503": { "description": "No active VM session" }
                }
            }
        },
        "/api/v1/snapshots/create": {
            "post": {
                "summary": "Create a local APFS snapshot on a mounted APFS volume",
                "security": [{ "BearerAuth": [] }],
                "requestBody": {
                    "required": true,
                    "content": {
                        "application/json": {
                            "schema": {
                                "type": "object",
                                "required": ["snapshot_name"],
                                "properties": {
                                    "device": { "type": "string", "example": "disk2s1" },
                                    "snapshot_name": { "type": "string", "example": "r3_snap_1" }
                                }
                            }
                        }
                    }
                },
                "responses": {
                    "200": { "description": "Snapshot created" },
                    "409": { "description": "Snapshot already exists" }
                }
            }
        },
        "/api/v1/snapshots/mount": {
            "post": {
                "summary": "Unmount live session and remount an APFS snapshot read-only (or return to live R/W when snapshot_name is null/empty)",
                "security": [{ "BearerAuth": [] }],
                "requestBody": {
                    "required": true,
                    "content": {
                        "application/json": {
                            "schema": {
                                "type": "object",
                                "properties": {
                                    "device": { "type": ["string", "null"] },
                                    "snapshot_name": { "type": ["string", "null"] }
                                }
                            }
                        }
                    }
                },
                "responses": {
                    "202": { "description": "Remount initiated" }
                }
            }
        },
        "/api/v1/settings/idle": {
            "get": {
                "summary": "Get idle auto-sleep timeout configuration and sleep status",
                "security": [{ "BearerAuth": [] }],
                "responses": { "200": { "description": "Idle settings" } }
            },
            "post": {
                "summary": "Configure idle auto-sleep timeout in seconds (0 = disabled)",
                "security": [{ "BearerAuth": [] }],
                "requestBody": {
                    "required": true,
                    "content": {
                        "application/json": {
                            "schema": {
                                "type": "object",
                                "required": ["idle_timeout_secs"],
                                "properties": {
                                    "idle_timeout_secs": { "type": "integer", "format": "uint64" }
                                }
                            }
                        }
                    }
                },
                "responses": { "200": { "description": "Idle settings updated" } }
            }
        },
        "/api/v1/wake": {
            "post": {
                "summary": "Hot-wake an auto-slept session using saved mount parameters (FAST_BOOT)",
                "security": [{ "BearerAuth": [] }],
                "responses": {
                    "202": { "description": "Wake remount initiated" },
                    "409": { "description": "Session is not auto-slept or already active" }
                }
            }
        },
        "/api/v1/usage": {
            "get": {
                "summary": "Get bilingual host directory read/write usage guide and copyable commands",
                "security": [{ "BearerAuth": [] }],
                "responses": { "200": { "description": "Host usage guide" } }
            }
        },
        "/api/v1/logs": {
            "get": {
                "summary": "Get recent sanitized runtime log lines",
                "security": [{ "BearerAuth": [] }],
                "parameters": [
                    { "name": "tail", "in": "query", "schema": { "type": "integer", "default": 200 } }
                ],
                "responses": { "200": { "description": "Log lines" } }
            }
        },
        "/api/v1/terminal/open": {
            "post": {
                "summary": "Open an HTTP REST PTY session (container shell or macOS guest OP_SHELL_PTY)",
                "security": [{ "BearerAuth": [] }],
                "responses": { "200": { "description": "Session created with session_id" } }
            }
        },
        "/api/v1/terminal/poll": {
            "get": {
                "summary": "Long-poll hex-encoded output bytes from an HTTP REST PTY session",
                "security": [{ "BearerAuth": [] }],
                "parameters": [
                    { "name": "session_id", "in": "query", "required": true, "schema": { "type": "string" } },
                    { "name": "timeout_ms", "in": "query", "schema": { "type": "integer", "default": 12000 } }
                ],
                "responses": { "200": { "description": "Hex output and optional exit code" } }
            }
        },
        "/api/v1/terminal/input": {
            "post": {
                "summary": "Send hex-encoded input bytes to an HTTP REST PTY session",
                "security": [{ "BearerAuth": [] }],
                "responses": { "200": { "description": "Input queued" } }
            }
        },
        "/api/v1/terminal/resize": {
            "post": {
                "summary": "Resize an HTTP REST PTY session (cols/rows)",
                "security": [{ "BearerAuth": [] }],
                "responses": { "200": { "description": "PTY resized" } }
            }
        },
        "/api/v1/terminal/close": {
            "post": {
                "summary": "Close an HTTP REST PTY session and release its slot",
                "security": [{ "BearerAuth": [] }],
                "responses": { "200": { "description": "Session closed" } }
            }
        },
        "/ws/terminal": {
            "get": {
                "summary": "WebSocket interactive PTY terminal (container shell or macOS guest OP_SHELL_PTY)",
                "security": [{ "BearerAuth": [] }],
                "parameters": [
                    { "name": "target", "in": "query", "schema": { "type": "string", "enum": ["container", "guest"], "default": "container" } },
                    { "name": "mode", "in": "query", "schema": { "type": "string", "enum": ["container", "guest"] }, "description": "Alias for target" },
                    { "name": "cols", "in": "query", "schema": { "type": "integer", "default": 80 } },
                    { "name": "rows", "in": "query", "schema": { "type": "integer", "default": 24 } },
                    { "name": "token", "in": "query", "schema": { "type": "string" } }
                ],
                "responses": {
                    "101": { "description": "Switching Protocols to WebSocket" },
                    "401": { "description": "Unauthorized" }
                }
            }
        },
        "/llms.txt": {
            "get": { "summary": "llms.txt operational index (public)", "responses": { "200": { "description": "Plain text markdown" } } }
        },
        "/openapi.json": {
            "get": { "summary": "OpenAPI 3.1.0 specification (public)", "responses": { "200": { "description": "OpenAPI JSON" } } }
        },
        "/api/v1/docs": {
            "get": { "summary": "Human & LLM operational documentation (public)", "responses": { "200": { "description": "Markdown or JSON docs" } } }
        },
        "/api/v1/llm-guide": {
            "get": { "summary": "Structured LLM Tool-Use / Function Calling guide (public)", "responses": { "200": { "description": "Tool schemas and workflows" } } }
        }
    });

    serde_json::json!({
        "openapi": "3.1.0",
        "info": {
            "title": "anymacfs Management API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Headless APFS/HFS+ mount orchestrator API (QEMU/KVM macOS Recovery + pure-Rust FUSE3 + Web Terminal + LLM Docs).",
            "license": { "name": "Apache-2.0" }
        },
        "servers": [
            { "url": "/", "description": "Current anymacfs instance" }
        ],
        "components": components,
        "paths": paths
    })
}

pub fn build_llm_guide_json(base_url: &str, auth_required: bool) -> serde_json::Value {
    let auth_header = if auth_required {
        "-H \"Authorization: Bearer $WEB_TOKEN\" "
    } else {
        ""
    };
    serde_json::json!({
        "service": "anymacfs",
        "version": env!("CARGO_PKG_VERSION"),
        "base_url": base_url,
        "auth": {
            "required": auth_required,
            "header": "Authorization: Bearer <WEB_TOKEN>",
            "ws_query": "?token=<WEB_TOKEN>",
            "public_endpoints": ["/api/v1/health", "/llms.txt", "/openapi.json", "/api/v1/docs", "/api/v1/llm-guide"]
        },
        "state_machine": {
            "phases": ["idle", "booting", "locked", "mounted", "unmounting", "error"],
            "transitions": [
                { "from": "idle", "action": "POST /api/v1/mount", "to": "booting" },
                { "from": "booting", "event": "encrypted volume detected without passphrase", "to": "locked" },
                { "from": "locked", "action": "POST /api/v1/unlock", "to": "mounted" },
                { "from": "booting", "event": "FUSE3 ready", "to": "mounted" },
                { "from": "mounted", "action": "POST /api/v1/unmount", "to": "unmounting" },
                { "from": "unmounting", "event": "reverse shutdown complete (web mode)", "to": "idle" }
            ]
        },
        "error_codes": {
            "400": "bad_request — missing target or invalid JSON parameters",
            "401": "unauthorized — invalid/missing WEB_TOKEN or wrong FileVault passphrase",
            "409": "conflict — mount requested while session is not idle/error",
            "503": "service_unavailable — guest VM or controller not ready"
        },
        "workflow_steps": [
            "1. Call GET /api/v1/disks to find target block devices or .img/.qcow2 files containing APFS/HFS+ partitions.",
            "2. Check `mounted_on_host == false`. Call POST /api/v1/mount with `{target, mount_point, read_only, ignore_permissions, passphrase?}`.",
            "3. Poll GET /api/v1/status every 1-2 seconds until `state == \"mounted\"` (or `\"locked\"` -> call POST /api/v1/unlock).",
            "4. Inspect GET /api/v1/usage for host filesystem path, PUID/PGID ownership, and propagation notes (\"direct\" in native mode, \":rshared\" in Docker).",
            "5. When finished, ALWAYS call POST /api/v1/eject before unplugging physical drives or terminating the container."
        ],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "list_disks",
                    "description": "Scan Linux block devices and GPT partition tables for APFS/HFS+/CoreStorage disks without booting a VM.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                },
                "http": { "method": "GET", "path": "/api/v1/disks" }
            },
            {
                "type": "function",
                "function": {
                    "name": "mount_apfs",
                    "description": "Boot headless macOS Recovery VM, optionally unlock FileVault, and mount APFS/HFS+ onto Linux FUSE3.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "target": { "type": "string", "description": "Block device (/dev/sdb) or image path" },
                            "mount_point": { "type": "string", "default": "/mnt/apfs" },
                            "read_only": { "type": "boolean", "default": false },
                            "ignore_permissions": { "type": "boolean", "default": true },
                            "puid": { "type": "integer", "default": 0 },
                            "pgid": { "type": "integer", "default": 0 },
                            "volume": { "type": "string", "description": "Optional specific volume name or UUID" },
                            "passphrase": { "type": "string", "description": "Optional FileVault passphrase (never persisted)" },
                            "key_file": { "type": "string", "description": "Optional FileVault passphrase file path inside container" },
                            "fast_boot": { "type": "boolean", "default": true },
                            "macos_version": { "type": "string", "enum": ["sequoia", "sonoma", "ventura"], "default": "sequoia" },
                            "disk_bus": { "type": "string", "enum": ["auto", "nvme", "virtio-blk", "sata", "usb"], "default": "auto" }
                        },
                        "required": ["target"]
                    }
                },
                "http": { "method": "POST", "path": "/api/v1/mount" }
            },
            {
                "type": "function",
                "function": {
                    "name": "get_status",
                    "description": "Check current session phase (idle/booting/locked/mounted/unmounting/error), runtime_mode, kvm_available, mounted volumes, and I/O stats.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                },
                "http": { "method": "GET", "path": "/api/v1/status" }
            },
            {
                "type": "function",
                "function": {
                    "name": "unlock_apfs",
                    "description": "Unlock a locked FileVault volume when status.state is 'locked'.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "device": { "type": "string", "description": "macOS device ID such as disk2s1" },
                            "passphrase": { "type": "string" }
                        },
                        "required": ["device", "passphrase"]
                    }
                },
                "http": { "method": "POST", "path": "/api/v1/unlock" }
            },
            {
                "type": "function",
                "function": {
                    "name": "safe_eject",
                    "description": "Flush caches, unmount Linux FUSE3, unmount & eject macOS disk, and cleanly shut down the VM.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "force": { "type": "boolean", "default": false },
                            "stop_vm": { "type": "boolean", "default": true }
                        }
                    }
                },
                "http": { "method": "POST", "path": "/api/v1/eject" }
            },
            {
                "type": "function",
                "function": {
                    "name": "list_snapshots",
                    "description": "List local APFS snapshots for a mounted APFS volume.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "device": { "type": "string", "description": "Guest APFS device ID such as disk2s1" }
                        }
                    }
                },
                "http": { "method": "GET", "path": "/api/v1/snapshots" }
            },
            {
                "type": "function",
                "function": {
                    "name": "create_snapshot",
                    "description": "Create a local APFS snapshot on a mounted APFS volume.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "device": { "type": "string" },
                            "snapshot_name": { "type": "string" }
                        },
                        "required": ["snapshot_name"]
                    }
                },
                "http": { "method": "POST", "path": "/api/v1/snapshots/create" }
            },
            {
                "type": "function",
                "function": {
                    "name": "mount_snapshot",
                    "description": "Remount the target disk onto an APFS snapshot read-only, or return to live R/W mount when snapshot_name is null/empty.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "device": { "type": "string" },
                            "snapshot_name": { "type": ["string", "null"] }
                        }
                    }
                },
                "http": { "method": "POST", "path": "/api/v1/snapshots/mount" }
            },
            {
                "type": "function",
                "function": {
                    "name": "configure_idle_sleep",
                    "description": "Configure automatic idle unmount & QEMU shutdown timeout in seconds (0 disables).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "idle_timeout_secs": { "type": "integer" }
                        },
                        "required": ["idle_timeout_secs"]
                    }
                },
                "http": { "method": "POST", "path": "/api/v1/settings/idle" }
            },
            {
                "type": "function",
                "function": {
                    "name": "hot_wake",
                    "description": "Hot-wake an auto-slept mount session via FAST_BOOT.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                },
                "http": { "method": "POST", "path": "/api/v1/wake" }
            }
        ],
        "curl_templates": {
            "health": format!("curl -s {base_url}/api/v1/health"),
            "disks": format!("curl -s {auth_header}{base_url}/api/v1/disks"),
            "mount": format!("curl -s -X POST {auth_header}-H 'Content-Type: application/json' -d '{{\"target\":\"/dev/sdb\",\"read_only\":false}}' {base_url}/api/v1/mount"),
            "status": format!("curl -s {auth_header}{base_url}/api/v1/status"),
            "unlock": format!("curl -s -X POST {auth_header}-H 'Content-Type: application/json' -d '{{\"device\":\"disk2s1\",\"passphrase\":\"<your-passphrase>\"}}' {base_url}/api/v1/unlock"),
            "snapshots_list": format!("curl -s {auth_header}{base_url}/api/v1/snapshots?device=disk2s1"),
            "snapshots_create": format!("curl -s -X POST {auth_header}-H 'Content-Type: application/json' -d '{{\"device\":\"disk2s1\",\"snapshot_name\":\"r3_snap_1\"}}' {base_url}/api/v1/snapshots/create"),
            "snapshots_mount": format!("curl -s -X POST {auth_header}-H 'Content-Type: application/json' -d '{{\"device\":\"disk2s1\",\"snapshot_name\":\"r3_snap_1\"}}' {base_url}/api/v1/snapshots/mount"),
            "idle_settings": format!("curl -s -X POST {auth_header}-H 'Content-Type: application/json' -d '{{\"idle_timeout_secs\":300}}' {base_url}/api/v1/settings/idle"),
            "wake": format!("curl -s -X POST {auth_header}{base_url}/api/v1/wake"),
            "usage": format!("curl -s {auth_header}{base_url}/api/v1/usage"),
            "logs": format!("curl -s {auth_header}{base_url}/api/v1/logs?tail=200"),
            "eject": format!("curl -s -X POST {auth_header}-H 'Content-Type: application/json' -d '{{\"force\":false,\"stop_vm\":true}}' {base_url}/api/v1/eject")
        }
    })
}

pub async fn get_llms_txt(State(state): State<WebAppState>, headers: HeaderMap) -> Response {
    let base = resolve_base_url(&state, Some(&headers));
    let body = build_llms_txt(&base, state.auth.auth_required);
    let mut resp = (StatusCode::OK, body).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

pub async fn get_openapi_json() -> impl IntoResponse {
    Json(build_openapi_spec())
}

#[derive(Debug, Deserialize)]
pub struct DocsQuery {
    #[serde(default)]
    pub format: Option<String>,
}

pub async fn get_docs(
    State(state): State<WebAppState>,
    headers: HeaderMap,
    Query(query): Query<DocsQuery>,
) -> Response {
    let base = resolve_base_url(&state, Some(&headers));
    let wants_json = query
        .format
        .as_deref()
        .is_some_and(|f| f.eq_ignore_ascii_case("json"))
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("application/json") && !a.contains("text/markdown"));

    if wants_json {
        return Json(build_llm_guide_json(&base, state.auth.auth_required)).into_response();
    }

    let md = build_llms_txt(&base, state.auth.auth_required);
    let mut resp = (StatusCode::OK, md).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    resp
}

pub async fn get_llm_guide(State(state): State<WebAppState>, headers: HeaderMap) -> impl IntoResponse {
    let base = resolve_base_url(&state, Some(&headers));
    Json(build_llm_guide_json(&base, state.auth.auth_required))
}
