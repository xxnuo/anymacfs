#!/usr/bin/env bash
set -euo pipefail

ANYMACFS_IMAGE="${ANYMACFS_IMAGE:-anymacfs:latest}"
ANYMACFS_CACHE_DIR="${ANYMACFS_CACHE_DIR:-$HOME/.cache/anymacfs}"

log_info() {
    printf '[anymacfs] %s\n' "$*"
}

log_warn() {
    printf '[anymacfs][警告] %s\n' "$*" >&2
}

log_err() {
    printf '[anymacfs][错误] %s\n' "$*" >&2
}

usage() {
    cat <<'EOF'
anymacfs 宿主机便捷入口脚本

用法:
  anymacfs.sh <命令> [参数...]

命令:
  check                                   检查宿主机 Docker、KVM、FUSE3、TUN 与内核参数
  list [--json] [paths...]                免启动 VM 扫描宿主机块设备或磁盘镜像中的 APFS/HFS+ 分区
  mount <target> [mount_point] [-- ...]   挂载 APFS/HFS+ 块设备或磁盘镜像到宿主机目录
  unmount [container_or_mount]            安全卸载并弹出运行中的 anymacfs 实例
  web [mount_point] [-d] [--port N] [-- ...]
                                          启动 WebUI / API 管理服务 (默认 127.0.0.1:8080)
  shell [--container] [container]         附加到运行中容器或 macOS Recovery 客户机终端
  status [container]                      查看运行中的 anymacfs 容器与卷状态
  help                                    显示此帮助信息

环境变量:
  ANYMACFS_IMAGE        容器镜像名称 (默认: anymacfs:latest)
  ANYMACFS_CACHE_DIR    缓存目录路径 (默认: $HOME/.cache/anymacfs)
  MACOS_VERSION         macOS Recovery 版本: sequoia | sonoma | ventura
  PUID / PGID           映射文件属主 UID/GID (mount 时默认当前用户 $(id -u)/$(id -g))
  IGNORE_PERMISSIONS    忽略 macOS 权限映射 (true | false)
  READ_ONLY             以只读模式挂载 (true | false)
  VOLUME                指定要挂载的 APFS/HFS+ 卷名或 UUID
  KEY_FILE              FileVault 密码文件路径 (自动以只读方式映射进容器)
  PASSPHRASE            FileVault 密码 (通过环境变量透传，不写入命令行参数或日志)
  FAST_BOOT             启用 QMP 快照热启动与热插拔 (true | false)
  DISK_BUS              QEMU 目标磁盘总线: auto | nvme | virtio-blk | sata | usb
  WEB_ENABLE            是否启用内嵌 WebUI (true | false)
  WEB_PORT              WebUI 监听端口 (默认: 8080)
  WEB_TOKEN             WebUI Bearer 认证令牌

示例:
  anymacfs.sh check
  anymacfs.sh list /path/to/disk.img
  anymacfs.sh mount /dev/sdb ./mnt/apfs
  anymacfs.sh mount ./apfs.img ./mnt/apfs -- READ_ONLY=true FAST_BOOT=true
  anymacfs.sh mount ./apfs.img ./mnt/apfs -- --read-only --fast-boot
  anymacfs.sh unmount ./mnt/apfs
  anymacfs.sh web
EOF
}

require_docker() {
    if ! command -v docker >/dev/null 2>&1; then
        log_err "未找到 docker 命令，请先安装 Docker。"
        exit 1
    fi
}

abs_path() {
    local p="$1"
    if command -v realpath >/dev/null 2>&1; then
        realpath -m "$p"
    elif command -v readlink >/dev/null 2>&1; then
        readlink -f "$p" 2>/dev/null || {
            case "$p" in
                /*) printf '%s\n' "$p" ;;
                *) printf '%s/%s\n' "$PWD" "$p" ;;
            esac
        }
    else
        case "$p" in
            /*) printf '%s\n' "$p" ;;
            *) printf '%s/%s\n' "$PWD" "$p" ;;
        esac
    fi
}

is_true() {
    case "${1:-}" in
        1|true|TRUE|yes|YES|on|ON|y|Y) return 0 ;;
        *) return 1 ;;
    esac
}

ensure_cache_dir() {
    mkdir -p "$ANYMACFS_CACHE_DIR"
}

check_and_prepare_mount_propagation() {
    local mnt="$1"
    mkdir -p "$mnt"

    if ! command -v findmnt >/dev/null 2>&1; then
        log_warn "未找到 findmnt，无法自动检测挂载传播属性；若宿主机看不到挂载文件，请确保该目录所在挂载支持 rshared。"
        return 0
    fi

    local prop
    prop="$(findmnt -no PROPAGATION -T "$mnt" 2>/dev/null || true)"
    case "$prop" in
        *shared*)
            return 0
            ;;
    esac

    # 若当前目录本身还不是独立挂载点且上层为 private，则尝试将目录自身绑定并设为 rshared（需要 root 或已配置用户权限）
    if [ "$(id -u)" -eq 0 ]; then
        if ! findmnt -M "$mnt" >/dev/null 2>&1; then
            mount --bind "$mnt" "$mnt" 2>/dev/null || true
        fi
        if mount --make-rshared "$mnt" 2>/dev/null; then
            log_info "已自动将 $mnt 配置为 rshared 挂载传播。"
            return 0
        fi
    fi

    log_warn "目录 '$mnt' 当前挂载传播属性为 '${prop:-unknown}' (非 shared/rshared)。"
    log_warn "Docker :rshared 挂载需要宿主机该路径处于 shared 传播域；如宿主机看不到挂载内容，请先执行:"
    log_warn "  sudo mount --bind \"$mnt\" \"$mnt\" && sudo mount --make-rshared \"$mnt\""
}

detect_seccomp_opt() {
    # 默认仅附加 apparmor:unconfined，保留容器其余默认隔离策略
    printf '%s\n' "apparmor:unconfined"
}

append_common_device_flags() {
    local -n _arr="$1"
    _arr+=(
        --device /dev/kvm:/dev/kvm
        --device /dev/fuse:/dev/fuse
        --device /dev/net/tun:/dev/net/tun
        --cap-add SYS_ADMIN
        --cap-add NET_ADMIN
        --security-opt "$(detect_seccomp_opt)"
    )
    if [ -e /dev/vhost-net ]; then
        _arr+=(--device /dev/vhost-net:/dev/vhost-net)
    fi
    if [ -e /dev/vhost-vsock ]; then
        _arr+=(--device /dev/vhost-vsock:/dev/vhost-vsock)
    fi
}

cmd_check() {
    local ok=1

    log_info "开始检查宿主机运行环境..."

    if command -v docker >/dev/null 2>&1; then
        log_info "[OK] docker: $(docker --version 2>/dev/null || printf '已安装')"
        if docker info >/dev/null 2>&1; then
            log_info "[OK] Docker daemon 连接正常"
        else
            log_warn "[失败] 无法连接 Docker daemon（请检查 docker 服务或当前用户 docker 组权限）"
            ok=0
        fi
        if docker compose version >/dev/null 2>&1; then
            log_info "[OK] docker compose: $(docker compose version --short 2>/dev/null || printf '可用')"
        else
            log_warn "[提示] 未检测到 docker compose 插件（不影响本脚本独立运行）"
        fi
        if docker image inspect "$ANYMACFS_IMAGE" >/dev/null 2>&1; then
            log_info "[OK] 镜像存在: $ANYMACFS_IMAGE"
        else
            log_warn "[提示] 本地尚未拉取/构建镜像 $ANYMACFS_IMAGE（可通过 docker compose build 构建）"
        fi
    else
        log_err "[失败] 未安装 docker"
        ok=0
    fi

    for dev in /dev/kvm /dev/fuse /dev/net/tun; do
        if [ -e "$dev" ]; then
            if [ -r "$dev" ] && [ -w "$dev" ]; then
                log_info "[OK] 设备可用: $dev"
            else
                log_warn "[注意] 设备存在但当前用户可能无读写权限: $dev"
            fi
        else
            log_err "[失败] 缺少内核设备节点: $dev"
            ok=0
        fi
    done

    local msrs_file="/sys/module/kvm/parameters/ignore_msrs"
    if [ -r "$msrs_file" ]; then
        local msrs_val
        msrs_val="$(cat "$msrs_file" 2>/dev/null || true)"
        case "$msrs_val" in
            Y|y|1)
                log_info "[OK] KVM ignore_msrs=$msrs_val"
                ;;
            *)
                log_info "[提示] KVM ignore_msrs=${msrs_val:-unknown}（若启动 macOS 遇到 MSR 相关异常，可考虑设置 kvm.ignore_msrs=1）"
                ;;
        esac
    else
        log_info "[提示] 未读取到 $msrs_file（KVM 模块可能未加载或处于非标准环境）"
    fi

    if [ "$ok" -eq 1 ]; then
        log_info "宿主机基础环境检查通过。"
        return 0
    else
        log_err "宿主机环境存在缺失项，请根据上方提示修复后重试。"
        return 1
    fi
}

cmd_list() {
    require_docker

    local -a docker_args=(run --rm)
    local -a list_args=()
    local -A mapped_dirs=()
    local dir_idx=0
    local json_mode=0

    while [ "$#" -gt 0 ]; do
        local arg="$1"
        shift
        case "$arg" in
            --json)
                json_mode=1
                list_args+=(--json)
                ;;
            -h|--help)
                list_args+=("$arg")
                ;;
            -*)
                list_args+=("$arg")
                ;;
            *)
                local abs
                abs="$(abs_path "$arg")"
                if [ -b "$abs" ]; then
                    docker_args+=(--device "$abs:$abs:r")
                    list_args+=("$abs")
                elif [ -e "$abs" ]; then
                    local dir base container_dir
                    if [ -d "$abs" ]; then
                        dir="$abs"
                        base=""
                    else
                        dir="$(dirname "$abs")"
                        base="$(basename "$abs")"
                    fi
                    if [ -z "${mapped_dirs[$dir]+x}" ]; then
                        dir_idx=$((dir_idx + 1))
                        container_dir="/disks/$dir_idx"
                        mapped_dirs["$dir"]="$container_dir"
                        docker_args+=(-v "$dir:$container_dir:ro")
                    else
                        container_dir="${mapped_dirs[$dir]}"
                    fi
                    if [ -n "$base" ]; then
                        list_args+=("$container_dir/$base")
                    else
                        list_args+=("$container_dir")
                    fi
                else
                    log_warn "路径不存在，仍按原始参数透传给容器: $arg"
                    list_args+=("$arg")
                fi
                ;;
        esac
    done

    # 若未指定具体路径，尝试只读暴露宿主机常见块设备与 /sys/block 供容器扫描
    if [ "${#list_args[@]}" -eq 0 ] || { [ "$json_mode" -eq 1 ] && [ "${#list_args[@]}" -eq 1 ]; }; then
        if [ -d /sys/block ]; then
            docker_args+=(-v /sys/block:/sys/block:ro)
        fi
        local dev
        shopt -s nullglob
        for dev in /dev/sd[a-z]* /dev/nvme[0-9]*n[0-9]* /dev/vd[a-z]* /dev/mmcblk[0-9]*; do
            if [ -b "$dev" ]; then
                docker_args+=(--device "$dev:$dev:r")
            fi
        done
        shopt -u nullglob
    fi

    docker "${docker_args[@]}" "$ANYMACFS_IMAGE" list ${list_args[@]+"${list_args[@]}"}
}

find_running_containers() {
    docker ps --filter "label=anymacfs.managed=true" --format '{{.ID}} {{.Names}}' 2>/dev/null || true
}

resolve_target_container() {
    local query="${1:-}"

    if [ -n "$query" ]; then
        # 1. 先精确匹配容器名或 ID
        if docker inspect "$query" >/dev/null 2>&1; then
            printf '%s\n' "$query"
            return 0
        fi
        # 2. 按 label 中的挂载点或目标设备匹配
        local abs_q
        abs_q="$(abs_path "$query")"
        local cid
        while read -r cid _name; do
            [ -n "$cid" ] || continue
            local lbl_mnt lbl_tgt
            lbl_mnt="$(docker inspect -f '{{index .Config.Labels "anymacfs.mount_point"}}' "$cid" 2>/dev/null || true)"
            lbl_tgt="$(docker inspect -f '{{index .Config.Labels "anymacfs.target"}}' "$cid" 2>/dev/null || true)"
            if [ "$lbl_mnt" = "$abs_q" ] || [ "$lbl_mnt" = "$query" ] || [ "$lbl_tgt" = "$abs_q" ] || [ "$lbl_tgt" = "$query" ]; then
                printf '%s\n' "$cid"
                return 0
            fi
        done < <(find_running_containers)

        log_err "未找到匹配的运行中容器: $query"
        return 1
    fi

    local -a matches=()
    while read -r cid _name; do
        [ -n "$cid" ] || continue
        matches+=("$cid")
    done < <(find_running_containers)

    if [ "${#matches[@]}" -eq 0 ]; then
        # 兼容 docker compose 默认容器名 anymacfs
        if docker ps --filter "name=^anymacfs$" --format '{{.ID}}' | grep -q .; then
            docker ps --filter "name=^anymacfs$" --format '{{.ID}}' | head -n 1
            return 0
        fi
        log_err "当前没有运行中的 anymacfs 容器。"
        return 1
    elif [ "${#matches[@]}" -gt 1 ]; then
        log_err "检测到多个运行中的 anymacfs 容器，请指定容器名或挂载点："
        docker ps --filter "label=anymacfs.managed=true" --format '  - {{.Names}} ({{.ID}}) 挂载点={{.Label "anymacfs.mount_point"}} 目标={{.Label "anymacfs.target"}}'
        return 1
    fi

    printf '%s\n' "${matches[0]}"
}

cmd_mount() {
    require_docker
    ensure_cache_dir

    if [ "$#" -lt 1 ]; then
        log_err "用法: anymacfs.sh mount <target> [mount_point] [-- <extra_env_or_flags>]"
        exit 1
    fi

    local target_arg="$1"
    shift

    local mount_point="./mnt/apfs"
    if [ "$#" -gt 0 ] && [ "$1" != "--" ]; then
        case "$1" in
            -*)
                ;;
            *)
                mount_point="$1"
                shift
                ;;
        esac
    fi

    local -a extra_env_args=()
    local -a extra_cli_flags=()
    local extra_has_key_file=0
    local extra_has_passphrase=0
    local extra_read_only=""
    local extra_web_enable=""
    local extra_web_port=""

    if [ "$#" -gt 0 ]; then
        if [ "$1" = "--" ]; then
            shift
        fi
        while [ "$#" -gt 0 ]; do
            local item="$1"
            shift
            if [ "$item" = "-e" ] && [ "$#" -gt 0 ]; then
                item="$1"
                shift
            fi
            case "$item" in
                *=*)
                    local k="${item%%=*}"
                    local v="${item#*=}"
                    case "$k" in
                        KEY_FILE)
                            extra_has_key_file=1
                            KEY_FILE="$v"
                            ;;
                        PASSPHRASE)
                            extra_has_passphrase=1
                            PASSPHRASE="$v"
                            ;;
                        READ_ONLY)
                            extra_read_only="$v"
                            extra_env_args+=(-e "$item")
                            ;;
                        WEB_ENABLE)
                            extra_web_enable="$v"
                            extra_env_args+=(-e "$item")
                            ;;
                        WEB_PORT)
                            extra_web_port="$v"
                            extra_env_args+=(-e "$item")
                            ;;
                        *)
                            extra_env_args+=(-e "$item")
                            ;;
                    esac
                    ;;
                *)
                    extra_cli_flags+=("$item")
                    if [ "$item" = "--read-only" ]; then
                        extra_read_only="true"
                    elif [ "$item" = "--no-web" ]; then
                        extra_web_enable="false"
                    elif [ "$item" = "--web-port" ] && [ "$#" -gt 0 ]; then
                        extra_web_port="$1"
                        extra_cli_flags+=("$1")
                        shift
                    elif [[ "$item" == --web-port=* ]]; then
                        extra_web_port="${item#--web-port=}"
                    fi
                    ;;
            esac
        done
    fi

    local abs_mount abs_cache
    abs_mount="$(abs_path "$mount_point")"
    abs_cache="$(abs_path "$ANYMACFS_CACHE_DIR")"
    check_and_prepare_mount_propagation "$abs_mount"

    local effective_ro="${extra_read_only:-${READ_ONLY:-false}}"
    local effective_puid="${PUID:-$(id -u)}"
    local effective_pgid="${PGID:-$(id -g)}"
    local effective_ignore_perm="${IGNORE_PERMISSIONS:-true}"
    local effective_web_enable="${extra_web_enable:-${WEB_ENABLE:-true}}"
    local effective_web_port="${extra_web_port:-${WEB_PORT:-8080}}"
    local effective_web_bind="${WEB_BIND:-0.0.0.0}"

    local abs_target
    abs_target="$(abs_path "$target_arg")"

    local container_target=""
    local -a target_docker_args=()

    if [ -b "$abs_target" ]; then
        if is_true "$effective_ro"; then
            target_docker_args+=(--device "$abs_target:$abs_target:r")
        else
            target_docker_args+=(--device "$abs_target:$abs_target")
        fi
        container_target="$abs_target"
    elif [ -e "$abs_target" ]; then
        local disk_dir disk_base
        if [ -d "$abs_target" ]; then
            disk_dir="$abs_target"
            container_target="/disks"
        else
            disk_dir="$(dirname "$abs_target")"
            disk_base="$(basename "$abs_target")"
            container_target="/disks/$disk_base"
        fi
        if is_true "$effective_ro"; then
            target_docker_args+=(-v "$disk_dir:/disks:ro")
        else
            target_docker_args+=(-v "$disk_dir:/disks")
        fi
    else
        log_err "目标块设备或镜像文件不存在: $target_arg"
        exit 1
    fi

    local safe_name
    safe_name="$(basename "$abs_mount" | tr -cd '[:alnum:]._-')"
    safe_name="${safe_name:-mnt}"
    local container_name="anymacfs-${safe_name}-$$"

    local -a docker_args=(
        run
        --rm
        --name "$container_name"
        --stop-signal SIGTERM
        --stop-timeout 60
        --label "anymacfs.managed=true"
        --label "anymacfs.mode=mount"
        --label "anymacfs.mount_point=$abs_mount"
        --label "anymacfs.target=$abs_target"
    )

    append_common_device_flags docker_args
    docker_args+=("${target_docker_args[@]}")

    docker_args+=(
        -v "$abs_cache:/cache"
        -v "$abs_mount:/mnt/apfs:rshared"
        -e "TARGET=$container_target"
        -e "MOUNT_POINT=/mnt/apfs"
        -e "CACHE_DIR=/cache"
        -e "PUID=$effective_puid"
        -e "PGID=$effective_pgid"
        -e "IGNORE_PERMISSIONS=$effective_ignore_perm"
        -e "READ_ONLY=$effective_ro"
        -e "WEB_ENABLE=$effective_web_enable"
        -e "WEB_PORT=$effective_web_port"
        -e "WEB_BIND=$effective_web_bind"
    )

    # 透传常用可选环境变量（仅在已设置时传递）
    for var_name in MACOS_VERSION VOLUME FAST_BOOT DISK_BUS RECOVERY_BUS CPU_CORES RAM_SIZE DEBUG WEB_TOKEN WEB_NO_AUTH; do
        if [ -n "${!var_name:-}" ]; then
            docker_args+=(-e "$var_name=${!var_name}")
        fi
    done

    # 若启用了 WebUI，则在宿主机回环映射端口
    if is_true "$effective_web_enable"; then
        docker_args+=(-p "127.0.0.1:${effective_web_port}:${effective_web_port}")
    fi

    # 处理 KEY_FILE 只读映射
    local has_key_file=0
    if [ -n "${KEY_FILE:-}" ] || [ "$extra_has_key_file" -eq 1 ]; then
        local abs_key
        abs_key="$(abs_path "$KEY_FILE")"
        if [ ! -f "$abs_key" ]; then
            log_err "KEY_FILE 不存在: $KEY_FILE"
            exit 1
        fi
        docker_args+=(
            -v "$abs_key:/run/anymacfs/keyfile:ro"
            -e "KEY_FILE=/run/anymacfs/keyfile"
        )
        has_key_file=1
    fi

    # 处理 PASSPHRASE：仅通过 -e PASSPHRASE 环境变量名透传（不直接暴露在打印日志中）
    local has_passphrase=0
    if [ -n "${PASSPHRASE:-}" ] || [ "$extra_has_passphrase" -eq 1 ]; then
        export PASSPHRASE
        docker_args+=(-e PASSPHRASE)
        has_passphrase=1
    fi

    docker_args+=(${extra_env_args[@]+"${extra_env_args[@]}"})

    # 若为交互式终端且未预设密码/密钥文件，附加 -it 并直接前台运行（保留 TTY，支持 3 次重试与 Ctrl+C）
    local run_foreground=0
    if [ -t 0 ] && [ -t 1 ] && [ "$has_key_file" -eq 0 ] && [ "$has_passphrase" -eq 0 ]; then
        docker_args+=(-it)
        run_foreground=1
    fi

    log_info "正在启动 anymacfs 挂载流程..."
    log_info "  目标: $abs_target"
    log_info "  宿主机读写目录: $abs_mount"
    log_info "  缓存目录: $abs_cache"
    log_info "  权限映射: PUID=$effective_puid PGID=$effective_pgid IGNORE_PERMISSIONS=$effective_ignore_perm READ_ONLY=$effective_ro"
    if is_true "$effective_web_enable"; then
        log_info "  WebUI 地址: http://127.0.0.1:${effective_web_port}"
    fi
    log_info "按 Ctrl+C (SIGINT) 或向进程发送 SIGTERM 可触发安全弹出并退出。"

    if [ "$run_foreground" -eq 1 ]; then
        set +e
        docker "${docker_args[@]}" "$ANYMACFS_IMAGE" mount ${extra_cli_flags[@]+"${extra_cli_flags[@]}"}
        local rc=$?
        set -e
        return "$rc"
    fi

    local docker_pid=""
    local shutting_down=0

    handle_signal() {
        if [ "$shutting_down" -eq 1 ]; then
            return 0
        fi
        shutting_down=1
        printf '\n'
        log_info "收到退出信号，正在通知容器 $container_name 刷写缓存并安全弹出..."
        docker stop -t 60 "$container_name" >/dev/null 2>&1 || true
        if [ -n "$docker_pid" ]; then
            wait "$docker_pid" 2>/dev/null || true
        fi
    }

    trap handle_signal INT TERM

    set +e
    docker "${docker_args[@]}" "$ANYMACFS_IMAGE" mount ${extra_cli_flags[@]+"${extra_cli_flags[@]}"} &
    docker_pid=$!
    wait "$docker_pid"
    local rc=$?
    set -e

    trap - INT TERM
    return "$rc"
}

cmd_unmount() {
    require_docker
    local cid
    cid="$(resolve_target_container "${1:-}")"

    log_info "正在安全卸载并停止容器: $cid"
    if docker exec "$cid" /usr/local/bin/anymacfs unmount >/dev/null 2>&1; then
        log_info "已通过 ctrl.sock 触发容器内卷卸载，正在等待容器退出..."
    else
        log_info "正在向容器发送 SIGTERM 触发优雅停机与卷弹出..."
    fi
    docker stop -t 60 "$cid" >/dev/null
    log_info "容器 $cid 已安全弹出并退出。"
}

cmd_web() {
    require_docker
    ensure_cache_dir

    local mount_point="./mnt/apfs"
    if [ "$#" -gt 0 ] && [ "$1" != "--" ]; then
        case "$1" in
            -*|*=*)
                ;;
            *)
                mount_point="$1"
                shift
                ;;
        esac
    fi

    local web_port="${WEB_PORT:-8080}"
    local web_bind="${WEB_BIND:-0.0.0.0}"
    local detach=0
    local -a extra_env_args=()
    local -a web_cli_args=()

    while [ "$#" -gt 0 ]; do
        local item="$1"
        shift
        if [ "$item" = "--" ]; then
            continue
        fi
        if [ "$item" = "-e" ] && [ "$#" -gt 0 ]; then
            item="$1"
            shift
        fi
        case "$item" in
            -d|--detach)
                detach=1
                ;;
            --port)
                if [ "$#" -lt 1 ]; then
                    log_err "--port 需要端口号参数"
                    exit 1
                fi
                web_port="$1"
                web_cli_args+=(--port "$1")
                shift
                ;;
            --port=*)
                web_port="${item#--port=}"
                web_cli_args+=("$item")
                ;;
            --bind)
                if [ "$#" -lt 1 ]; then
                    log_err "--bind 需要 IP 地址参数"
                    exit 1
                fi
                web_bind="$1"
                web_cli_args+=(--bind "$1")
                shift
                ;;
            --bind=*)
                web_bind="${item#--bind=}"
                web_cli_args+=("$item")
                ;;
            *=*)
                local k="${item%%=*}"
                local v="${item#*=}"
                case "$k" in
                    WEB_PORT)
                        web_port="$v"
                        ;;
                    WEB_BIND)
                        web_bind="$v"
                        ;;
                    *)
                        extra_env_args+=(-e "$item")
                        ;;
                esac
                ;;
            *)
                web_cli_args+=("$item")
                ;;
        esac
    done

    local abs_mount abs_cache
    abs_mount="$(abs_path "$mount_point")"
    abs_cache="$(abs_path "$ANYMACFS_CACHE_DIR")"
    check_and_prepare_mount_propagation "$abs_mount"

    local container_name="anymacfs-web-$$"

    local -a docker_args=(
        run
        --rm
        --name "$container_name"
        --stop-signal SIGTERM
        --stop-timeout 60
        --label "anymacfs.managed=true"
        --label "anymacfs.mode=web"
        --label "anymacfs.mount_point=$abs_mount"
        -p "127.0.0.1:${web_port}:${web_port}"
        -v "$abs_cache:/cache"
        -v "$abs_mount:/mnt/apfs:rshared"
        -e "MOUNT_POINT=/mnt/apfs"
        -e "CACHE_DIR=/cache"
        -e "PUID=${PUID:-$(id -u)}"
        -e "PGID=${PGID:-$(id -g)}"
        -e "WEB_BIND=$web_bind"
        -e "WEB_PORT=$web_port"
    )

    append_common_device_flags docker_args

    for var_name in MACOS_VERSION IGNORE_PERMISSIONS READ_ONLY FAST_BOOT DISK_BUS RECOVERY_BUS CPU_CORES RAM_SIZE DEBUG WEB_TOKEN WEB_NO_AUTH; do
        if [ -n "${!var_name:-}" ]; then
            docker_args+=(-e "$var_name=${!var_name}")
        fi
    done

    docker_args+=(${extra_env_args[@]+"${extra_env_args[@]}"})

    local run_foreground=0
    if [ "$detach" -eq 1 ]; then
        docker_args+=(-d)
    elif [ -t 0 ] && [ -t 1 ]; then
        docker_args+=(-it)
        run_foreground=1
    fi

    log_info "正在启动 anymacfs WebUI 管理服务..."
    log_info "  访问地址: http://127.0.0.1:${web_port}"
    log_info "  宿主机挂载点: $abs_mount"
    log_info "  缓存目录: $abs_cache"

    if [ "$detach" -eq 1 ]; then
        local cid
        cid="$(docker "${docker_args[@]}" "$ANYMACFS_IMAGE" web ${web_cli_args[@]+"${web_cli_args[@]}"})"
        log_info "WebUI 已在后台启动: 容器名=$container_name (${cid:0:12})"
        log_info "使用 'anymacfs.sh unmount $container_name' 可安全停止服务。"
        return 0
    fi

    if [ "$run_foreground" -eq 1 ]; then
        set +e
        docker "${docker_args[@]}" "$ANYMACFS_IMAGE" web ${web_cli_args[@]+"${web_cli_args[@]}"}
        local rc=$?
        set -e
        return "$rc"
    fi

    local docker_pid=""
    local shutting_down=0

    handle_web_signal() {
        if [ "$shutting_down" -eq 1 ]; then
            return 0
        fi
        shutting_down=1
        printf '\n'
        log_info "收到退出信号，正在优雅关闭 WebUI 容器 $container_name..."
        docker stop -t 60 "$container_name" >/dev/null 2>&1 || true
        if [ -n "$docker_pid" ]; then
            wait "$docker_pid" 2>/dev/null || true
        fi
    }

    trap handle_web_signal INT TERM

    set +e
    docker "${docker_args[@]}" "$ANYMACFS_IMAGE" web ${web_cli_args[@]+"${web_cli_args[@]}"} &
    docker_pid=$!
    wait "$docker_pid"
    local rc=$?
    set -e

    trap - INT TERM
    return "$rc"
}

cmd_shell() {
    require_docker

    local use_container=0
    local target_query=""
    local -a extra_args=()

    while [ "$#" -gt 0 ]; do
        case "$1" in
            --container)
                use_container=1
                shift
                ;;
            -h|--help)
                printf '用法: anymacfs.sh shell [--container] [container_or_mount]\n'
                return 0
                ;;
            --cmd)
                if [ "$#" -lt 2 ]; then
                    log_err "--cmd 需要参数"
                    exit 1
                fi
                extra_args+=(--cmd "$2")
                shift 2
                ;;
            *)
                target_query="$1"
                shift
                ;;
        esac
    done

    local cid
    cid="$(resolve_target_container "$target_query")"

    local -a exec_flags=(-i)
    if [ -t 0 ] && [ -t 1 ]; then
        exec_flags+=(-t)
    fi

    if [ "$use_container" -eq 1 ]; then
        exec docker exec "${exec_flags[@]}" "$cid" /usr/local/bin/anymacfs shell --container ${extra_args[@]+"${extra_args[@]}"}
    else
        exec docker exec "${exec_flags[@]}" "$cid" /usr/local/bin/anymacfs shell ${extra_args[@]+"${extra_args[@]}"}
    fi
}

cmd_status() {
    require_docker

    local query="${1:-}"
    if [ -n "$query" ]; then
        local cid
        cid="$(resolve_target_container "$query")"
        docker exec "$cid" /usr/local/bin/anymacfs status
        return 0
    fi

    local running
    running="$(docker ps --filter "label=anymacfs.managed=true" --format '{{.ID}} {{.Names}} {{.Status}}' 2>/dev/null || true)"
    if [ -z "$running" ]; then
        if docker ps --filter "name=^anymacfs$" --format '{{.ID}}' | grep -q .; then
            docker exec anymacfs /usr/local/bin/anymacfs status
            return 0
        fi
        log_info "当前没有运行中的 anymacfs 容器。"
        return 0
    fi

    log_info "运行中的 anymacfs 容器："
    while read -r cid cname cstatus; do
        [ -n "$cid" ] || continue
        local mnt tgt
        mnt="$(docker inspect -f '{{index .Config.Labels "anymacfs.mount_point"}}' "$cid" 2>/dev/null || true)"
        tgt="$(docker inspect -f '{{index .Config.Labels "anymacfs.target"}}' "$cid" 2>/dev/null || true)"
        printf -- '- 容器: %s (%s) | 状态: %s | 目标: %s | 挂载点: %s\n' \
            "$cname" "$cid" "$cstatus" "${tgt:--}" "${mnt:--}"
        docker exec "$cid" /usr/local/bin/anymacfs status 2>/dev/null || true
    done <<< "$running"
}

main() {
    if [ "$#" -eq 0 ]; then
        usage
        exit 0
    fi

    local cmd="$1"
    shift

    case "$cmd" in
        check)
            cmd_check "$@"
            ;;
        list)
            cmd_list "$@"
            ;;
        mount)
            cmd_mount "$@"
            ;;
        unmount|umount)
            cmd_unmount "$@"
            ;;
        web|serve)
            cmd_web "$@"
            ;;
        shell)
            cmd_shell "$@"
            ;;
        status)
            cmd_status "$@"
            ;;
        help|-h|--help)
            usage
            ;;
        *)
            log_err "未知命令: $cmd"
            usage
            exit 1
            ;;
    esac
}

main "$@"
