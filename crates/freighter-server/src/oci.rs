//! The OCI Distribution surface (`/v2`), mounted beside the Cargo API.
//!
//! **Default OFF.** It exists only when the crate feature `oci` is compiled in AND `service.oci.enabled` is true in the configuration;
//! a binary built without the feature that is configured with `enabled: true` refuses to start (see `freighter`'s `main.rs`).
//!
//! What is mounted: the `/v2` routes of the lifted summ handlers (`summ_server::app::v2_routes`) and nothing else: no discovery API, no
//! web UI, no purge or sweeper tasks (see UPSTREAM.md). Every request needs a credential, checked here with the same
//! [`AuthProvider`] the Cargo API uses, through the resource-based `authorize` method (repository = resource, HTTP method = verb); the lifted handlers run
//! with their own authentication disabled behind this layer. WHAT THAT MEANS depends on the backend: with the filesystem backend a pull, list, catalog or
//! mount source needs only ANY valid credential, so there is NO per-repository read isolation (repositories cannot be private), every registered user can push
//! to NEW repository names (the first push registers the owner), and a mount without a valid `from` lets a push credential for any repository pull any blob
//! whose digest it knows into its own. Push and delete are per repository (owner). This surface is not multi-tenant.
//!
//! Storage is summ's own `BlobStore` on a directory of the host's disk and the metadata engine is RocksDB in a sibling directory:
//! both are CT-local and are recorded interim exceptions to "durable state is iotaDB" (docs/REGISTRY-PLAN.md).

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use freighter_auth::{AuthError, Refusal, Resource, Verb};
use summ_server::app::{route, v2_routes, AppState, Endpoint};
use summ_server::backend::{Backend, Engine};
use summ_server::config::ServerConfig;
use summ_server::seam::Registry;

use crate::ServiceState;

/// Open the registry (RocksDB metadata, blobs and staged uploads) under `data_dir`.
///
/// # Errors
/// A message if the directory cannot be created or the stores cannot be opened.
pub fn open_registry(data_dir: &Path) -> Result<Arc<dyn Registry>, String> {
    open_registry_with(data_dir, summ_registry::RegistryOptions::default())
}

fn open_registry_with(data_dir: &Path, options: summ_registry::RegistryOptions) -> Result<Arc<dyn Registry>, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("creating {}: {e}", data_dir.display()))?;
    let backend = Backend::open(data_dir, Engine::Rocks, options)?;
    Ok(Arc::new(backend))
}

/// The registry options `service.oci` asks for: today only the model-artefact witness policy, whose key is read from the file the
/// configuration names (never from the configuration itself).
fn registry_options(oci: &crate::OciConfig) -> Result<summ_registry::RegistryOptions, String> {
    let model_signing = match &oci.model_signing_key_file {
        None => None,
        Some(path) => Some(summ_registry::model_signing::ModelSigning::from_key_file(path).map_err(|e| e.to_string())?),
    };
    Ok(summ_registry::RegistryOptions { model_signing, ..summ_registry::RegistryOptions::default() })
}

/// [`open_registry`] with the blob bytes where `oci.blob_backend` says: the local disk (the default) or iotaDB's blob face. The metadata engine is on the
/// local disk either way. Uploads of the `iotadb` backend are staged under `<data_dir>/blob-staging`.
///
/// # Errors
/// A message naming the problem (an address that is not https or loopback, a key file that is not an owner-only regular file, a directory that cannot
/// be created); no request is made to the blob face, so the registry starts whether or not the face is up.
pub fn open_registry_for(oci: &crate::OciConfig, data_dir: &Path) -> Result<Arc<dyn Registry>, String> {
    let options = registry_options(oci)?;
    match oci.blob_backend {
        crate::BlobBackendKind::Fs => open_registry_with(data_dir, options),
        crate::BlobBackendKind::Iotadb => {
            let url = oci.iotadb_blob_url.clone().ok_or("service.oci.iotadb_blob_url is required with blob_backend: iotadb")?;
            let key_file = oci.iotadb_blob_key_file.clone().ok_or("service.oci.iotadb_blob_key_file is required with blob_backend: iotadb")?;
            std::fs::create_dir_all(data_dir).map_err(|e| format!("creating {}: {e}", data_dir.display()))?;
            let blobs = freighter_oci_iotadb_blobs::IotaDbBlobBackend::open(&freighter_oci_iotadb_blobs::IotaDbBlobConfig {
                url,
                key_file,
                staging_dir: data_dir.join("blob-staging"),
            })?;
            open_registry_over_with(data_dir, Arc::new(blobs), options)
        }
    }
}

/// The registry (RocksDB metadata under `data_dir`) over a blob backend the caller built.
///
/// # Errors
/// A message if the directory cannot be created or the stores cannot be opened.
pub fn open_registry_over(data_dir: &Path, blobs: Arc<dyn summ_storage::BlobBackend>) -> Result<Arc<dyn Registry>, String> {
    open_registry_over_with(data_dir, blobs, summ_registry::RegistryOptions::default())
}

fn open_registry_over_with(data_dir: &Path, blobs: Arc<dyn summ_storage::BlobBackend>, options: summ_registry::RegistryOptions) -> Result<Arc<dyn Registry>, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("creating {}: {e}", data_dir.display()))?;
    let backend = Backend::open_with_blobs(data_dir, Engine::Rocks, options, blobs)?;
    Ok(Arc::new(backend))
}

/// A second registry for the proxy cache (`freighter-oci-proxy`): a cached manifest is stored BEFORE the blobs it names (they are fetched when a client
/// asks for them), so manifest reference validation is off here and only here. Lives in its own directory, beside the main registry.
///
/// # Errors
/// A message if the directory cannot be created or the stores cannot be opened.
pub fn open_cache_registry(data_dir: &Path) -> Result<Arc<dyn Registry>, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("creating {}: {e}", data_dir.display()))?;
    let options = summ_registry::RegistryOptions { validate_references: false, ..summ_registry::RegistryOptions::default() };
    Ok(Arc::new(Backend::open(data_dir, Engine::Rocks, options)?))
}

/// The `/v2` routes of `registry`, behind authentication and authorization by `state.auth`.
pub fn from_parts(registry: Arc<dyn Registry>, state: Arc<ServiceState>) -> Router {
    let app = AppState::new(registry, ServerConfig::default());
    v2_routes(app).layer(from_fn_with_state(state, authorize))
}

/// What a request needs: a repository (or the catalog) and a verb.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// `/v2/` and `/v2/_catalog`, and any path that is not a known endpoint (a valid credential is still required).
    Catalog,
    /// A repository by name.
    Repository(String),
}

/// Map an HTTP method and path to what must be authorized. Anything unrecognised needs a valid credential only.
#[must_use]
pub fn classify(method: &Method, path: &str) -> (Target, Verb) {
    let read = matches!(*method, Method::GET | Method::HEAD);
    let verb_for = |name: &str| {
        let verb = if read {
            Verb::Pull
        } else if *method == Method::DELETE {
            Verb::Delete
        } else {
            Verb::Push
        };
        (Target::Repository(name.to_owned()), verb)
    };
    match route(path) {
        Ok(Endpoint::Base | Endpoint::Catalog) | Err(_) => (Target::Catalog, Verb::List),
        Ok(Endpoint::TagList { name } | Endpoint::Referrers { name, .. }) => (Target::Repository(name), Verb::Pull),
        Ok(Endpoint::Manifest { name, .. } | Endpoint::Blob { name, .. } | Endpoint::Uploads { name } | Endpoint::Upload { name, .. }) => {
            verb_for(&name)
        }
    }
}

/// The repository named by `from=` on a cross-repository blob mount (`POST .../blobs/uploads/?mount=<digest>&from=<repo>`).
#[must_use]
pub fn mount_source(method: &Method, query: Option<&str>) -> Option<String> {
    if *method != Method::POST {
        return None;
    }
    let q = query?;
    q.split('&').find_map(|kv| kv.strip_prefix("from=")).map(percent_decode)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The credential of a request: the password of `Basic` (what docker, containerd, skopeo and crane send), a `Bearer` token, or a bare token
/// as Cargo sends it. `Ok(None)` when there is no `Authorization` header; `Err` when it is not text or not decodable.
fn credential(request: &Request) -> Result<Option<String>, ()> {
    let Some(value) = request.headers().get(header::AUTHORIZATION) else {
        return Ok(None);
    };
    parse_credential(value.to_str().map_err(|_| ())?).map(Some)
}

/// Parse an `Authorization` value. The scheme is matched case-insensitively (RFC 7235): `Basic` (the password is the credential), `Bearer`, or no scheme (a bare token).
fn parse_credential(value: &str) -> Result<String, ()> {
    let value = value.trim();
    let (scheme, rest) = value.split_once(' ').map_or(("", value), |(s, r)| (s, r.trim()));
    if scheme.eq_ignore_ascii_case("basic") {
        let decoded = STANDARD.decode(rest).map_err(|_| ())?;
        let text = String::from_utf8(decoded).map_err(|_| ())?;
        let (_user, password) = text.split_once(':').ok_or(())?;
        return Ok(password.to_owned());
    }
    if scheme.eq_ignore_ascii_case("bearer") {
        return Ok(rest.to_owned());
    }
    Ok(value.to_owned())
}

fn oci_error(status: StatusCode, code: &str, message: &str, challenge: bool) -> Response {
    let body = format!(r#"{{"errors":[{{"code":"{code}","message":"{message}"}}]}}"#);
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("docker-distribution-api-version", HeaderValue::from_static("registry/2.0"));
    if challenge {
        headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static(r#"Basic realm="freighter""#));
    }
    response
}

fn denied(error: &AuthError) -> Response {
    match error {
        AuthError::Unauthorized | AuthError::InvalidCredentials => {
            oci_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "authentication required", true)
        }
        AuthError::TokenRefused(refusal) => oci_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            &format!("token refused: {}", refusal.name()),
            true,
        ),
        AuthError::InsufficientScope(scope) => oci_error(StatusCode::FORBIDDEN, "DENIED", &format!("insufficient scope: {scope}"), false),
        AuthError::Forbidden | AuthError::CrateNotFound => oci_error(StatusCode::FORBIDDEN, "DENIED", "requested access to the resource is denied", false),
        AuthError::Unimplemented => oci_error(StatusCode::NOT_IMPLEMENTED, "UNSUPPORTED", "this authentication backend does not support registry access", false),
        AuthError::ServiceError(_) => oci_error(StatusCode::INTERNAL_SERVER_ERROR, "UNKNOWN", "internal error", false),
    }
}

async fn check(state: &ServiceState, token: &str, target: &Target, verb: Verb) -> Result<(), Response> {
    let resource = match target {
        Target::Catalog => Resource::Catalog,
        Target::Repository(name) => Resource::Repository(name),
    };
    state.auth.authorize(token, resource, verb).await.map_err(|e| denied(&e))
}

async fn authorize(State(state): State<Arc<ServiceState>>, request: Request, next: Next) -> Response {
    let token = match credential(&request) {
        Ok(Some(token)) => token,
        Ok(None) => return denied(&AuthError::TokenRefused(Refusal::Absent)),
        Err(()) => return oci_error(StatusCode::BAD_REQUEST, "UNAUTHORIZED", "malformed credential", false),
    };
    let (target, verb) = classify(request.method(), request.uri().path());
    if let Err(response) = check(&state, &token, &target, verb).await {
        return response;
    }
    if let Some(from) = mount_source(request.method(), request.uri().query()) {
        if let Err(response) = check(&state, &token, &Target::Repository(from), Verb::Pull).await {
            return response;
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> Target {
        Target::Repository(name.to_owned())
    }

    #[test]
    fn methods_map_to_verbs() {
        assert_eq!(classify(&Method::GET, "/v2/a/b/manifests/latest"), (repo("a/b"), Verb::Pull));
        assert_eq!(classify(&Method::HEAD, "/v2/a/blobs/sha256:00"), (repo("a"), Verb::Pull));
        assert_eq!(classify(&Method::PUT, "/v2/a/manifests/latest"), (repo("a"), Verb::Push));
        assert_eq!(classify(&Method::POST, "/v2/a/blobs/uploads/"), (repo("a"), Verb::Push));
        assert_eq!(classify(&Method::PATCH, "/v2/a/blobs/uploads/abc"), (repo("a"), Verb::Push));
        assert_eq!(classify(&Method::DELETE, "/v2/a/manifests/sha256:00"), (repo("a"), Verb::Delete));
        assert_eq!(classify(&Method::DELETE, "/v2/a/blobs/sha256:00"), (repo("a"), Verb::Delete));
        assert_eq!(classify(&Method::GET, "/v2/a/tags/list"), (repo("a"), Verb::Pull));
        assert_eq!(classify(&Method::GET, "/v2/"), (Target::Catalog, Verb::List));
        assert_eq!(classify(&Method::GET, "/v2/_catalog"), (Target::Catalog, Verb::List));
        assert_eq!(classify(&Method::GET, "/v2/not/an/endpoint"), (Target::Catalog, Verb::List));
    }

    #[test]
    fn the_authorization_scheme_is_case_insensitive() {
        let basic = STANDARD.encode("ci:secret-token");
        for scheme in ["Basic", "basic", "BASIC", "bAsIc"] {
            assert_eq!(parse_credential(&format!("{scheme} {basic}")), Ok("secret-token".to_owned()), "{scheme}");
        }
        for scheme in ["Bearer", "bearer", "BEARER"] {
            assert_eq!(parse_credential(&format!("{scheme} secret-token")), Ok("secret-token".to_owned()), "{scheme}");
        }
        assert_eq!(parse_credential("fr1_bare-token"), Ok("fr1_bare-token".to_owned()));
        assert_eq!(parse_credential("Basic !!!"), Err(()));
        assert_eq!(parse_credential(&format!("Basic {}", STANDARD.encode("no-colon"))), Err(()));
    }

    #[test]
    fn mount_source_is_read_from_the_query() {
        assert_eq!(mount_source(&Method::POST, Some("mount=sha256:ab&from=lib%2Fbase")), Some("lib/base".to_owned()));
        assert_eq!(mount_source(&Method::POST, Some("mount=sha256:ab")), None);
        assert_eq!(mount_source(&Method::GET, Some("from=x")), None);
        assert_eq!(mount_source(&Method::POST, None), None);
    }
}
