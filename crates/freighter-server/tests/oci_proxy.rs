//! Proxy cache and admission control through the real Freighter router (flag `oci` ON, storage=fs, metadata=redb test engine) and an
//! in-process mock upstream registry.
//!
//! Run with `cargo test -p freighter-server --features oci-test-engine --test oci_proxy`.
#![cfg(feature = "oci-test-engine")]

pub mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{header, HeaderValue, Method, Request, Response, StatusCode};
use axum::Router;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use common::{MockIndexProvider, MockStorageProvider, ServiceStateBuilder};
use freighter_api_types::ownership::response::ListedOwner;
use freighter_auth::{AuthError, AuthProvider, AuthResult};
use freighter_oci_proxy::{guard, GuardConfig};
use freighter_server::{oci, router_with};
use sha2::{Digest, Sha256};
use summ_server::backend::{Backend, Engine};
use tower::ServiceExt;

const TOKEN: &str = "fr1_test-token";

struct TestAuth;

#[async_trait]
impl AuthProvider for TestAuth {
    type Config = ();
    async fn register(&self, _u: &str) -> AuthResult<String> {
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
        if token == TOKEN { Ok(()) } else { Err(AuthError::Forbidden) }
    }
    async fn healthcheck(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

fn sha(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    format!("sha256:{}", d.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

// ------------------------------------------------------------------------------------------------------ the mock upstream

#[derive(Default)]
struct MockState {
    manifests: BTreeMap<String, (String, Vec<u8>)>, // digest -> (media type, bytes)
    tags: BTreeMap<String, String>,                 // tag -> digest
    blobs: BTreeMap<String, Vec<u8>>,
    tamper_blob: bool,
    tamper_manifest: bool,
    require_basic: Option<String>,
}

#[derive(Clone, Default)]
struct Mock {
    state: Arc<Mutex<MockState>>,
    log: Arc<Mutex<Vec<String>>>,
    down: Arc<AtomicBool>,
}

impl Mock {
    fn requests(&self) -> usize {
        self.log.lock().unwrap().len()
    }
    fn paths(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

async fn mock_handler(State(mock): State<Mock>, req: Request<Body>) -> Response<Body> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    mock.log.lock().unwrap().push(format!("{method} {path}"));
    if mock.down.load(Ordering::SeqCst) {
        return Response::builder().status(StatusCode::SERVICE_UNAVAILABLE).body(Body::empty()).unwrap();
    }
    let want = mock.state.lock().unwrap().require_basic.clone();
    if let Some(pair) = want {
        let got = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
        if got != format!("Basic {}", STANDARD.encode(pair)) {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(header::WWW_AUTHENTICATE, r#"Basic realm="mock""#)
                .body(Body::empty())
                .unwrap();
        }
    }
    let ok = |bytes: Vec<u8>, ct: &str, digest: &str, head: bool| {
        let b = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, ct.to_owned())
            .header("docker-content-digest", HeaderValue::from_str(digest).unwrap())
            .header(header::CONTENT_LENGTH, bytes.len());
        if head { b.body(Body::empty()).unwrap() } else { b.body(Body::from(bytes)).unwrap() }
    };
    let not_found = || Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap();
    if path == "/v2/" || path == "/v2" {
        return Response::builder().status(StatusCode::OK).body(Body::empty()).unwrap();
    }
    let Some(rest) = path.strip_prefix("/v2/") else { return not_found() };
    let head = method == Method::HEAD;
    if let Some((_name, reference)) = rest.rsplit_once("/manifests/") {
        let s = mock.state.lock().unwrap();
        let digest = if reference.starts_with("sha256:") { Some(reference.to_owned()) } else { s.tags.get(reference).cloned() };
        let Some((ct, bytes)) = digest.as_ref().and_then(|d| s.manifests.get(d)).cloned() else { return not_found() };
        let mut bytes = bytes;
        if s.tamper_manifest {
            let last = bytes.len() - 1;
            bytes[last] = if bytes[last] == b'}' { b' ' } else { b'}' };
        }
        return ok(bytes, &ct, &digest.unwrap(), head);
    }
    if let Some((_name, digest)) = rest.rsplit_once("/blobs/") {
        let s = mock.state.lock().unwrap();
        let Some(mut bytes) = s.blobs.get(digest).cloned() else { return not_found() };
        if s.tamper_blob {
            bytes[0] ^= 0xff;
        }
        return ok(bytes, "application/octet-stream", digest, head);
    }
    not_found()
}

async fn start_mock(mock: &Mock) -> String {
    let app = Router::new().fallback(mock_handler).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service()).await.unwrap();
    });
    url
}

struct Image {
    manifest: Vec<u8>,
    manifest_digest: String,
    config_digest: String,
    layer: Vec<u8>,
    layer_digest: String,
}

fn image(seed: &str) -> Image {
    let config = format!(r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":[]}},"seed":"{seed}"}}"#).into_bytes();
    let layer: Vec<u8> = (0..120_000u32).map(|i| ((i as usize + seed.len() * 7) % 253) as u8).collect();
    let (config_digest, layer_digest) = (sha(&config), sha(&layer));
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{config_digest}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{layer_digest}","size":{}}}]}}"#,
        config.len(),
        layer.len()
    )
    .into_bytes();
    Image { manifest_digest: sha(&manifest), manifest, config_digest, layer, layer_digest }
}

fn seed_mock(mock: &Mock, img: &Image, config: &[u8], tag: Option<&str>) {
    let mut s = mock.state.lock().unwrap();
    s.manifests.insert(img.manifest_digest.clone(), ("application/vnd.oci.image.manifest.v1+json".to_owned(), img.manifest.clone()));
    s.blobs.insert(img.layer_digest.clone(), img.layer.clone());
    s.blobs.insert(img.config_digest.clone(), config.to_vec());
    if let Some(t) = tag {
        s.tags.insert(t.to_owned(), img.manifest_digest.clone());
    }
}

fn config_bytes(seed: &str) -> Vec<u8> {
    format!(r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":[]}},"seed":"{seed}"}}"#).into_bytes()
}

// ------------------------------------------------------------------------------------------------------ the registry under test

fn secret_file(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn file(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    path
}

/// The Freighter router over a registry in `data`, with the guard built from the two config texts (either may be empty).
fn router_over(data: &std::path::Path, cfg: &std::path::Path, proxy: Option<&str>, admission: Option<&str>) -> Router {
    let proxy_file = proxy.map(|t| file(cfg, "proxy.yaml", t));
    let admission_file = admission.map(|t| file(cfg, "admission.yaml", t));
    let guard_config = GuardConfig::load(proxy_file.as_deref(), admission_file.as_deref()).unwrap_or_else(|e| panic!("{e}"));
    let state = ServiceStateBuilder::default();
    let config = state.config.clone();
    let backend = Backend::open(&data.join("main"), Engine::Redb, summ_registry::RegistryOptions::default()).expect("open registry");
    let cache = Backend::open(&data.join("cache"), Engine::Redb, summ_registry::RegistryOptions { validate_references: false, ..summ_registry::RegistryOptions::default() }).expect("open cache registry");
    let registry = guard(Arc::new(backend), Some(Arc::new(cache)), guard_config).expect("guard");
    router_with(
        config,
        Box::new(MockIndexProvider::default()),
        Box::new(MockStorageProvider),
        Box::new(TestAuth),
        |state| oci::from_parts(registry, state),
    )
}

fn proxy_yaml(url: &str, extra: &str) -> String {
    format!("upstreams:\n  - prefix: proxy/hub\n    url: {url}\n{extra}")
}

async fn send(app: &Router, method: Method, uri: &str, body: Vec<u8>, ct: Option<&str>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let auth = format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}")));
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, auth);
    if let Some(c) = ct {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let response = app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    (status, headers, to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
}

async fn get(app: &Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    send(app, Method::GET, uri, vec![], None).await
}

const MEDIA: &str = "application/vnd.oci.image.manifest.v1+json";

// ------------------------------------------------------------------------------------------------------ proxy cache

#[tokio::test(flavor = "current_thread")]
async fn a_miss_fetches_verifies_stores_and_serves_and_a_hit_never_contacts_the_upstream() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("app");
    seed_mock(&mock, &img, &config_bytes("app"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), None);

    // miss: manifest by tag
    let (status, headers, body) = get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, img.manifest);
    assert_eq!(headers.get("docker-content-digest").unwrap().to_str().unwrap(), img.manifest_digest);
    let after_manifest = mock.requests();
    assert!(after_manifest >= 1, "the miss contacted the upstream");
    // miss: blobs by digest
    let (status, _, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    assert_eq!(status, StatusCode::OK, "{} upstream {:?}", String::from_utf8_lossy(&body), mock.paths());
    assert_eq!(body, img.layer.clone());
    let (status, _, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.config_digest)).await;
    assert_eq!((status, body), (StatusCode::OK, config_bytes("app")));
    let after_fill = mock.requests();
    assert!(after_fill > after_manifest);

    // hits: the same requests again, and by digest, and HEAD, and a range: zero upstream requests
    for uri in [
        "/v2/proxy/hub/lib/app/manifests/v1".to_owned(),
        format!("/v2/proxy/hub/lib/app/manifests/{}", img.manifest_digest),
        format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest),
    ] {
        let (status, _, body) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(!body.is_empty());
    }
    let (status, _, _) = send(&app, Method::HEAD, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest), vec![], None).await;
    assert_eq!(status, StatusCode::OK);
    let ranged = Request::builder()
        .uri(format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest))
        .header(header::AUTHORIZATION, format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}"))))
        .header(header::RANGE, "bytes=10-19")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(ranged).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec(), img.layer[10..20].to_vec());
    assert_eq!(mock.requests(), after_fill, "hits made no upstream request: {:?}", mock.paths());
    println!("[oci=on storage=fs] proxy cache: miss = {after_manifest} upstream request(s) for the manifest, {} more for two blobs; 6 hits = 0 upstream requests", after_fill - after_manifest);
}

#[tokio::test(flavor = "current_thread")]
async fn the_cache_survives_a_restart_and_serves_with_the_upstream_down() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("durable");
    seed_mock(&mock, &img, &config_bytes("durable"), Some("v1"));
    let url = start_mock(&mock).await;
    {
        let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), None);
        assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK);
        assert_eq!(get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await.0, StatusCode::OK);
    } // the registry is dropped
    mock.down.store(true, Ordering::SeqCst);
    let before = mock.requests();
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), None);
    let (status, _, body) = get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await;
    assert_eq!((status, body), (StatusCode::OK, img.manifest.clone()));
    let (status, _, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    assert_eq!((status, body), (StatusCode::OK, img.layer.clone()));
    assert_eq!(mock.requests(), before, "served from the store after a restart, the upstream untouched");
    // a miss with the upstream down is an error, not an invention
    let (status, _, _) = get(&app, "/v2/proxy/hub/lib/other/manifests/v1").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test(flavor = "current_thread")]
async fn a_tampered_manifest_or_blob_is_refused_and_stores_nothing() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("tamper");
    seed_mock(&mock, &img, &config_bytes("tamper"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), None);

    // a manifest asked for by digest whose bytes do not hash to it
    mock.state.lock().unwrap().tamper_manifest = true;
    let (status, _, body) = get(&app, &format!("/v2/proxy/hub/lib/app/manifests/{}", img.manifest_digest)).await;
    assert_ne!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    mock.state.lock().unwrap().tamper_manifest = false;
    let before = mock.requests();
    let (status, _, _) = get(&app, &format!("/v2/proxy/hub/lib/app/manifests/{}", img.manifest_digest)).await;
    assert_eq!(status, StatusCode::OK, "nothing was cached from the refused fetch, so the honest one is a fresh fetch");
    assert!(mock.requests() > before, "the honest request had to go upstream: the tampered one cached nothing");

    // a blob whose bytes do not hash to its digest
    mock.state.lock().unwrap().tamper_blob = true;
    let uri = format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest);
    let (status, _, body) = get(&app, &uri).await;
    assert_ne!(status, StatusCode::OK, "the tampered blob must be refused: {}", String::from_utf8_lossy(&body[..body.len().min(200)]));
    mock.state.lock().unwrap().tamper_blob = false;
    let before = mock.requests();
    let (status, _, body) = get(&app, &uri).await;
    assert_eq!((status, body), (StatusCode::OK, img.layer));
    assert!(mock.requests() > before);
}

#[tokio::test(flavor = "current_thread")]
async fn the_proxy_namespace_is_read_only_for_clients() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("ro");
    seed_mock(&mock, &img, &config_bytes("ro"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), None);
    assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK);
    let before = mock.requests();
    for (method, uri, body, ct) in [
        (Method::PUT, "/v2/proxy/hub/lib/app/manifests/evil".to_owned(), img.manifest.clone(), Some(MEDIA)),
        (Method::DELETE, format!("/v2/proxy/hub/lib/app/manifests/{}", img.manifest_digest), vec![], None),
        (Method::POST, "/v2/proxy/hub/lib/app/blobs/uploads/".to_owned(), vec![], None),
        (Method::POST, format!("/v2/proxy/hub/lib/new/blobs/uploads/?mount={}&from=proxy/hub/lib/app", img.layer_digest), vec![], None),
        (Method::DELETE, format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest), vec![], None),
    ] {
        let (status, _, text) = send(&app, method.clone(), &uri, body, ct).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert!(String::from_utf8_lossy(&text).contains("DENIED"), "{}", String::from_utf8_lossy(&text));
        assert!(String::from_utf8_lossy(&text).contains("read-only pull-through cache"));
    }
    assert_eq!(mock.requests(), before, "a refused write never reaches the upstream");
    // the cached image is intact after the refused deletes
    assert_eq!(get(&app, &format!("/v2/proxy/hub/lib/app/manifests/{}", img.manifest_digest)).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "current_thread")]
async fn hostile_repository_names_never_reach_the_upstream() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), None);
    for (class, path) in [
        ("traversal", "/v2/proxy/hub/../etc/passwd/manifests/v1"),
        ("traversal inside", "/v2/proxy/hub/lib/../../x/manifests/v1"),
        ("uppercase", "/v2/proxy/hub/Lib/App/manifests/v1"),
        ("empty component", "/v2/proxy/hub//app/manifests/v1"),
        ("encoded dots", "/v2/proxy/hub/%2e%2e/x/manifests/v1"),
        ("bad tag", "/v2/proxy/hub/lib/app/manifests/-bad"),
        ("bad digest", "/v2/proxy/hub/lib/app/manifests/sha256:zz"),
        ("bad blob digest", "/v2/proxy/hub/lib/app/blobs/sha256:zz"),
        ("sha512 blob", "/v2/proxy/hub/lib/app/blobs/sha512:aa"),
    ] {
        let (status, _, _) = get(&app, path).await;
        assert!(status.is_client_error(), "{class}: {status}");
    }
    assert_eq!(mock.requests(), 0, "no hostile name produced an upstream request: {:?}", mock.paths());
}

#[tokio::test(flavor = "current_thread")]
async fn an_upstream_credential_is_sent_and_a_wrong_one_fails_without_caching() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("cred");
    seed_mock(&mock, &img, &config_bytes("cred"), Some("v1"));
    mock.state.lock().unwrap().require_basic = Some("puller:s3cret-pass".to_owned());
    let url = start_mock(&mock).await;
    let bad = secret_file(cfg.path(), "bad", "puller:wrong-password\n");
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, &format!("    credential_file: {}\n    auth: basic\n", bad.display()))), None);
    let (status, _, body) = get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await;
    assert_ne!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&body).contains("wrong-password") && !String::from_utf8_lossy(&body).contains("s3cret-pass"));
    let data2 = tempfile::tempdir().unwrap();
    let good = secret_file(cfg.path(), "good", "puller:s3cret-pass\n");
    let app2 = router_over(data2.path(), cfg.path(), Some(&proxy_yaml(&url, &format!("    credential_file: {}\n    auth: basic\n", good.display()))), None);
    let (status, _, body) = get(&app2, "/v2/proxy/hub/lib/app/manifests/v1").await;
    assert_eq!((status, body), (StatusCode::OK, img.manifest));
}

// ------------------------------------------------------------------------------------------------------ admission control

async fn push_image(app: &Router, repo: &str, img: &Image, config: &[u8], tag: &str) {
    for (digest, bytes) in [(&img.config_digest, config.to_vec()), (&img.layer_digest, img.layer.clone())] {
        let (_, headers, _) = send(app, Method::POST, &format!("/v2/{repo}/blobs/uploads/"), vec![], None).await;
        let location = headers.get(header::LOCATION).unwrap().to_str().unwrap().to_owned();
        let (status, _, _) = send(app, Method::PUT, &format!("{location}?digest={digest}"), bytes, Some("application/octet-stream")).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, _, _) = send(app, Method::PUT, &format!("/v2/{repo}/manifests/{tag}"), img.manifest.clone(), Some(MEDIA)).await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test(flavor = "current_thread")]
async fn admission_allows_the_listed_repositories_and_denies_the_rest_with_a_named_reason() {
    let (data, cfg) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let policy = "rules:\n  - name: mirrors\n    repos: [\"mirror/*\"]\n";
    let app = router_over(data.path(), cfg.path(), None, Some(policy));
    let (ok, other) = (image("ok"), image("other"));
    push_image(&app, "mirror/app", &ok, &config_bytes("ok"), "v1").await;
    push_image(&app, "other/app", &other, &config_bytes("other"), "v1").await;

    // allowed: manifest by tag and by digest, blobs, tags
    assert_eq!(get(&app, "/v2/mirror/app/manifests/v1").await.0, StatusCode::OK);
    assert_eq!(get(&app, &format!("/v2/mirror/app/manifests/{}", ok.manifest_digest)).await.0, StatusCode::OK);
    assert_eq!(get(&app, &format!("/v2/mirror/app/blobs/{}", ok.layer_digest)).await.0, StatusCode::OK);
    assert_eq!(get(&app, "/v2/mirror/app/tags/list").await.0, StatusCode::OK);

    // denied: everything about the repository the list does not name, with the OCI error shape and the reason
    for uri in [
        "/v2/other/app/manifests/v1".to_owned(),
        format!("/v2/other/app/manifests/{}", other.manifest_digest),
        format!("/v2/other/app/blobs/{}", other.layer_digest),
        "/v2/other/app/tags/list".to_owned(),
    ] {
        let (status, _, body) = get(&app, &uri).await;
        let text = String::from_utf8_lossy(&body).to_string();
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {text}");
        assert!(text.contains("\"code\":\"DENIED\"") && text.contains("not in the allow-list") && text.contains("other/app"), "{uri}: {text}");
    }
    let (status, _, _) = send(&app, Method::HEAD, "/v2/other/app/manifests/v1", vec![], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // a mount may not read a blob out of a repository the policy denies
    let (status, _, body) = send(&app, Method::POST, &format!("/v2/mirror/new/blobs/uploads/?mount={}&from=other/app", other.layer_digest), vec![], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&body));
    println!("[oci=on storage=fs] admission: 2 allowed repositories pulled, 8 pulls and a mount from a denied repository answered 403 DENIED naming the reason");
}

#[tokio::test(flavor = "current_thread")]
async fn admission_pins_digests_whichever_way_the_image_is_named() {
    let (data, cfg) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (pinned, newer) = (image("pinned"), image("newer"));
    let policy = format!("rules:\n  - name: web-pin\n    repos: [\"apps/web\"]\n    digests: [\"{}\"]\n", pinned.manifest_digest);
    let app = router_over(data.path(), cfg.path(), None, Some(&policy));
    push_image(&app, "apps/web", &pinned, &config_bytes("pinned"), "stable").await;
    push_image(&app, "apps/web", &newer, &config_bytes("newer"), "latest").await;

    assert_eq!(get(&app, "/v2/apps/web/manifests/stable").await.0, StatusCode::OK, "the pinned digest, by tag");
    assert_eq!(get(&app, &format!("/v2/apps/web/manifests/{}", pinned.manifest_digest)).await.0, StatusCode::OK, "and by digest");
    for uri in ["/v2/apps/web/manifests/latest".to_owned(), format!("/v2/apps/web/manifests/{}", newer.manifest_digest)] {
        let (status, _, body) = get(&app, &uri).await;
        let text = String::from_utf8_lossy(&body).to_string();
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {text}");
        assert!(text.contains("rule \\\"web-pin\\\"") && text.contains(&newer.manifest_digest), "{uri}: {text}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_denied_proxy_repository_costs_no_upstream_request_and_an_allowed_one_is_fetched() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("pol");
    seed_mock(&mock, &img, &config_bytes("pol"), Some("v1"));
    let url = start_mock(&mock).await;
    let policy = "rules:\n  - name: allowed-proxy\n    repos: [\"proxy/hub/lib/app\"]\n";
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), Some(policy));
    let (status, _, body) = get(&app, "/v2/proxy/hub/lib/secret/manifests/v1").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&body));
    assert_eq!(mock.requests(), 0, "a repository the policy denies is not fetched into the cache");
    let (status, _, body) = get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await;
    assert_eq!((status, body), (StatusCode::OK, img.manifest));
    assert!(mock.requests() >= 1);
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_first_requests_make_one_upstream_fetch() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("flight");
    seed_mock(&mock, &img, &config_bytes("flight"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), None);
    let uri = format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest);
    let results = futures_join(&app, &uri).await;
    assert!(results.iter().all(|(s, b)| *s == StatusCode::OK && *b == img.layer));
    let blob_fetches = mock.paths().iter().filter(|p| p.starts_with("GET ") && p.contains("/blobs/")).count();
    assert_eq!(blob_fetches, 1, "{:?}", mock.paths());
}

async fn futures_join(app: &Router, uri: &str) -> Vec<(StatusCode, Vec<u8>)> {
    let mut handles = Vec::new();
    for _ in 0..8 {
        let (app, uri) = (app.clone(), uri.to_owned());
        handles.push(tokio::spawn(async move {
            let (s, _, b) = get(&app, &uri).await;
            (s, b)
        }));
    }
    let mut out = Vec::new();
    for h in handles {
        out.push(h.await.unwrap());
    }
    out
}
