#[async_trait::async_trait]
pub trait DexAggregatorNotifier: Send + Sync {
    async fn notify(&self, title: &str, body: &str);
}

#[derive(Debug, Default)]
pub struct NoopDexAggregatorNotifier;

#[async_trait::async_trait]
impl DexAggregatorNotifier for NoopDexAggregatorNotifier {
    async fn notify(&self, _title: &str, _body: &str) {}
}
