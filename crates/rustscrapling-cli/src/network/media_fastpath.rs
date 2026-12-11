//! YouTube and media fast-path acquisition helpers.

use std::time::Duration;

use rustscrapling_fetch::DecodedContent;
use rustscrapling_http::HttpClient;
use serde_json::Value;

use super::options::{error, over_budget, transport_options};
use super::RequestOptions;

pub(super) fn fetch_youtube_media_fast_path(
    target: &str,
    options: &RequestOptions,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    let client = HttpClient::new(transport_options(options)).map_err(|err| {
        error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| error("transport", &e.to_string(), "Check Tokio runtime"))?;
    let langs: Vec<String> = options
        .accept_language
        .as_deref()
        .unwrap_or_default()
        .split([',', ';'])
        .map(|p| p.split('=').next().unwrap_or(p).trim())
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_owned)
        .collect();
    let (doc, page) = runtime
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(options.timeout),
                crate::sources_media::fetch_youtube_document(
                    &client,
                    target,
                    &langs,
                    false,
                    None,
                    options.query.as_deref(),
                ),
            )
            .await
        })
        .map_err(|_| over_budget(options))??;
    let decoded = DecodedContent {
        source: page.markdown.clone(),
        extracted: Some(page),
        binary: None,
        warnings: Vec::new(),
    };
    Ok((doc, decoded, Vec::new()))
}

pub(super) fn upgrade_media_http_response(
    response: &rustscrapling_http::HttpResponse,
    options: &RequestOptions,
) -> Result<(Value, DecodedContent, Vec<u8>), String> {
    let client = HttpClient::new(transport_options(options)).map_err(|err| {
        error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| error("transport", &e.to_string(), "Check Tokio runtime"))?;
    let langs: Vec<String> = options
        .accept_language
        .as_deref()
        .unwrap_or_default()
        .split([',', ';'])
        .map(|p| p.split('=').next().unwrap_or(p).trim())
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_owned)
        .collect();
    let (doc, page) = runtime
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(options.timeout),
                crate::sources_media::extract_media_from_response(
                    &client,
                    response,
                    None,
                    &langs,
                    options.query.as_deref(),
                ),
            )
            .await
        })
        .map_err(|_| over_budget(options))??;
    let decoded = DecodedContent {
        source: page.markdown.clone(),
        extracted: Some(page),
        binary: None,
        warnings: Vec::new(),
    };
    Ok((doc, decoded, response.body.clone()))
}
