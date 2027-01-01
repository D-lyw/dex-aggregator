//! State snapshot construction for one route request.

use super::*;

impl<N, P> DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    /// 基于路径发现结果构建“按路径池子快照”，避免全量 clone
    pub(crate) fn build_state_snapshot_for_pairs(
        &self,
        state_guard: &StateSpace,
        pairs: &[(Address, Address)],
        timing: Option<&RouteTimingStats>,
    ) -> StateSpace {
        let mut pool_addrs: HashSet<Address> = HashSet::new();

        for (token_in, token_out) in pairs.iter().copied() {
            if token_in == token_out {
                continue;
            }
            // 使用 3-hop 完整路径集合，确保后续 compute_route 不缺池子
            // 拓扑结果与本实例的不可变 PoolIndex 绑定；按各自 pair 缓存，
            // 若后续引入 PoolIndex 热加载，需要在此处加入 epoch/失效逻辑。
            let paths: Arc<[SwapPath]> = self.discover_paths_arc(token_in, token_out, true, timing);
            for path in paths.iter() {
                for hop in &path.hops {
                    pool_addrs.insert(hop.pool.address);
                }
            }
        }

        let mut snapshot = StateSpace::default();
        snapshot.canonical_head = state_guard.canonical_head.clone();
        snapshot.chain_id = state_guard.chain_id;

        let mut missing = false;
        for addr in pool_addrs {
            if let Some(amm) = state_guard.state.get(&addr) {
                snapshot.state.insert(addr, amm.clone());
            } else {
                missing = true;
            }
        }

        if missing {
            // 兜底：若发现路径池子缺失，回退为全量快照，避免遗漏导致模拟失败
            return state_guard.clone();
        }

        snapshot
    }
}
