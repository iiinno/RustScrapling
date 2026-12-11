//! Daemon compatibility checks and typed daemon request forwarding.

use rustscrapling_daemon::{
    DaemonClient, FetchRequest as DaemonFetchRequest, FetchResult as DaemonFetchResult,
    FetchTier as DaemonTier,
};

use crate::daemon;

use super::RequestOptions;

/// Do not silently ignore transport/profile options that the daemon cannot
/// represent in its typed request. In those cases use the direct acquisition
/// path, preserving the request's documented semantics.
pub(crate) fn daemon_compatible(options: &RequestOptions) -> bool {
    !options.direct
        && options.proxy.is_none()
        && options.impersonate.is_none()
        && options.retries == 2
        && options.timeout == 30
        && !options.http3
        && !options.no_redirects
        && options.ca_bundle.is_none()
        && options.chrome_path.is_none()
        && options.obscura_path.is_none()
        && options.cdp_url.is_none()
        && options.data.is_none()
        // The daemon owns its browser, so per-command script or wait overrides
        // cannot travel in its typed request: use the direct path instead.
        && options.init_script.is_none()
        && !options.network_idle
        && options.wait.is_none()
        && options.wait_selector.is_none()
        && !options.unfold
        && !options.chrome_no_sandbox
        && options.timezone.is_none()
        && options.locale.is_none()
        && options.accept_language.is_none()
        && options.geoip_db.is_none()
        && !options.no_distill
        && options.distill_dir.is_none()
        && std::env::var_os(rustscrapling_fetch::DISTILL_DIR_ENV).is_none()
        && !options.no_adapter
        && options.adapter_dir.is_none()
        && std::env::var_os(rustscrapling_fetch::ADAPTER_DIR_ENV).is_none()
        && options.persona.is_none()
        && !options.llms_txt
        && !options.archive_fallback
        && !options.warmup
        && !options.mirror
        && !options.no_mirror
        && options.mirror_config.is_none()
        && std::env::var_os(rustscrapling_fetch::MIRROR_CONFIG_ENV).is_none()
        && options.vault_profile.is_none()
}

pub(super) async fn request_via_daemon(
    url: &str,
    options: &RequestOptions,
    tier: DaemonTier,
    limitbreak: Option<&rustscrapling_fetch::LimitBreakRuntime>,
) -> Result<Option<DaemonFetchResult>, String> {
    if !daemon_compatible(options) {
        return Ok(None);
    }
    let state = daemon::state_file();
    let Some(client) = DaemonClient::discover(&state)
        .await
        .map_err(|e| daemon::typed_error(&e))?
    else {
        return Ok(None);
    };
    let status = client.status().await.map_err(|e| daemon::typed_error(&e))?;
    // A daemon started without RUSTSCRAPLING_PUBLIC_ONLY would fetch what
    // this process must refuse; the request is fetched here instead (D-042).
    if crate::policy::public_only() && !status.public_only {
        return Ok(None);
    }
    // Never silently mix a LimitBreak-enabled daemon with a disabled CLI call,
    // or serve a different LimitBreak profile than the caller requested (D-060).
    let expected_lb = crate::limitbreak::daemon_info(limitbreak);
    if status.limitbreak != expected_lb {
        return Ok(None);
    }
    let mut request = DaemonFetchRequest::get(url);
    request.tier = tier;
    client
        .fetch(request)
        .await
        .map(Some)
        .map_err(|e| daemon::typed_error(&e))
}
