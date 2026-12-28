#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
UI_DIR="$SCRIPT_DIR/ui"
DIST_DIR="$UI_DIR/dist"
TMP_LOGS="$(mktemp -d "${TMPDIR:-/tmp}/siltbed-desktop-check.XXXXXX")"
trap 'rm -rf "$TMP_LOGS"' EXIT

PIDS=()
NAMES=()

run_job() {
  local name="$1"
  shift
  local log="$TMP_LOGS/$name.log"
  (
    "$@"
  ) >"$log" 2>&1 &
  PIDS+=("$!")
  NAMES+=("$name")
}

wait_all() {
  local failed=0
  local i
  for i in "${!PIDS[@]}"; do
    local pid="${PIDS[$i]}"
    local name="${NAMES[$i]}"
    local log="$TMP_LOGS/$name.log"
    if wait "$pid"; then
      printf '[PASS] %s\n' "$name"
    else
      printf '[FAIL] %s\n' "$name" >&2
      cat "$log" >&2
      failed=1
    fi
  done
  PIDS=()
  NAMES=()
  return "$failed"
}

audit_source() {
  node "$UI_DIR/scripts/audit-security.mjs" source "$UI_DIR" "$SCRIPT_DIR/src-tauri/tauri.conf.json"
}

audit_dist() {
  node "$UI_DIR/scripts/audit-security.mjs" dist "$DIST_DIR"
}

echo "==> Phase 1: parallel UI checks, production build, source audit, and Rust fmt"
run_job "ui-typecheck" pnpm --dir "$UI_DIR" typecheck
run_job "ui-lint" pnpm --dir "$UI_DIR" lint
run_job "ui-test" pnpm --dir "$UI_DIR" test
run_job "ui-build" pnpm --dir "$UI_DIR" build
run_job "source-audit" audit_source
run_job "rust-fmt" cargo fmt --manifest-path "$SCRIPT_DIR/Cargo.toml" --all -- --check
wait_all

echo "==> Phase 2: parallel dist security audit and Rust clippy + test"
run_job "dist-audit" audit_dist
run_job "rust-clippy-and-test" bash -c '
  set -euo pipefail
  cargo clippy --manifest-path "$1/Cargo.toml" --workspace --all-targets -- -D warnings
  cargo test --manifest-path "$1/Cargo.toml" --workspace
' _ "$SCRIPT_DIR"
wait_all

echo "All Siltbed desktop checks passed."
