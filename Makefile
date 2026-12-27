.DEFAULT_GOAL := help

SHELL := /usr/bin/env bash
.SHELLFLAGS := -euo pipefail -c
export PATH := $(HOME)/.nsh/bin:$(HOME)/.local/bin:$(HOME)/.cargo/bin:$(PATH)

PKG_VERSION := $(shell awk -F'"' '/^version = / {print $$2; exit}' Cargo.toml)
VERSION ?= $(if $(GITHUB_REF_NAME),$(patsubst v%,%,$(GITHUB_REF_NAME)),$(PKG_VERSION))
DIST_DIR ?= dist
RELEASE_DIR ?= $(DIST_DIR)/release
TMP_DIR ?= .tmp
RUNTIME_BUNDLE ?= $(TMP_DIR)/runtime-bundle.amfs.zst
IMAGE ?= anymacfs

DEV_MODE ?= auto
DEV_BIND ?= 127.0.0.1
DEV_PORT ?= 8080
SUDO ?= auto
WITH_RUNTIME ?= 0
WITH_SERVER ?= 0
FORCE_BUNDLE ?= 0
REBUILD_WEB ?= 0
RUST_LOG ?= info
ARGS ?=

RELEASE_FORMATS ?= auto
SKIP_TESTS ?= 0
DOCKER_SAVE ?= 1
WEBUI_SOURCE ?= prebuilt

BUNDLE_INPUTS := crates/anymacfs-agent crates/anymacfs-proto assets scripts/pack-runtime-bundle.py docker/Dockerfile.standalone

.PHONY: help dev dev-web build build-web build-bundle build-desktop build-server build-docker release test test-fast test-ui test-ui-web test-cross test-e2e test-all clean clean-all

help:
	@echo "AnyMacFS 可用 Make 目标:"
	@echo "  make dev               启动开发版 (自动选择原生桌面或 Web 模式)"
	@echo "  make dev-web           启动开发版 Web 控制台 ($(DEV_BIND):$(DEV_PORT))"
	@echo "  make build             构建当前平台发布产物到 $(DIST_DIR)/"
	@echo "  make release           CI 全量构建与多格式打包到 $(RELEASE_DIR)/"
	@echo "  make test              运行完整标准测试集 (单元 + 集成 + UI 无头/真浏览器 + 交叉检查)"
	@echo "  make test-fast         快速运行单元 + 非 VM 集成 + UI 无头/真浏览器测试"
	@echo "  make test-ui           仅运行自动化 UI 功能测试 (Headless 全流程 + 真浏览器 WebUI)"
	@echo "  make test-ui-web       仅运行真浏览器 WebUI (WASM + Chrome CDP) 端到端测试"
	@echo "  make test-cross        仅运行跨平台交叉编译检查 (musl / Windows / WASM)"
	@echo "  make test-e2e          运行隔离目录真机 QEMU + FUSE 全链路端到端测试"
	@echo "  make test-all          运行全部测试集 (含真机 KVM + FUSE E2E)"
	@echo "  make build-web         仅构建 NSH WebAssembly WebUI (ui/dist-web/)"
	@echo "  make build-bundle      增量导出 AMFSBNDL 运行时压缩包 ($(RUNTIME_BUNDLE))"
	@echo "  make build-desktop     构建统一桌面版 $(DIST_DIR)/anymacfs"
	@echo "  make build-server      构建静态 musl 服务端 $(DIST_DIR)/anymacfs-server"
	@echo "  make build-docker      构建 Docker 镜像 $(IMAGE):$(VERSION) 与 :latest"
	@echo "  make clean             清理 $(DIST_DIR)/ 与临时打包目录"
	@echo "  make clean-all         清理全部构建产物、运行时包与 Cargo 缓存"
	@echo ""
	@echo "常用变量:"
	@echo "  DEV_MODE=auto|desktop|web  dev 启动模式 (默认: $(DEV_MODE))"
	@echo "  DEV_BIND=127.0.0.1         Web 开发绑定地址 (默认: $(DEV_BIND))"
	@echo "  DEV_PORT=8080              Web 开发端口 (默认: $(DEV_PORT))"
	@echo "  SUDO=auto|1|0              开发运行时是否自动申请管理员权限 (默认: auto，不以 root 编译)"
	@echo "  WITH_RUNTIME=1             dev 模式下若缺失运行时包则自动构建并嵌入"
	@echo "  WITH_SERVER=1              Linux build 时一并构建静态服务端"
	@echo "  FORCE_BUNDLE=1             强制重新导出 $(RUNTIME_BUNDLE)"
	@echo "  REBUILD_WEB=1              dev-web 模式下强制重新构建 WebUI"
	@echo "  ARGS=\"...\"                 透传给运行程序的额外参数"
	@echo "  VERSION=...                发布版本号 (默认: $(VERSION))"
	@echo "  RELEASE_FORMATS=auto       发布格式: auto 或空格分隔 tar/deb/rpm/arch/docker"
	@echo "  SKIP_TESTS=1               release 时跳过测试门禁"
	@echo "  DOCKER_SAVE=0              release 时跳过 docker save 镜像归档"

dev:
	@mode="$(DEV_MODE)"; \
	if [[ "$$mode" == "auto" ]]; then \
		if [[ "$$(uname -s)" == "Linux" ]] \
			&& [[ -n "$${DISPLAY:-}$${WAYLAND_DISPLAY:-}" ]] \
			&& command -v pkg-config >/dev/null 2>&1 \
			&& pkg-config --exists gtk4; then \
			mode="desktop"; \
		else \
			mode="web"; \
		fi; \
	fi; \
	if [[ "$(WITH_RUNTIME)" == "1" && ! -s "$(RUNTIME_BUNDLE)" ]]; then \
		$(MAKE) build-bundle; \
	fi; \
	bundle_abs="$(abspath $(RUNTIME_BUNDLE))"; \
	if [[ "$$mode" == "desktop" ]]; then \
		features="native-engine"; \
		if [[ -s "$(RUNTIME_BUNDLE)" ]]; then \
			features="embedded-runtime"; \
		fi; \
		echo "[dev] 构建桌面开发版 (features=$$features)..."; \
		if [[ "$$features" == "embedded-runtime" ]]; then \
			ANYMACFS_RUNTIME_BUNDLE="$$bundle_abs" cargo build --manifest-path ui/Cargo.toml --bin anymacfs --features "$$features"; \
		else \
			cargo build --manifest-path ui/Cargo.toml --bin anymacfs --features "$$features"; \
		fi; \
		echo "[dev] 启动桌面开发版: ui/target/debug/anymacfs $(ARGS)"; \
		use_sudo=0; \
		if [[ "$(SUDO)" == "1" ]]; then \
			use_sudo=1; \
		elif [[ "$(SUDO)" == "auto" && "$$(id -u)" -ne 0 && ! -f /.dockerenv && ! -f /run/.containerenv ]]; then \
			use_sudo=1; \
		fi; \
		if [[ "$$use_sudo" == "1" ]]; then \
			exec sudo --preserve-env=RUST_LOG,ANYMACFS_WEB_DIST,DISPLAY,WAYLAND_DISPLAY,XAUTHORITY,XDG_RUNTIME_DIR,DBUS_SESSION_BUS_ADDRESS,XDG_CURRENT_DESKTOP,XDG_SESSION_TYPE env RUST_LOG="$(RUST_LOG)" ui/target/debug/anymacfs $(ARGS); \
		elif [[ "$(SUDO)" == "0" ]]; then \
			exec env RUST_LOG="$(RUST_LOG)" ANYMACFS_NO_ELEVATE=1 ui/target/debug/anymacfs $(ARGS); \
		else \
			exec env RUST_LOG="$(RUST_LOG)" ui/target/debug/anymacfs $(ARGS); \
		fi; \
	elif [[ "$$mode" == "web" ]]; then \
		if [[ "$(REBUILD_WEB)" == "1" || ! -s "ui/dist-web/index.html" ]]; then \
			$(MAKE) build-web; \
		fi; \
		features=""; \
		if [[ -s "$(RUNTIME_BUNDLE)" ]]; then \
			features="--features embedded-runtime"; \
		fi; \
		echo "[dev] 构建 Web 服务端开发版 ($$features)..."; \
		if [[ -n "$$features" ]]; then \
			ANYMACFS_RUNTIME_BUNDLE="$$bundle_abs" cargo build -p anymacfs $$features; \
		else \
			cargo build -p anymacfs; \
		fi; \
		echo "[dev] 启动 Web 开发版: http://$(DEV_BIND):$(DEV_PORT)"; \
		use_sudo=0; \
		if [[ "$(SUDO)" == "1" ]]; then \
			use_sudo=1; \
		elif [[ "$(SUDO)" == "auto" && "$$(id -u)" -ne 0 && ! -f /.dockerenv && ! -f /run/.containerenv ]]; then \
			use_sudo=1; \
		fi; \
		if [[ "$$use_sudo" == "1" ]]; then \
			exec sudo --preserve-env=RUST_LOG,ANYMACFS_WEB_DIST env RUST_LOG="$(RUST_LOG)" target/debug/anymacfs web --no-open --bind "$(DEV_BIND)" --port "$(DEV_PORT)" $(ARGS); \
		else \
			exec env RUST_LOG="$(RUST_LOG)" target/debug/anymacfs web --no-open --bind "$(DEV_BIND)" --port "$(DEV_PORT)" $(ARGS); \
		fi; \
	else \
		echo "[dev] ERROR: 不支持的 DEV_MODE=$$mode (可选: auto, desktop, web)" >&2; \
		exit 1; \
	fi

dev-web:
	@$(MAKE) dev DEV_MODE=web

build:
	@os="$$(uname -s)"; \
	arch="$$(uname -m)"; \
	echo "[build] 目标平台: $$os $$arch"; \
	case "$$os" in \
		Linux) \
			if [[ "$$arch" == "x86_64" ]]; then \
				$(MAKE) build-web; \
				$(MAKE) build-bundle; \
				if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists gtk4 && command -v nsh >/dev/null 2>&1; then \
					ANYMACFS_RUNTIME_BUNDLE="$(abspath $(RUNTIME_BUNDLE))" bash scripts/build-ui.sh --desktop-only; \
					if [[ "$(WITH_SERVER)" == "1" ]]; then \
						$(MAKE) build-server; \
					fi; \
				else \
					$(MAKE) build-server; \
				fi; \
			else \
				echo "[build] ERROR: 暂不支持的 Linux 架构: $$arch" >&2; \
				exit 1; \
			fi; \
			;; \
		Darwin) \
			cd ui && nsh package --target macos --out "$(abspath $(DIST_DIR))"; \
			;; \
		MINGW*|MSYS*|CYGWIN*) \
			powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-windows.ps1; \
			;; \
		*) \
			echo "[build] ERROR: 暂不支持的平台: $$os $$arch" >&2; \
			exit 1; \
			;; \
	esac

build-web:
	@bash scripts/build-ui.sh --web-only

build-bundle:
	@mkdir -p "$(TMP_DIR)"; \
	need_build=0; \
	if [[ "$(FORCE_BUNDLE)" == "1" || ! -s "$(RUNTIME_BUNDLE)" ]]; then \
		need_build=1; \
	elif [[ -n "$$(find $(BUNDLE_INPUTS) -type f -newer "$(RUNTIME_BUNDLE)" -print -quit 2>/dev/null)" ]]; then \
		need_build=1; \
	fi; \
	if [[ "$$need_build" == "0" ]]; then \
		echo "[build-bundle] 复用最新运行时包: $(RUNTIME_BUNDLE)"; \
		exit 0; \
	fi; \
	mirror="$${CARGO_SPARSE_MIRROR:-}"; \
	if [[ -z "$$mirror" && -f "$$HOME/.cargo/config.toml" ]]; then \
		if grep -q 'mirrors.ustc.edu.cn/crates.io-index' "$$HOME/.cargo/config.toml" || grep -q 'mirrors.tuna.tsinghua.edu.cn/crates.io-index' "$$HOME/.cargo/config.toml"; then \
			mirror="sparse+https://mirrors.ustc.edu.cn/crates.io-index/"; \
		fi; \
	fi; \
	build_args=(); \
	if [[ -n "$$mirror" ]]; then \
		echo "[build-bundle] 使用 CARGO_SPARSE_MIRROR=$$mirror"; \
		build_args+=(--build-arg "CARGO_SPARSE_MIRROR=$$mirror"); \
	fi; \
	echo "[build-bundle] 导出运行时包到 $(RUNTIME_BUNDLE)..."; \
	if docker buildx version >/dev/null 2>&1; then \
		docker buildx build \
			-f docker/Dockerfile.standalone \
			"$${build_args[@]}" \
			--target export-bundle \
			--output "type=local,dest=$(TMP_DIR)" \
			.; \
	else \
		tag="anymacfs-bundle-export:$$$$"; \
		cid=""; \
		trap '[[ -n "$$cid" ]] && docker rm -f "$$cid" >/dev/null 2>&1 || true; docker rmi -f "$$tag" >/dev/null 2>&1 || true' EXIT; \
		docker build -f docker/Dockerfile.standalone "$${build_args[@]}" --target export-bundle -t "$$tag" .; \
		cid="$$(docker create "$$tag" /runtime-bundle.amfs.zst)"; \
		docker cp "$$cid:/runtime-bundle.amfs.zst" "$(RUNTIME_BUNDLE)"; \
	fi; \
	ls -lh "$(RUNTIME_BUNDLE)"

build-desktop: build-web build-bundle
	@ANYMACFS_RUNTIME_BUNDLE="$(abspath $(RUNTIME_BUNDLE))" bash scripts/build-ui.sh --desktop-only

build-server:
	@SKIP_DESKTOP_BUILD=1 bash scripts/build-standalone.sh

build-docker:
	@if [[ ! -s "ui/dist-web/index.html" ]]; then \
		$(MAKE) build-web; \
	fi; \
	mirror="$${CARGO_SPARSE_MIRROR:-}"; \
	if [[ -z "$$mirror" && -f "$$HOME/.cargo/config.toml" ]]; then \
		if grep -q 'mirrors.ustc.edu.cn/crates.io-index' "$$HOME/.cargo/config.toml" || grep -q 'mirrors.tuna.tsinghua.edu.cn/crates.io-index' "$$HOME/.cargo/config.toml"; then \
			mirror="sparse+https://mirrors.ustc.edu.cn/crates.io-index/"; \
		fi; \
	fi; \
	build_args=(--build-arg "WEBUI_SOURCE=$(WEBUI_SOURCE)"); \
	if [[ -n "$$mirror" ]]; then \
		build_args+=(--build-arg "CARGO_SPARSE_MIRROR=$$mirror"); \
	fi; \
	docker build -f docker/Dockerfile "$${build_args[@]}" -t "$(IMAGE):$(VERSION)" -t "$(IMAGE):latest" .

release:
	@VERSION="$(VERSION)" \
	DIST_DIR="$(DIST_DIR)" \
	RELEASE_DIR="$(RELEASE_DIR)" \
	TMP_DIR="$(TMP_DIR)" \
	IMAGE="$(IMAGE)" \
	RELEASE_FORMATS="$(RELEASE_FORMATS)" \
	SKIP_TESTS="$(SKIP_TESTS)" \
	DOCKER_SAVE="$(DOCKER_SAVE)" \
	WEBUI_SOURCE="$(WEBUI_SOURCE)" \
	bash scripts/release.sh

test:
	@bash scripts/run-test-suite.sh --profile full

test-fast:
	@bash scripts/run-test-suite.sh --profile fast

test-ui:
	@bash scripts/run-test-suite.sh --only ui-unit,ui-web --strict-targets

test-ui-web:
	@bash scripts/run-test-suite.sh --only ui-web --strict-targets

test-cross:
	@bash scripts/run-test-suite.sh --profile cross --strict-targets

test-e2e:
	@bash scripts/run-test-suite.sh --profile e2e

test-all:
	@bash scripts/run-test-suite.sh --profile all

clean:
	@rm -rf "$(DIST_DIR)" "$(TMP_DIR)/release" "$(TMP_DIR)/nsh-web-out"

clean-all: clean
	@rm -rf "$(RUNTIME_BUNDLE)" ui/dist-web
	@cargo clean
	@cargo clean --manifest-path ui/Cargo.toml
