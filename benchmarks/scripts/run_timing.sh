#!/usr/bin/env bash
# Run the end-to-end route timing suite against live mainnet state.
#
# Usage:
#   MAINNET_RPC_URL=... benchmarks/scripts/run_timing.sh [warm|cold]
#
# Environment:
#   BENCH_NAME       Output directory name (default: UTC timestamp + mode)
#   BENCH_SKIP_BUILD Set to 1 to reuse target/release/generate_verification_routes
#   RUST_LOG         Log filter for console output (default: info)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

MODE="${1:-warm}"
if [[ "$MODE" != "warm" && "$MODE" != "cold" ]]; then
    echo "usage: $0 [warm|cold]" >&2
    exit 1
fi

if [[ -z "${MAINNET_RPC_URL:-}" && -f contracts/.env ]]; then
    set -a
    # shellcheck disable=SC1091
    source contracts/.env
    set +a
fi
if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
    echo "MAINNET_RPC_URL is required (environment or contracts/.env)" >&2
    exit 1
fi

if [[ "${BENCH_SKIP_BUILD:-0}" != "1" ]]; then
    cargo build --release --bin generate_verification_routes
fi

NAME="${BENCH_NAME:-$(date -u +%Y%m%dT%H%M%SZ)_${MODE}}"
OUT_DIR="$ROOT/benchmarks/results/$NAME"
mkdir -p "$OUT_DIR"

ARGS=(
    --pool-index-path tests/fixtures/pool_index_1.json
    --output "$OUT_DIR/verification_routes.json"
    --timing-report "$OUT_DIR/timing_report.json"
    --swap-bench
    --swap-quotes "$OUT_DIR/swap_quotes.json"
    --rpc-url "$MAINNET_RPC_URL"
)
if [[ "$MODE" == "warm" ]]; then
    ARGS+=(--warmup-cache)
fi

RUST_LOG="${RUST_LOG:-info}" ./target/release/generate_verification_routes "${ARGS[@]}" \
    2>&1 | tee "$OUT_DIR/run.log"

# Never persist the RPC endpoint if it appeared in transport error output.
python3 - "$OUT_DIR/run.log" <<'PY'
import os
import sys

path = sys.argv[1]
url = os.environ.get("MAINNET_RPC_URL", "")
if url:
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        content = f.read()
    with open(path, "w", encoding="utf-8") as f:
        f.write(content.replace(url, "<REDACTED_RPC_URL>"))
PY

COMMIT="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
if [[ -n "$(git status --porcelain --untracked-files=no 2>/dev/null || true)" ]]; then
    DIRTY="true"
else
    DIRTY="false"
fi
RUSTC_VERSION="$(rustc --version 2>/dev/null || echo unknown)"
TIMESTAMP="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
BLOCK="$(python3 - "$OUT_DIR/timing_report.json" <<'PY'
import json
import sys

try:
    with open(sys.argv[1], "r", encoding="utf-8") as f:
        print(json.load(f).get("snapshotBlock", 0))
except Exception:
    print(0)
PY
)"

python3 - "$OUT_DIR/meta.json" "$COMMIT" "$DIRTY" "$BLOCK" "$MODE" "$RUSTC_VERSION" "$TIMESTAMP" <<'PY'
import json
import sys

path, commit, dirty, block, mode, rustc_version, timestamp = sys.argv[1:]
data = {
    "commit": commit,
    "dirty": dirty == "true",
    "snapshotBlock": int(block),
    "mode": mode,
    "profile": "release",
    "rustc": rustc_version,
    "timestamp": timestamp,
    "command": "generate_verification_routes",
}
with open(path, "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2)
    f.write("\n")
PY

echo "benchmark result: $OUT_DIR"
echo "summarize: python3 benchmarks/scripts/summarize_timing.py $OUT_DIR/timing_report.json"
echo "compare:   python3 benchmarks/scripts/compare_timing.py <old_report.json> $OUT_DIR/timing_report.json"
