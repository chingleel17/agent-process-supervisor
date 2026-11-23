//! 保存端點解析結果；連線失敗只使快取失效，不重送操作。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use agent_proc_core::protocol::HerdrTarget;

use crate::{Clock, EndpointResolver, ProbeError, Transport};

const MAX_CACHED_TARGETS: usize = 64;

#[derive(Default)]
pub struct EndpointCache(Mutex<Vec<(HerdrTarget, String)>>);

impl EndpointCache {
    /// 回傳端點以及是否命中快取；解析子程序不在鎖內執行。
    pub fn resolve(
        &self,
        target: &HerdrTarget,
        lookup: impl FnOnce() -> Result<String, ProbeError>,
    ) -> Result<(String, bool), ProbeError> {
        let mut entries = self.0.lock().map_err(|_| ProbeError::Io)?;
        if let Some((_, endpoint)) = entries.iter().find(|(key, _)| key == target) {
            return Ok((endpoint.clone(), true));
        }
        drop(entries);
        let endpoint = lookup()?;
        entries = self.0.lock().map_err(|_| ProbeError::Io)?;
        entries.retain(|(key, _)| key != target);
        if entries.len() == MAX_CACHED_TARGETS {
            entries.remove(0);
        }
        entries.push((target.clone(), endpoint.clone()));
        Ok((endpoint, false))
    }

    pub fn invalidate_endpoint(&self, endpoint: &str) {
        if let Ok(mut entries) = self.0.lock() {
            entries.retain(|(_, cached)| cached != endpoint);
        }
    }
}

pub(super) struct CachingResolver {
    pub(super) cache: Arc<EndpointCache>,
    pub(super) inner: Arc<dyn EndpointResolver>,
}

impl EndpointResolver for CachingResolver {
    fn resolve(
        &self,
        target: &HerdrTarget,
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<String, ProbeError> {
        if matches!(target, HerdrTarget::Endpoint(_)) {
            return self.inner.resolve(target, deadline, clock);
        }
        self.cache
            .resolve(target, || self.inner.resolve(target, deadline, clock))
            .map(|(endpoint, _)| endpoint)
    }
}

pub(super) struct InvalidatingTransport {
    pub(super) cache: Arc<EndpointCache>,
    pub(super) inner: Arc<dyn Transport>,
}

impl Transport for InvalidatingTransport {
    fn exchange(
        &self,
        endpoint: &str,
        request: &[u8],
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<Vec<u8>, ProbeError> {
        let result = self.inner.exchange(endpoint, request, deadline, clock);
        if matches!(result, Err(ProbeError::Io | ProbeError::NotFound)) {
            self.cache.invalidate_endpoint(endpoint);
        }
        result
    }
}
