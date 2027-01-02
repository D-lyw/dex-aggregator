set dotenv-load := true

pool_index := "tests/fixtures/pool_index_1.json"
routes := "tests/fixtures/verification_routes.json"

fmt:
    cargo fmt --all

check:
    cargo check --all-targets

test:
    cargo test --all-targets

verify-eth-routes:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${MAINNET_RPC_URL:-}" && -f .env ]]; then
        set -a
        source .env
        set +a
    fi
    if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
        echo "MAINNET_RPC_URL is required (environment or repo-root .env)"
        exit 1
    fi
    RUST_LOG=info cargo run --bin verify_ethereum_routes -- --pool-index-path {{pool_index}} --rpc-url "$MAINNET_RPC_URL"

generate-verification-routes:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${MAINNET_RPC_URL:-}" && -f .env ]]; then
        set -a
        source .env
        set +a
    fi
    if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
        echo "MAINNET_RPC_URL is required (environment or repo-root .env)"
        exit 1
    fi
    RUST_LOG=info cargo run --bin generate_verification_routes -- --pool-index-path {{pool_index}} --output {{routes}} --rpc-url "$MAINNET_RPC_URL"

# PropAMM-only route vectors with Titan pending-block stateOverride exported
# (run `ROUTES_JSON_PATH=<output> just fork-verify-routes` to replay with stateDiff)
propamm-routes output="benchmarks/results/propamm_verification_routes.json":
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${MAINNET_RPC_URL:-}" && -f .env ]]; then
        set -a
        source .env
        set +a
    fi
    if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
        echo "MAINNET_RPC_URL is required (environment or repo-root .env)"
        exit 1
    fi
    RUST_LOG=info cargo run --bin generate_propamm_verification_routes -- --pool-index-path {{pool_index}} --output "{{output}}" --rpc-url "$MAINNET_RPC_URL"

# Router execution check of generated SwapRoute vectors (direct eth_call + state override)
fork-verify-routes:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${MAINNET_RPC_URL:-}" && -f .env ]]; then
        set -a
        source .env
        set +a
    fi
    if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
        echo "MAINNET_RPC_URL is required (environment or repo-root .env)"
        exit 1
    fi
    cargo test --test fork_route_execution -- --nocapture

full-route-validation: fmt check test verify-eth-routes generate-verification-routes fork-verify-routes

# End-to-end route timing benchmark (requires MAINNET_RPC_URL; default warm cache)
bench-routes mode="warm":
    benchmarks/scripts/run_timing.sh {{mode}}
