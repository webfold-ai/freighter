//! The OCI surface through the real Freighter router (flag `oci` ON, storage=fs, metadata=redb test engine) and with it OFF.
//!
//! Run with `cargo test -p freighter-server --features oci-test-engine --test oci`.
#![cfg(feature = "oci-test-engine")]

pub mod common;

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use async_trait::async_trait;
use common::{MockIndexProvider, MockStorageProvider, ServiceStateBuilder};
use freighter_api_types::ownership::response::ListedOwner;
use freighter_auth::{AuthError, AuthProvider, AuthResult};
use freighter_server::{oci, router, router_with};
use sha2::{Digest, Sha256};
use summ_server::backend::{Backend, Engine};
use tower::ServiceExt;

const TOKEN: &str = "fr1_test-token";
const READ_ONLY: &str = "fr1_read-only";

/// A backend that implements only the crate-shaped methods, so the default resource-based `authorize` is what the OCI layer exercises:
/// `TOKEN` may do everything, `READ_ONLY` may only download.
struct TestAuth;

#[async_trait]
impl AuthProvider for TestAuth {
    type Config = ();
    async fn register(&self, _username: &str) -> AuthResult<String> {
        Err(AuthError::Unimplemented)
    }
    async fn list_owners(&self, _t: &str, _c: &str) -> AuthResult<Vec<ListedOwner>> {
        Err(AuthError::Unimplemented)
    }
    async fn add_owners(&self, _t: &str, _u: &[&str], _c: &str) -> AuthResult<()> {
        Err(AuthError::Unimplemented)
    }
    async fn remove_owners(&self, _t: &str, _u: &[&str], _c: &str) -> AuthResult<()> {
        Err(AuthError::Unimplemented)
    }
    async fn publish(&self, token: &str, _c: &str) -> AuthResult<()> {
        if token == TOKEN { Ok(()) } else { Err(AuthError::Forbidden) }
    }
    async fn auth_yank(&self, token: &str, _c: &str) -> AuthResult<()> {
        if token == TOKEN { Ok(()) } else { Err(AuthError::Forbidden) }
    }
    async fn auth_crate_download(&self, token: &str, _c: &str) -> AuthResult<()> {
        if token == TOKEN || token == READ_ONLY { Ok(()) } else { Err(AuthError::Forbidden) }
    }
    async fn healthcheck(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

fn basic() -> String {
    format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}")))
}

fn sha(bytes: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(bytes)))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The full Freighter router with the OCI surface ON over a fresh registry in `dir`.
fn router_on(dir: &std::path::Path) -> Router {
    let state = ServiceStateBuilder::default();
    let config = state.config.clone();
    let registry: Arc<dyn summ_server::seam::Registry> =
        Arc::new(Backend::open(dir, Engine::Redb, summ_registry::RegistryOptions::default()).expect("open registry"));
    router_with(
        config,
        Box::new(MockIndexProvider::default()),
        Box::new(MockStorageProvider),
        Box::new(TestAuth),
        |state| oci::from_parts(registry, state),
    )
}

async fn send(app: &Router, method: Method, uri: &str, auth: bool, body: Vec<u8>, content_type: Option<&str>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if auth {
        builder = builder.header(header::AUTHORIZATION, basic());
    }
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let response = app.clone().oneshot(builder.body(Body::from(body)).unwrap()).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec();
    (status, headers, bytes)
}

#[tokio::test]
async fn oci_off_mounts_nothing() {
    let state = ServiceStateBuilder::default();
    let config = state.config.clone();
    let app = router(
        config,
        Box::new(MockIndexProvider::default()),
        Box::new(MockStorageProvider),
        Box::new(TestAuth),
    );
    let (status, _, _) = send(&app, Method::GET, "/v2/", true, vec![], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "oci OFF: /v2/ must not exist");
    let (status, _, _) = send(&app, Method::GET, "/healthcheck", false, vec![], None).await;
    assert_eq!(status, StatusCode::OK, "the cargo surface is still served");
}

#[tokio::test]
async fn oci_on_requires_a_credential_for_everything() {
    let dir = tempfile::tempdir().unwrap();
    let app = router_on(dir.path());
    for (method, uri) in [
        (Method::GET, "/v2/"),
        (Method::GET, "/v2/_catalog"),
        (Method::GET, "/v2/a/tags/list"),
        (Method::PUT, "/v2/a/manifests/latest"),
        (Method::POST, "/v2/a/blobs/uploads/"),
        (Method::DELETE, "/v2/a/manifests/sha256:00"),
        (Method::GET, "/v2/not/an/endpoint"),
    ] {
        let (status, headers, body) = send(&app, method.clone(), uri, false, vec![], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        assert_eq!(headers.get(header::WWW_AUTHENTICATE).unwrap(), r#"Basic realm="freighter""#);
        assert!(String::from_utf8_lossy(&body).contains("UNAUTHORIZED"));
    }
    // a wrong credential is refused, the right one is let through
    let wrong = Request::builder().uri("/v2/").header(header::AUTHORIZATION, format!("Basic {}", STANDARD.encode("ci:wrong"))).body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(wrong).await.unwrap().status(), StatusCode::FORBIDDEN);
    let (status, headers, _) = send(&app, Method::GET, "/v2/", true, vec![], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("docker-distribution-api-version").unwrap(), "registry/2.0");
    // a malformed credential is a 400, not a panic
    let bad = Request::builder().uri("/v2/").header(header::AUTHORIZATION, "Basic !!!not-base64").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(bad).await.unwrap().status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn push_and_pull_by_tag_and_by_digest() {
    let dir = tempfile::tempdir().unwrap();
    let app = router_on(dir.path());

    // a config blob, uploaded in two steps (POST for a location, PUT with the digest)
    let config = br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#.to_vec();
    let config_digest = sha(&config);
    let (status, headers, _) = send(&app, Method::POST, "/v2/test/app/blobs/uploads/", true, vec![], None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let location = headers.get(header::LOCATION).unwrap().to_str().unwrap().to_owned();
    let (status, headers, _) = send(&app, Method::PUT, &format!("{location}?digest={config_digest}"), true, config.clone(), Some("application/octet-stream")).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(headers.get("docker-content-digest").unwrap().to_str().unwrap(), config_digest);

    // the blob reads back by digest, whole and by range
    let (status, _, body) = send(&app, Method::GET, &format!("/v2/test/app/blobs/{config_digest}"), true, vec![], None).await;
    assert_eq!((status, body), (StatusCode::OK, config.clone()));
    let range = Request::builder().uri(format!("/v2/test/app/blobs/{config_digest}")).header(header::AUTHORIZATION, basic()).header(header::RANGE, "bytes=2-9").body(Body::empty()).unwrap();
    let response = app.clone().oneshot(range).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec(), config[2..10].to_vec());

    // a manifest that names it, pushed by tag
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{config_digest}","size":{}}},"layers":[]}}"#,
        config.len()
    )
    .into_bytes();
    let manifest_digest = sha(&manifest);
    let media = "application/vnd.oci.image.manifest.v1+json";
    let (status, headers, _) = send(&app, Method::PUT, "/v2/test/app/manifests/latest", true, manifest.clone(), Some(media)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(headers.get("docker-content-digest").unwrap().to_str().unwrap(), manifest_digest);

    // pull by tag and by digest: the same bytes, the same digest
    for reference in ["latest".to_owned(), manifest_digest.clone()] {
        let (status, headers, body) = send(&app, Method::GET, &format!("/v2/test/app/manifests/{reference}"), true, vec![], None).await;
        assert_eq!(status, StatusCode::OK, "{reference}");
        assert_eq!(body, manifest, "{reference}");
        assert_eq!(headers.get("docker-content-digest").unwrap().to_str().unwrap(), manifest_digest);
    }
    let (status, _, body) = send(&app, Method::GET, "/v2/test/app/tags/list", true, vec![], None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("latest"));
    let (status, _, body) = send(&app, Method::GET, "/v2/_catalog", true, vec![], None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("test/app"));

    // an unauthenticated push or delete is refused and changes nothing
    let (status, _, _) = send(&app, Method::DELETE, &format!("/v2/test/app/manifests/{manifest_digest}"), false, vec![], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(&app, Method::GET, &format!("/v2/test/app/manifests/{manifest_digest}"), true, vec![], None).await;
    assert_eq!(status, StatusCode::OK);
    // an authorized delete removes it
    let (status, _, _) = send(&app, Method::DELETE, &format!("/v2/test/app/manifests/{manifest_digest}"), true, vec![], None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _, _) = send(&app, Method::GET, &format!("/v2/test/app/manifests/{manifest_digest}"), true, vec![], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_blob_with_the_wrong_digest_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let app = router_on(dir.path());
    let (_, headers, _) = send(&app, Method::POST, "/v2/test/app/blobs/uploads/", true, vec![], None).await;
    let location = headers.get(header::LOCATION).unwrap().to_str().unwrap().to_owned();
    let wrong = sha(b"something else");
    let (status, _, body) = send(&app, Method::PUT, &format!("{location}?digest={wrong}"), true, b"the real bytes".to_vec(), Some("application/octet-stream")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("DIGEST_INVALID"));
}

#[tokio::test]
async fn a_read_only_credential_can_pull_but_not_push_or_delete() {
    let dir = tempfile::tempdir().unwrap();
    let app = router_on(dir.path());
    // TOKEN pushes a manifest-less repository entry so there is something to read
    let (_, headers, _) = send(&app, Method::POST, "/v2/ro/app/blobs/uploads/", true, vec![], None).await;
    let location = headers.get(header::LOCATION).unwrap().to_str().unwrap().to_owned();
    let blob = b"read-only test blob".to_vec();
    let digest = sha(&blob);
    let (status, _, _) = send(&app, Method::PUT, &format!("{location}?digest={digest}"), true, blob.clone(), Some("application/octet-stream")).await;
    assert_eq!(status, StatusCode::CREATED);

    let ro = |method: Method, uri: String| {
        Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Basic {}", STANDARD.encode(format!("ci:{READ_ONLY}")))).body(Body::empty()).unwrap()
    };
    let pull = app.clone().oneshot(ro(Method::GET, format!("/v2/ro/app/blobs/{digest}"))).await.unwrap();
    assert_eq!(pull.status(), StatusCode::OK, "pull with a read-only credential");
    assert_eq!(app.clone().oneshot(ro(Method::GET, "/v2/".to_owned())).await.unwrap().status(), StatusCode::OK);
    assert_eq!(app.clone().oneshot(ro(Method::POST, "/v2/ro/app/blobs/uploads/".to_owned())).await.unwrap().status(), StatusCode::FORBIDDEN, "push is denied");
    assert_eq!(app.clone().oneshot(ro(Method::DELETE, format!("/v2/ro/app/blobs/{digest}"))).await.unwrap().status(), StatusCode::FORBIDDEN, "delete is denied");
    // a cross-repository mount needs pull on the source repository: here the source is readable by TOKEN only through the default mapping, so
    // the read-only credential is stopped at the push on the target before the mount is looked at
    assert_eq!(app.clone().oneshot(ro(Method::POST, format!("/v2/ro/other/blobs/uploads/?mount={digest}&from=ro%2Fapp"))).await.unwrap().status(), StatusCode::FORBIDDEN);
}
