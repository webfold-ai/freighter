#![expect(clippy::result_large_err, reason="axum routes can return a Response in an Err")]

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, MatchedPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use freighter_api_types::index::request::ListQuery;
use freighter_api_types::index::response::ListAll;
use freighter_api_types::index::IndexProvider;
use freighter_api_types::storage::StorageProvider;
use freighter_auth::AuthProvider;
use metrics::{counter, histogram};
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio::try_join;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::classify::StatusInRangeAsFailures;
use tower_http::trace::{DefaultOnFailure, TraceLayer};

pub mod index;

pub mod api;

pub mod downloads;

#[cfg(feature = "oci")]
pub mod oci;

/// The OCI Distribution surface. **Default OFF**: nothing is mounted unless `enabled: true` and the binary has the `oci` feature.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OciConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Directory for the OCI metadata (RocksDB), staged uploads and blobs: local disk, an interim exception to "durable state is iotaDB".
    #[serde(default)]
    pub data_dir: Option<std::path::PathBuf>,
    /// Optional: the proxy cache configuration file (see `freighter-oci-proxy`). Needs `enabled: true`.
    #[serde(default)]
    pub proxy_file: Option<std::path::PathBuf>,
    /// Optional: the admission policy file (an allow-list of repositories and manifest digests that may be pulled). Needs `enabled: true`.
    #[serde(default)]
    pub admission_file: Option<std::path::PathBuf>,
}

#[derive(Clone, Deserialize)]
pub struct ServiceConfig {
    pub address: SocketAddr,
    pub download_endpoint: String,
    pub api_endpoint: String,
    pub metrics_address: SocketAddr,
    #[serde(default = "default_true")]
    pub allow_registration: bool,

    /// Use auth for all requests to the registry, including config and index.
    /// Currently requires `-Z registry-auth` nightly feature.
    #[serde(default = "default_true")]
    pub auth_required: bool,

    /// Maximum limit for the size of published crates.
    /// This includes both the metadata and the crate tarball.
    #[serde(default = "default_crate_size_limit")]
    pub crate_size_limit: usize,

    /// See [`OciConfig`].
    #[serde(default)]
    pub oci: OciConfig,
}

impl ServiceConfig {
    pub fn sanitize(&mut self) {
        if !self.api_endpoint.contains("://") {
            self.api_endpoint = format!("https://{}", self.api_endpoint);
        }
        if !self.download_endpoint.contains("://") {
            self.download_endpoint = format!("https://{}", self.download_endpoint);
        }
    }
}

pub struct ServiceState {
    pub config: ServiceConfig,
    pub index: Box<dyn IndexProvider + Send + Sync + 'static>,
    pub storage: Box<dyn StorageProvider + Send + Sync + 'static>,
    pub auth: Box<dyn AuthProvider + Send + Sync + 'static>,
}

impl ServiceState {
    #[must_use]
    pub fn new(
        mut config: ServiceConfig,
        index: Box<dyn IndexProvider + Send + Sync + 'static>,
        storage: Box<dyn StorageProvider + Send + Sync + 'static>,
        auth: Box<dyn AuthProvider + Send + Sync + 'static>,
    ) -> Self {
        config.sanitize();
        Self {
            config,
            index,
            storage,
            auth,
        }
    }
}

pub fn router(
    config: ServiceConfig,
    index_client: Box<dyn IndexProvider + Send + Sync + 'static>,
    storage_client: Box<dyn StorageProvider + Send + Sync + 'static>,
    auth_client: Box<dyn AuthProvider + Send + Sync + 'static>,
) -> Router {
    router_with(config, index_client, storage_client, auth_client, |_| Router::new())
}

/// [`router`] plus extra routes built from the shared service state (the OCI surface uses it; the Cargo-only server passes none).
pub fn router_with<F>(
    config: ServiceConfig,
    index_client: Box<dyn IndexProvider + Send + Sync + 'static>,
    storage_client: Box<dyn StorageProvider + Send + Sync + 'static>,
    auth_client: Box<dyn AuthProvider + Send + Sync + 'static>,
    extra: F,
) -> Router
where
    F: FnOnce(Arc<ServiceState>) -> Router,
{
    let crate_size_limit = config.crate_size_limit;
    let state = Arc::new(ServiceState::new(
        config,
        index_client,
        storage_client,
        auth_client,
    ));

    let extra_routes = extra(state.clone());

    Router::new()
        .nest("/downloads", downloads::downloads_router())
        .nest("/index", index::index_router())
        .nest(
            "/api/v1/crates",
            api::api_router().layer(DefaultBodyLimit::max(crate_size_limit)),
        )
        .route("/me", get(register))
        .route("/all", get(list))
        .route("/healthcheck", get(healthcheck))
        .route("/", get(root_page))
        .with_state(state)
        .merge(extra_routes)
        .fallback(handle_global_fallback)
        .layer(CatchPanicLayer::custom(|_| {
            counter!("freighter_panics_total").increment(1);

            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }))
        .layer(
            TraceLayer::new(StatusInRangeAsFailures::new(400..=599).into_make_classifier())
                .make_span_with(|request: &Request<Body>| {
                    let method = request.method();
                    let uri = request.uri();

                    tracing::info_span!("http-request", ?method, ?uri)
                })
                .on_failure(DefaultOnFailure::new()),
        )
        .layer(from_fn(x_powered_by))
        .layer(from_fn(metrics_layer))
}

async fn metrics_layer(request: Request<Body>, next: Next) -> Response {
    let timer = Instant::now();

    let path = match request.extensions().get::<MatchedPath>() {
        Some(path) => path.as_str().to_string(),
        None => String::default(),
    };

    let response = next.run(request).await;

    let elapsed = timer.elapsed();

    let code = response.status().as_u16().to_string();

    histogram!("freighter_request_duration_seconds", "code" => code, "endpoint" => path)
        .record(elapsed);

    response
}

async fn x_powered_by(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert("x-powered-by", HeaderValue::from_static(concat!("freighter/", env!("CARGO_PKG_VERSION"))));
    response.headers_mut().insert(header::SERVER, HeaderValue::from_static("axum/0.8"));
    response
}

pub async fn root_page(State(state): State<Arc<ServiceState>>) -> String {
    format!(
        "The registry URL for cargo is \"sparse+https://{api}/index\".

This is root of the Freighter server. There's nothing here.
The API endpoint is at {api}.
The download endpoint is at {download}.
Auth is always required: {auth}",
        api = state.config.api_endpoint,
        download = state.config.download_endpoint,
        auth = state.config.auth_required,
    )
}

pub async fn register(State(state): State<Arc<ServiceState>>) -> Html<&'static str> {
    let page = if let Err(why) = state.auth.register_supported() {
        why
    } else {
        include_str!("../static/register.html")
    };
    Html(page)
}

async fn list(
    headers: HeaderMap,
    State(state): State<Arc<ServiceState>>,
    Query(query): Query<ListQuery>,
) -> axum::response::Result<Json<ListAll>> {
    if state.config.auth_required {
        let token = state.auth.token_from_headers(&headers)?.ok_or(StatusCode::UNAUTHORIZED)?;
        state.auth.auth_view_full_index(token).await?;
    }

    let search_results = state.index.list(&query).await?;

    Ok(Json(search_results))
}

async fn healthcheck(State(state): State<Arc<ServiceState>>) -> axum::response::Result<String> {
    let check_time = Duration::from_secs(4);
    let label = |label, res: Result<Result<(), anyhow::Error>, _>| match res {
        // healthcheck is unauthenticated and shouldn't leak internals via errors
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            for e in e.chain() {
                tracing::error!("{label} healthcheck: {e}");
            }
            Err(format!("{label} failed"))
        },
        Err(_) => {
            tracing::warn!("{label} healthcheck timed out after {check_time:?}");
            Err(format!("{label} timed out"))
        },
    };

    try_join! {
        async { label("auth", timeout(check_time, state.auth.healthcheck()).await) },
        async { label("index", timeout(check_time, state.index.healthcheck()).await) },
        async { label("storage", timeout(check_time, state.storage.healthcheck()).await) },
    }
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok("OK".into())
}

pub async fn handle_global_fallback() -> (StatusCode, &'static str) {
    (
        StatusCode::NOT_FOUND,
        "Freighter: There is no such URL at the root of the server",
    )
}

#[inline(always)]
const fn default_true() -> bool {
    true
}

#[inline(always)]
const fn default_crate_size_limit() -> usize {
    16 * 1024 * 1024
}

/// The checks `freighter` makes at startup when the OCI surface is configured. Returns the reason to refuse, or `Ok` (always `Ok` while the surface is off).
///
/// `auth_accepts_any_header` is true for a backend that accepts any `Authorization` header (the `yes` backend): `auth_required` must not be satisfiable by it.
///
/// # Errors
/// A named reason when `service.oci.enabled` is true but the build, the authentication configuration or the data directory cannot support it.
pub fn check_oci_startup(
    oci: &OciConfig,
    auth_required: bool,
    oci_compiled_in: bool,
    auth_accepts_any_header: bool,
) -> Result<(), &'static str> {
    if !oci.enabled {
        if oci.proxy_file.is_some() || oci.admission_file.is_some() {
            return Err("service.oci.proxy_file and service.oci.admission_file need service.oci.enabled: a policy that is not enforced is refused, not ignored");
        }
        return Ok(());
    }
    if !oci_compiled_in {
        return Err("service.oci.enabled is true but this binary was built without the `oci` feature");
    }
    if !auth_required {
        return Err("service.oci.enabled requires service.auth_required: the OCI surface is never served unauthenticated");
    }
    if auth_accepts_any_header {
        return Err("service.oci.enabled is refused with the `yes` authentication backend: it accepts any Authorization header, so auth_required would protect nothing");
    }
    if oci.data_dir.is_none() {
        return Err("service.oci.data_dir is required when service.oci.enabled is true");
    }
    Ok(())
}

#[cfg(test)]
mod oci_startup_tests {
    use super::*;

    fn on() -> OciConfig {
        OciConfig { enabled: true, data_dir: Some("/var/lib/x/oci".into()), ..OciConfig::default() }
    }

    #[test]
    fn off_is_always_fine() {
        assert_eq!(check_oci_startup(&OciConfig::default(), false, false, true), Ok(()));
    }

    #[test]
    fn on_needs_the_feature_authentication_a_real_backend_and_a_directory() {
        assert_eq!(check_oci_startup(&on(), true, true, false), Ok(()));
        assert!(check_oci_startup(&on(), true, false, false).unwrap_err().contains("without the `oci` feature"));
        assert!(check_oci_startup(&on(), false, true, false).unwrap_err().contains("auth_required"));
        assert!(check_oci_startup(&on(), true, true, true).unwrap_err().contains("`yes` authentication backend"));
        let no_dir = OciConfig { enabled: true, data_dir: None, ..OciConfig::default() };
        assert!(check_oci_startup(&no_dir, true, true, false).unwrap_err().contains("data_dir"));
    }

    #[test]
    fn a_policy_file_without_the_surface_is_refused_not_ignored() {
        for cfg in [
            OciConfig { proxy_file: Some("/etc/p.yaml".into()), ..OciConfig::default() },
            OciConfig { admission_file: Some("/etc/a.yaml".into()), ..OciConfig::default() },
        ] {
            assert!(check_oci_startup(&cfg, true, true, false).unwrap_err().contains("need service.oci.enabled"));
        }
        let with_files = OciConfig { proxy_file: Some("/etc/p.yaml".into()), admission_file: Some("/etc/a.yaml".into()), ..on() };
        assert_eq!(check_oci_startup(&with_files, true, true, false), Ok(()));
    }
}
