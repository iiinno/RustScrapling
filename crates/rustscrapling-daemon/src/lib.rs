//! Authenticated localhost daemon for shared RustScrapling fetching.
//!
//! Daemon-owned fetch coordination works with any [`FetchBackend`]. Enable
//! `fetch-integration` to bind the real `rustscrapling_fetch::Fetcher` once
//! its HTTP dependency is available on the integration branch.

mod persistence;
pub mod pool;
mod protocol;
mod service;

pub use persistence::learned_routes;
pub use pool::{
    parse_proc_statm_rss_bytes, sample_process_rss_bytes, sample_process_rss_mib,
    BackendRssWeights, PoolError, PoolKey, RssSampler, SlotFactory, SpawnFuture, WarmBrowserPool,
    WarmPoolConfig, WarmSlot, WarmSlotGuard, DEFAULT_CHROME_RSS_WEIGHT_MIB,
    DEFAULT_FALLBACK_RSS_WEIGHT_MIB, DEFAULT_LIGHTPANDA_RSS_WEIGHT_MIB,
    DEFAULT_OBSCURA_RSS_WEIGHT_MIB,
};
pub use protocol::{
    decode_ipc_frame, encode_ipc_frame_into, AuthMetadata, DaemonError, DaemonRequest,
    DaemonResponse, FetchRequest, FetchResult, FetchTier, LimitBreakInfo, NetworkRecord, Status,
    WarmPoolStatus,
};
pub use service::{
    reclaim_stale_state, sweep_stale_profiles, DaemonClient, DaemonConfig, DaemonServer,
    FetchBackend, FetchFuture, ToolFuture, ToolHost,
};

#[cfg(feature = "fetch-integration")]
mod integration;

#[cfg(feature = "fetch-integration")]
pub use integration::FetcherBackend;

#[cfg(feature = "fetch-integration")]
impl DaemonServer {
    /// Construct a daemon using the real HTTP/browser acquisition policy.
    pub async fn start_with_fetcher(
        config: DaemonConfig,
        fetcher: rustscrapling_fetch::Fetcher,
    ) -> Result<Self, DaemonError> {
        Self::start(config, std::sync::Arc::new(FetcherBackend(fetcher))).await
    }

    /// [`Self::start_with_fetcher`] plus a hosted MCP tool executor.
    pub async fn start_with_fetcher_and_tools(
        config: DaemonConfig,
        fetcher: rustscrapling_fetch::Fetcher,
        tools: std::sync::Arc<dyn ToolHost>,
    ) -> Result<Self, DaemonError> {
        Self::start_with_tools(
            config,
            std::sync::Arc::new(FetcherBackend(fetcher)),
            Some(tools),
        )
        .await
    }
}
