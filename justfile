set dotenv-load := true

pool_index := "test-data/pool_index_1.json"
routes := "test-data/verification_routes.json"
contracts_env := "contracts/.env"

fmt:
    cargo fmt --all

check:
    cargo check --all-targets

test:
    cargo test --all-targets

verify-eth-routes:
    #!/usr/bin/env bash
    set -euo pipefail
    source {{contracts_env}}
    if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
        echo "MAINNET_RPC_URL is required in {{contracts_env}}"
        exit 1
    fi
    RUST_LOG=info cargo run --bin verify_ethereum_routes -- --pool-index-path {{pool_index}} --rpc-url "$MAINNET_RPC_URL"

generate-verification-routes:
    #!/usr/bin/env bash
    set -euo pipefail
    source {{contracts_env}}
    if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
        echo "MAINNET_RPC_URL is required in {{contracts_env}}"
        exit 1
    fi
    RUST_LOG=info cargo run --bin generate_verification_routes -- --pool-index-path {{pool_index}} --output {{routes}} --rpc-url "$MAINNET_RPC_URL"

forge-verify-routes:
    #!/usr/bin/env bash
    set -euo pipefail
    cd contracts
    if [[ ! -f .env ]]; then
        echo "contracts/.env is required. Copy contracts/.env.example and set MAINNET_RPC_URL."
        exit 1
    fi
    source .env
    if [[ -z "${MAINNET_RPC_URL:-}" ]]; then
        echo "MAINNET_RPC_URL is required in contracts/.env"
        exit 1
    fi
    forge test --match-contract DexRouterRouteVectorForkTest -vvv

full-route-validation: fmt check test verify-eth-routes generate-verification-routes forge-verify-routes

# End-to-end route timing benchmark (requires MAINNET_RPC_URL; default warm cache)
bench-routes mode="warm":
    benchmarks/scripts/run_timing.sh {{mode}}
