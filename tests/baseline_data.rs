use alloy::primitives::{address, Address};
use dex_aggregator::{AddressNormalizer, PoolIndex, Protocol};
use serde::Deserialize;
use std::path::Path;

const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
const DAI_USDS: Address = address!("3225737a9bbb6473cb4a45b7244aca2befdb276a");
const LITE_PSM: Address = address!("f6e72db5454dd049d0788e411b06cfaf16853042");
const LITE_PSM_WRAPPER: Address = address!("a188eec8f81263234da3622a406892f3d630f98c");
const ETHX_ETH_POOL: Address = address!("59ab5a5b5d617e478a2479b0cad80da7e2831492");
const ROCKETPOOL_DEPOSIT_POOL: Address = address!("ce15294273cfb9d9b628f4d61636623decdf4fdc");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteVectorFile {
    snapshot_block: u64,
    count: usize,
    routes: Vec<RouteVector>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteVector {
    name: String,
    token_in: Address,
    token_out: Address,
    amount_in: String,
    expected_amount_out: String,
    expected_gas: u64,
    route: JsonSwapRoute,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonSwapRoute {
    steps: Vec<JsonSwapStep>,
    min_amount_out: String,
    recipient: Address,
    deadline: String,
    split_count: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonSwapStep {
    protocol_id: u8,
    pool: Address,
    token_in: Address,
    token_out: Address,
    amount_in: String,
    extra_data: String,
}

#[test]
fn ethereum_pool_index_baseline_contains_required_special_protocol_pools() {
    let path = Path::new("tests/fixtures/pool_index_1.json");
    let pool_index = PoolIndex::load_from_ndjson(
        path.to_str().unwrap(),
        AddressNormalizer::new(WETH, Vec::new()),
    )
    .expect("pool index must parse");

    let expected = [
        (DAI_USDS, Protocol::Sky),
        (LITE_PSM, Protocol::Sky),
        (LITE_PSM_WRAPPER, Protocol::Sky),
        (ETHX_ETH_POOL, Protocol::Curve),
        (ROCKETPOOL_DEPOSIT_POOL, Protocol::RocketPool),
    ];

    for (address, protocol) in expected {
        let pool = pool_index
            .get_pool_by_address(address)
            .unwrap_or_else(|| panic!("missing required pool {address}"));
        assert_eq!(pool.protocol, protocol, "unexpected protocol for {address}");
    }
}

#[test]
fn migrated_aave_route_vector_baseline_is_contract_executable_shape() {
    let json = std::fs::read_to_string("tests/fixtures/aave_verification_routes_baseline.json")
        .expect("baseline route vectors must exist");
    let vectors: RouteVectorFile =
        serde_json::from_str(&json).expect("baseline route vectors must parse");

    assert_eq!(vectors.count, vectors.routes.len());
    assert!(vectors.snapshot_block > 0);
    assert!(
        vectors.routes.len() >= 40,
        "expected broad mainnet route coverage"
    );

    for vector in vectors.routes {
        assert!(
            !vector.name.trim().is_empty(),
            "route vector name should not be empty"
        );
        assert_ne!(
            vector.token_in, vector.token_out,
            "route should swap assets"
        );
        assert!(vector.amount_in.starts_with("0x"));
        assert!(vector.expected_amount_out.starts_with("0x"));
        assert!(vector.expected_gas > 0);
        assert!(!vector.route.steps.is_empty(), "route must have steps");
        assert!(vector.route.min_amount_out.starts_with("0x"));
        let _recipient = vector.route.recipient;
        assert!(vector.route.deadline.starts_with("0x"));
        assert!(vector.route.split_count >= 1);

        for step in vector.route.steps {
            assert!(step.protocol_id > 0, "protocol id must be non-zero");
            assert_ne!(step.pool, Address::ZERO, "pool must be set");
            assert_ne!(step.token_in, step.token_out, "step should swap assets");
            assert!(step.amount_in.starts_with("0x"));
            assert!(step.extra_data.starts_with("0x"));
        }
    }
}
