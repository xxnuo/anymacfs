#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Unified AnyMacFS test suite runner.
# Ensures every run covers unit tests, non-VM integration tests, UI thin/native
# feature matrices, cross-platform compile checks (musl / Windows / WASM), and
# optional real-machine KVM+FUSE E2E without silently dropping test targets.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

PROFILE="full"
ONLY_TIERS=""
STRICT_TARGETS=0
STRICT_FIXTURES=0
TEST_THREADS="${ANYMACFS_TEST_THREADS:-1}"
LOG_DIR="$REPO_ROOT/.tmp/test-suite"

usage() {
    cat <<'EOF'
Usage: scripts/run-test-suite.sh [options]

Profiles:
  --profile fast   Unit + non-VM integration + UI (default & thin-client)
  --profile cross  Cross-target compile/test checks (Linux musl, Windows GNU, WebUI WASM)
  --profile full   fast + cross (default; used by `make test` and `scripts/release.sh`)
  --profile e2e    Real-machine KVM + QEMU + FUSE + IPC end-to-end tests
  --profile all    full + e2e

Options:
  --only <list>       Comma-separated tier names to run:
                      workspace-unit,workspace-integration,ui-unit,ui-web,
                      cross-musl,cross-windows,cross-wasm,real-machine-e2e
  --strict-targets    Fail if a cross-compilation rustup target is not installed
  --strict-fixtures   Set ANYMACFS_STRICT_FIXTURES=1 so fixture tests fail if missing
  --threads <N>       Rust test thread count (default: 1)
  -h, --help          Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profile)
            PROFILE="${2:?missing value for --profile}"
            shift 2
            ;;
        --only)
            ONLY_TIERS="${2:?missing value for --only}"
            shift 2
            ;;
        --strict-targets)
            STRICT_TARGETS=1
            shift
            ;;
        --strict-fixtures)
            STRICT_FIXTURES=1
            shift
            ;;
        --threads)
            TEST_THREADS="${2:?missing value for --threads}"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "[test-suite] ERROR: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

mkdir -p "$LOG_DIR"

if [[ "$STRICT_FIXTURES" == "1" ]]; then
    export ANYMACFS_STRICT_FIXTURES=1
fi

declare -a TIERS=()
if [[ -n "$ONLY_TIERS" ]]; then
    IFS=',' read -r -a TIERS <<< "$ONLY_TIERS"
else
    case "$PROFILE" in
        fast)
            TIERS=(workspace-unit workspace-integration ui-unit ui-web)
            ;;
        cross)
            TIERS=(cross-musl cross-windows cross-wasm)
            ;;
        full)
            TIERS=(workspace-unit workspace-integration ui-unit ui-web cross-musl cross-windows cross-wasm)
            ;;
        e2e)
            TIERS=(real-machine-e2e)
            ;;
        all)
            TIERS=(workspace-unit workspace-integration ui-unit ui-web cross-musl cross-windows cross-wasm real-machine-e2e)
            ;;
        *)
            echo "[test-suite] ERROR: unsupported profile: $PROFILE" >&2
            exit 2
            ;;
    esac
fi

has_rust_target() {
    local target="$1"
    command -v rustup >/dev/null 2>&1 && rustup target list --installed | grep -qx "$target"
}

has_gtk4() {
    [[ "$(uname -s)" == "Linux" ]] && command -v pkg-config >/dev/null 2>&1 && pkg-config --exists gtk4
}

has_chrome() {
    [[ -n "${CHROME_BIN:-}" && -x "${CHROME_BIN}" ]] \
        || command -v google-chrome-stable >/dev/null 2>&1 \
        || command -v google-chrome >/dev/null 2>&1 \
        || command -v chromium >/dev/null 2>&1 \
        || command -v chromium-browser >/dev/null 2>&1 \
        || [[ -x /opt/google/chrome/google-chrome ]]
}

declare -a RESULT_NAMES=()
declare -a RESULT_STATUS=()
declare -a RESULT_ELAPSED=()
declare -a RESULT_NOTES=()
FAILED=0

record_result() {
    RESULT_NAMES+=("$1")
    RESULT_STATUS+=("$2")
    RESULT_ELAPSED+=("$3")
    RESULT_NOTES+=("$4")
    if [[ "$2" == "FAIL" ]]; then
        FAILED=1
    fi
}

run_tier_cmd() {
    local tier="$1"
    local note="$2"
    shift 2
    local log_file="$LOG_DIR/${tier}.log"
    local start_ts end_ts elapsed
    start_ts="$(date +%s)"
    echo "================================================================================"
    echo "[test-suite] START tier=$tier ($note)"
    echo "================================================================================"
    if "$@" 2>&1 | tee "$log_file"; then
        end_ts="$(date +%s)"
        elapsed=$((end_ts - start_ts))
        record_result "$tier" "PASS" "${elapsed}s" "$note"
    else
        end_ts="$(date +%s)"
        elapsed=$((end_ts - start_ts))
        record_result "$tier" "FAIL" "${elapsed}s" "see .tmp/test-suite/${tier}.log"
    fi
}

run_workspace_unit() {
    cargo test --workspace --lib --bins -- --test-threads="$TEST_THREADS"
}

run_workspace_integration() {
    cargo test -p anymacfs-dmg --test '*' -- --test-threads="$TEST_THREADS"
    cargo test -p anymacfs-ro --test '*' -- --test-threads="$TEST_THREADS"
    cargo test -p anymacfs --test host_integration -- --test-threads="$TEST_THREADS"
}

run_ui_unit() {
    cargo test --manifest-path ui/Cargo.toml -- --test-threads="$TEST_THREADS"
    cargo test --manifest-path ui/Cargo.toml --no-default-features -- --test-threads="$TEST_THREADS"
    if has_gtk4; then
        cargo test --manifest-path ui/Cargo.toml --bin anymacfs --features native-engine -- --test-threads="$TEST_THREADS"
    fi
}

run_ui_web() {
    if command -v uv >/dev/null 2>&1; then
        uv run python tests/webui_e2e.py
    else
        python3 tests/webui_e2e.py
    fi
}

run_cross_musl() {
    cargo check --workspace --target x86_64-unknown-linux-musl --tests
}

run_cross_windows() {
    cargo check -p anymacfs-proto -p anymacfs-dmg -p anymacfs-ro -p anymacfs --target x86_64-pc-windows-gnu --tests
    cargo check --manifest-path ui/Cargo.toml --target x86_64-pc-windows-gnu --tests
}

run_cross_wasm() {
    cargo check --manifest-path ui/Cargo.toml --lib --target wasm32-unknown-unknown --no-default-features
}

run_real_machine_e2e() {
    cargo test -p anymacfs --test real_machine_e2e -- --nocapture --test-threads=1
}

for tier in "${TIERS[@]}"; do
    case "$tier" in
        workspace-unit)
            run_tier_cmd "$tier" "Rust workspace unit tests (--lib --bins)" run_workspace_unit
            ;;
        workspace-integration)
            run_tier_cmd "$tier" "dmg + ro + host_integration suites" run_workspace_integration
            ;;
        ui-unit)
            run_tier_cmd "$tier" "UI unit + Headless functional E2E (default & thin)" run_ui_unit
            ;;
        ui-web)
            if [[ ! -s "$REPO_ROOT/ui/dist-web/index.html" ]]; then
                if [[ "$STRICT_TARGETS" == "1" ]]; then
                    record_result "$tier" "FAIL" "0s" "missing ui/dist-web/index.html (run make build-web)"
                else
                    record_result "$tier" "SKIP" "0s" "ui/dist-web not built"
                fi
            elif ! has_chrome; then
                if [[ "$STRICT_TARGETS" == "1" ]]; then
                    record_result "$tier" "FAIL" "0s" "Chrome/Chromium not installed"
                else
                    record_result "$tier" "SKIP" "0s" "Chrome/Chromium not installed"
                fi
            else
                run_tier_cmd "$tier" "Real-browser WebUI (WASM + Chrome CDP) E2E" run_ui_web
            fi
            ;;
        cross-musl)
            if has_rust_target "x86_64-unknown-linux-musl"; then
                run_tier_cmd "$tier" "Linux musl static target check" run_cross_musl
            elif [[ "$STRICT_TARGETS" == "1" ]]; then
                record_result "$tier" "FAIL" "0s" "missing rustup target x86_64-unknown-linux-musl"
            else
                record_result "$tier" "SKIP" "0s" "x86_64-unknown-linux-musl not installed"
            fi
            ;;
        cross-windows)
            if has_rust_target "x86_64-pc-windows-gnu"; then
                run_tier_cmd "$tier" "Windows WinFsp/WHPX target check" run_cross_windows
            elif [[ "$STRICT_TARGETS" == "1" ]]; then
                record_result "$tier" "FAIL" "0s" "missing rustup target x86_64-pc-windows-gnu"
            else
                record_result "$tier" "SKIP" "0s" "x86_64-pc-windows-gnu not installed"
            fi
            ;;
        cross-wasm)
            if has_rust_target "wasm32-unknown-unknown"; then
                run_tier_cmd "$tier" "WebUI wasm32 target check" run_cross_wasm
            elif [[ "$STRICT_TARGETS" == "1" ]]; then
                record_result "$tier" "FAIL" "0s" "missing rustup target wasm32-unknown-unknown"
            else
                record_result "$tier" "SKIP" "0s" "wasm32-unknown-unknown not installed"
            fi
            ;;
        real-machine-e2e)
            run_tier_cmd "$tier" "Real machine KVM + QEMU + FUSE E2E" run_real_machine_e2e
            ;;
        *)
            echo "[test-suite] ERROR: unknown tier '$tier'" >&2
            exit 2
            ;;
    esac
done

echo ""
echo "================================================================================"
echo "AnyMacFS Test Suite Summary (profile=$PROFILE)"
echo "--------------------------------------------------------------------------------"
printf "%-24s %-8s %-8s %s\n" "TIER" "STATUS" "TIME" "DETAILS"
printf "%-24s %-8s %-8s %s\n" "------------------------" "--------" "--------" "----------------------------------------"
for i in "${!RESULT_NAMES[@]}"; do
    printf "%-24s %-8s %-8s %s\n" \
        "${RESULT_NAMES[$i]}" \
        "${RESULT_STATUS[$i]}" \
        "${RESULT_ELAPSED[$i]}" \
        "${RESULT_NOTES[$i]}"
done
echo "================================================================================"

exit "$FAILED"
