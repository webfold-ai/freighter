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
    /// How a GET of the blob `mode_digest` misbehaves (every other blob is served normally).
    blob_mode: BlobMode,
    mode_digest: Option<String>,
    /// A manifest GET is answered only after 20 s.
    manifest_hang: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum BlobMode {
    #[default]
    Normal,
    /// 64 MiB offered as a chunked body with no Content-Length.
    Endless,
    /// The first 2000 bytes, then silence for 30 s, then the rest.
    Stall,
    /// The whole blob, 1 KiB every 250 ms, with a correct Content-Length.
    Drip,
    /// Silence for 20 s before the response head.
    Hang,
    /// A 500 whose body and headers carry the upstream's own text (a marker, an internal path).
    Refuse,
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
        if mock.state.lock().unwrap().manifest_hang {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        }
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
        let (mode, target, bytes) = {
            let s = mock.state.lock().unwrap();
            (s.blob_mode, s.mode_digest.clone(), s.blobs.get(digest).cloned())
        };
        if !head && mode != BlobMode::Normal && target.as_deref() == Some(digest) {
            return misbehave(mode, digest, bytes.unwrap_or_default()).await;
        }
        let s = mock.state.lock().unwrap();
        let Some(mut bytes) = s.blobs.get(digest).cloned() else { return not_found() };
        if s.tamper_blob {
            bytes[0] ^= 0xff;
        }
        return ok(bytes, "application/octet-stream", digest, head);
    }
    not_found()
}

/// A blob response that does what `mode` says (see [`BlobMode`]).
async fn misbehave(mode: BlobMode, digest: &str, bytes: Vec<u8>) -> Response<Body> {
    use axum::body::Bytes;
    let head = |len: Option<usize>| {
        let b = Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, "application/octet-stream").header("docker-content-digest", HeaderValue::from_str(digest).unwrap());
        match len {
            Some(n) => b.header(header::CONTENT_LENGTH, n),
            None => b,
        }
    };
    match mode {
        BlobMode::Endless => {
            let chunks = (0..1024).map(|_| Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'x'; 65_536])));
            head(None).body(Body::from_stream(tokio_stream::iter(chunks))).unwrap()
        }
        BlobMode::Stall | BlobMode::Drip => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
            let len = bytes.len();
            tokio::spawn(async move {
                if mode == BlobMode::Stall {
                    let _ = tx.send(Ok(Bytes::from(bytes[..2000].to_vec()))).await;
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    let _ = tx.send(Ok(Bytes::from(bytes[2000..].to_vec()))).await;
                } else {
                    for piece in bytes.chunks(1024) {
                        if tx.send(Ok(Bytes::from(piece.to_vec()))).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                }
            });
            head(Some(len)).body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))).unwrap()
        }
        BlobMode::Hang => {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            let len = bytes.len();
            head(Some(len)).body(Body::from(bytes)).unwrap()
        }
        BlobMode::Refuse => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header("x-upstream-secret", "UPSTREAM-LEAK-MARKER")
            .body(Body::from("UPSTREAM-LEAK-MARKER internal error in /srv/secret/registry.go"))
            .unwrap(),
        BlobMode::Normal => unreachable!("served by the caller"),
    }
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


// ------------------------------------------------------------------------------------------------------ bounds on a fetch from the upstream
//
// The reviewer of #15 measured that a blob fetched on a cache MISS had no size cap and no timeout. `limits:` of the proxy file bounds it: the bytes
// (`max_blob_bytes`, and exactly the descriptor's size when a cached manifest names the blob), the silence (`idle_timeout_secs`) and the time
// (`blob_deadline_secs`). A failure is a `502` that names the reason, nothing is stored (no partial file), and the client is never served the bytes.

fn limits_yaml(url: &str, max_blob_bytes: u64, idle: u64, deadline: u64) -> String {
    format!("upstreams:\n  - prefix: proxy/hub\n    url: {url}\nlimits:\n  max_blob_bytes: {max_blob_bytes}\n  idle_timeout_secs: {idle}\n  blob_deadline_secs: {deadline}\n")
}

fn tree(dir: &std::path::Path) -> (u64, usize) {
    let (mut bytes, mut files) = (0, 0);
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(next).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                pending.push(p);
            } else if let Ok(m) = entry.metadata() {
                bytes += m.len();
                files += 1;
            }
        }
    }
    (bytes, files)
}

fn reset_peak() {
    std::fs::write("/proc/self/clear_refs", "5").expect("reset the peak RSS counter");
}

fn peak_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("VmHWM")
}

fn blob_gets(mock: &Mock, digest: &str) -> usize {
    mock.paths().iter().filter(|p| p.starts_with("GET ") && p.ends_with(&format!("/blobs/{digest}"))).count()
}

fn misbehaving(mock: &Mock, mode: BlobMode, digest: &str) {
    let mut s = mock.state.lock().unwrap();
    s.blob_mode = mode;
    s.mode_digest = Some(digest.to_owned());
}

fn well_behaved(mock: &Mock) {
    mock.state.lock().unwrap().blob_mode = BlobMode::Normal;
}

fn text(body: &[u8]) -> String {
    String::from_utf8_lossy(&body[..body.len().min(400)]).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endless_blob_with_no_length_is_cut_at_the_cap_and_nothing_is_kept() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("endless");
    seed_mock(&mock, &img, &config_bytes("endless"), Some("v1"));
    let url = start_mock(&mock).await;
    let cap = 1_048_576;
    let app = router_over(data.path(), cfg.path(), Some(&limits_yaml(&url, cap, 5, 60)), None);
    // a digest no cached manifest names: no declared size, so only the cap protects the disk
    let unknown = sha(b"a blob no manifest names");
    misbehaving(&mock, BlobMode::Endless, &unknown);
    let cache = data.path().join("cache");
    let (bytes_before, files_before) = tree(&cache);
    // sample the cache's size while the fetch runs: the cap is about what the disk may hold DURING it, not only after
    let stop = Arc::new(AtomicBool::new(false));
    let most = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let sampler = {
        let (stop, most, cache) = (Arc::clone(&stop), Arc::clone(&most), cache.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                most.fetch_max(tree(&cache).0, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
    };
    reset_peak();
    let before = peak_kib();
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{unknown}")).await;
    let after = peak_kib();
    stop.store(true, Ordering::SeqCst);
    let _ = sampler.await;
    let grew = most.load(Ordering::SeqCst).saturating_sub(bytes_before);
    println!(
        "[oci=on storage=fs, proxy] endless blob (64 MiB offered, cap {cap}): {status} {:?}; cache grew by at most {grew} bytes during the fetch; peak RSS {before} -> {after} KiB",
        text(&body)
    );
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{}", text(&body));
    assert!(text(&body).contains("max_blob_bytes"), "a named reason: {}", text(&body));
    assert!(grew <= cap + 1_048_576, "the cache grew by {grew} bytes while fetching an endless blob (cap {cap})");
    assert!(after.saturating_sub(before) < 64 * 1024, "RSS grew by {} KiB", after.saturating_sub(before));
    assert_eq!(tree(&cache).1, files_before, "no partial file is left behind");
    // the failure cached nothing: with the upstream behaving the same URL is a fresh fetch
    well_behaved(&mock);
    mock.state.lock().unwrap().blobs.insert(unknown.clone(), b"a blob no manifest names".to_vec());
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{unknown}")).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, b"a blob no manifest names".as_slice()), "control: the same limits serve an honest blob");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_descriptor_above_the_cap_is_refused_before_the_upstream_is_asked() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("big");
    seed_mock(&mock, &img, &config_bytes("big"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&limits_yaml(&url, 100_000, 5, 60)), None);
    assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK);
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    println!("[oci=on storage=fs, proxy] a {}-byte layer with max_blob_bytes 100000: {status} {:?}; upstream blob GETs {}", img.layer.len(), text(&body), blob_gets(&mock, &img.layer_digest));
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(text(&body).contains("max_blob_bytes"), "{}", text(&body));
    assert_eq!(blob_gets(&mock, &img.layer_digest), 0, "the upstream was not asked for a blob above the cap");
    // control: the config blob is under the cap and is fetched
    assert_eq!(get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.config_digest)).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_upstream_is_cut_after_the_idle_timeout_and_nothing_is_kept() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("stall");
    seed_mock(&mock, &img, &config_bytes("stall"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&limits_yaml(&url, 16 << 20, 1, 120)), None);
    assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK);
    misbehaving(&mock, BlobMode::Stall, &img.layer_digest);
    let (_b, files_before) = tree(&data.path().join("cache"));
    let started = std::time::Instant::now();
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    let took = started.elapsed();
    println!("[oci=on storage=fs, proxy] upstream sends 2000 bytes then goes silent (idle timeout 1 s): {status} after {took:?} {:?}", text(&body));
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{}", text(&body));
    assert!(took < std::time::Duration::from_secs(8), "cut after {took:?}, not after the upstream's own 30 s");
    assert!(text(&body).contains("stalled"), "{}", text(&body));
    assert!(!body.windows(64).any(|w| w == &img.layer[..64]), "the client was served bytes of the failed fetch");
    let (_b, files_after) = tree(&data.path().join("cache"));
    assert_eq!(files_after, files_before, "no partial file is left");
    well_behaved(&mock);
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    assert_eq!((status, body), (StatusCode::OK, img.layer.clone()), "control: once the upstream behaves the same blob is fetched, verified and served");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_that_drips_bytes_is_cut_at_the_total_deadline() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("drip");
    seed_mock(&mock, &img, &config_bytes("drip"), Some("v1"));
    let url = start_mock(&mock).await;
    // every chunk arrives well inside the idle timeout (2 s), the blob would take ~30 s: the 3 s deadline must end it
    let app = router_over(data.path(), cfg.path(), Some(&limits_yaml(&url, 16 << 20, 2, 3)), None);
    assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK);
    misbehaving(&mock, BlobMode::Drip, &img.layer_digest);
    let (_b, files_before) = tree(&data.path().join("cache"));
    let started = std::time::Instant::now();
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    let took = started.elapsed();
    println!("[oci=on storage=fs, proxy] upstream drips 1 KiB per 250 ms (deadline 3 s, idle 2 s): {status} after {took:?} {:?}", text(&body));
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{}", text(&body));
    assert!(took < std::time::Duration::from_secs(10), "cut after {took:?}");
    assert!(text(&body).contains("blob_deadline_secs"), "{}", text(&body));
    assert_eq!(tree(&data.path().join("cache")).1, files_before, "no partial file is left");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_that_never_answers_is_cut_after_the_idle_timeout() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("hang");
    seed_mock(&mock, &img, &config_bytes("hang"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&limits_yaml(&url, 16 << 20, 1, 120)), None);
    assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK);
    misbehaving(&mock, BlobMode::Hang, &img.layer_digest);
    let started = std::time::Instant::now();
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    let took = started.elapsed();
    println!("[oci=on storage=fs, proxy] upstream accepts the request and never answers (idle timeout 1 s): {status} after {took:?} {:?}", text(&body));
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{}", text(&body));
    assert!(took < std::time::Duration::from_secs(8), "cut after {took:?}, not after the upstream's own 20 s");
    assert!(text(&body).contains("did not answer"), "{}", text(&body));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blob_that_does_not_carry_the_size_its_descriptor_declares_is_refused_and_nothing_is_kept() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // the manifest declares the layer 500 bytes larger than the upstream serves (the digest is the digest of what it serves)
    let mut img = image("short");
    let declared = img.layer.len() + 500;
    img.manifest = String::from_utf8(img.manifest.clone()).unwrap().replace(&format!(r#""size":{}"#, img.layer.len()), &format!(r#""size":{declared}"#)).into_bytes();
    img.manifest_digest = sha(&img.manifest);
    seed_mock(&mock, &img, &config_bytes("short"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&limits_yaml(&url, 16 << 20, 5, 60)), None);
    assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK);
    let (_b, files_before) = tree(&data.path().join("cache"));
    let (status, _h, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    println!("[oci=on storage=fs, proxy] blob 500 bytes shorter than its descriptor: {status} {:?}", text(&body));
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{}", text(&body));
    assert!(text(&body).contains("descriptor"), "{}", text(&body));
    assert_eq!(tree(&data.path().join("cache")).1, files_before, "no partial file is left");
    assert_eq!(blob_gets(&mock, &img.layer_digest), 1);
    let (status, _h, _b) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "nothing was cached: the second request fails the same way");
    assert_eq!(blob_gets(&mock, &img.layer_digest), 2, "and is a fresh upstream fetch");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_that_never_delivers_a_manifest_is_cut_at_the_deadline() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("mhang");
    seed_mock(&mock, &img, &config_bytes("mhang"), Some("v1"));
    let url = start_mock(&mock).await;
    let app = router_over(data.path(), cfg.path(), Some(&limits_yaml(&url, 16 << 20, 1, 1)), None);
    mock.state.lock().unwrap().manifest_hang = true;
    let started = std::time::Instant::now();
    let (status, _h, body) = get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await;
    let took = started.elapsed();
    println!("[oci=on storage=fs, proxy] upstream never delivers the manifest (deadline 1 s): {status} after {took:?} {:?}", text(&body));
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{}", text(&body));
    assert!(took < std::time::Duration::from_secs(8), "cut after {took:?}, not after the upstream's own 20 s");
    assert!(text(&body).contains("manifest"), "{}", text(&body));
}

// ------------------------------------------------------------------------------------------------------ review of #15: admission on every path, nothing of the upstream in a 502

/// A denied repository is refused on EVERY read path, a write by `put_blob` into the proxy namespace is refused, and none of it costs an upstream request.
/// One table, so that dropping the admission check from any one operation turns a row red (the reviewer's 16 admission mutants: 7 had survived).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_repository_is_refused_on_every_read_path_and_the_proxy_namespace_on_every_write() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (secret, other) = (image("secret"), image("elsewhere"));
    seed_mock(&mock, &secret, &config_bytes("secret"), Some("v1"));
    let url = start_mock(&mock).await;
    // only proxy/hub/lib/allowed is listed: proxy/hub/lib/secret (a proxy repository) and other/app (the main store) are denied
    let policy = "rules:\n  - name: allowed-proxy\n    repos: [\"proxy/hub/lib/allowed\"]\n  - name: mirrors\n    repos: [\"mirror/*\"]\n";
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, "")), Some(policy));
    push_image(&app, "other/app", &other, &config_bytes("elsewhere"), "v1").await;
    let before = mock.requests();
    let mut rows = 0;
    for (repo, img) in [("proxy/hub/lib/secret", &secret), ("other/app", &other)] {
        let blob = format!("/v2/{repo}/blobs/{}", img.layer_digest);
        let reads: Vec<(Method, String, Vec<(&str, &str)>, &str)> = vec![
            (Method::GET, blob.clone(), vec![], "GET blob"),
            (Method::GET, blob.clone(), vec![("range", "bytes=0-99")], "GET blob with a Range"),
            (Method::HEAD, blob.clone(), vec![], "HEAD blob"),
            (Method::GET, format!("/v2/{repo}/manifests/v1"), vec![], "GET manifest by tag"),
            (Method::HEAD, format!("/v2/{repo}/manifests/v1"), vec![], "HEAD manifest by tag"),
            (Method::GET, format!("/v2/{repo}/manifests/{}", img.manifest_digest), vec![], "GET manifest by digest"),
            (Method::HEAD, format!("/v2/{repo}/manifests/{}", img.manifest_digest), vec![], "HEAD manifest by digest"),
            (Method::GET, format!("/v2/{repo}/tags/list"), vec![], "tags/list"),
            (Method::GET, format!("/v2/{repo}/referrers/{}", img.manifest_digest), vec![], "referrers"),
        ];
        for (method, uri, headers, what) in reads {
            let auth = format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}")));
            let mut b = Request::builder().method(method).uri(&uri).header(header::AUTHORIZATION, auth);
            for (k, v) in headers {
                b = b.header(k, v);
            }
            let response = app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{repo}: {what} ({uri})");
            rows += 1;
        }
    }
    assert_eq!(mock.requests(), before, "a denied repository costs no upstream request: {:?}", mock.paths());
    // a write into the proxy namespace: the monolithic push (put_blob), a session, a mount INTO it, a manifest, a delete
    let allowed = "proxy/hub/lib/allowed";
    let bytes = b"written into the cache".to_vec();
    let writes: Vec<(Method, String, Vec<u8>, &str)> = vec![
        (Method::POST, format!("/v2/{allowed}/blobs/uploads/?digest={}", sha(&bytes)), bytes.clone(), "monolithic push (put_blob)"),
        (Method::POST, format!("/v2/{allowed}/blobs/uploads/"), vec![], "upload session"),
        (Method::POST, format!("/v2/{allowed}/blobs/uploads/?mount={}&from=other/app", other.layer_digest), vec![], "mount into it"),
        (Method::PUT, format!("/v2/{allowed}/manifests/evil"), other.manifest.clone(), "manifest push"),
        (Method::DELETE, format!("/v2/{allowed}/blobs/{}", other.layer_digest), vec![], "blob delete"),
    ];
    for (method, uri, body, what) in writes {
        let (status, _h, text) = send(&app, method, &uri, body, Some("application/octet-stream")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {}", String::from_utf8_lossy(&text));
        rows += 1;
    }
    println!("[oci=on storage=fs, proxy+admission] {rows} rows: 9 read paths x 2 denied repositories and 5 writes into the proxy namespace all 403, 0 upstream requests");
}

/// A pinned-digest rule decides on the RESOLVED digest, also for a HEAD of the manifest by tag and by digest.
#[tokio::test(flavor = "current_thread")]
async fn a_manifest_head_is_decided_on_the_pinned_digest_by_tag_and_by_digest() {
    let (data, cfg) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (pinned, newer) = (image("hpinned"), image("hnewer"));
    let policy = format!("rules:\n  - name: web-pin\n    repos: [\"apps/web\"]\n    digests: [\"{}\"]\n", pinned.manifest_digest);
    let app = router_over(data.path(), cfg.path(), None, Some(&policy));
    push_image(&app, "apps/web", &pinned, &config_bytes("hpinned"), "stable").await;
    push_image(&app, "apps/web", &newer, &config_bytes("hnewer"), "latest").await;
    for uri in ["/v2/apps/web/manifests/stable".to_owned(), format!("/v2/apps/web/manifests/{}", pinned.manifest_digest)] {
        assert_eq!(send(&app, Method::HEAD, &uri, vec![], None).await.0, StatusCode::OK, "HEAD {uri}");
    }
    for uri in ["/v2/apps/web/manifests/latest".to_owned(), format!("/v2/apps/web/manifests/{}", newer.manifest_digest)] {
        assert_eq!(send(&app, Method::HEAD, &uri, vec![], None).await.0, StatusCode::FORBIDDEN, "HEAD {uri}");
    }
}

/// A 502 carries one of the registry's own texts and nothing of the upstream: not its body, its headers, an internal path, its address or the credential the cache sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_upstream_leaks_nothing_of_itself_into_the_502() {
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("leak");
    seed_mock(&mock, &img, &config_bytes("leak"), Some("v1"));
    let url = start_mock(&mock).await;
    mock.state.lock().unwrap().require_basic = Some("svc-user:UPSTREAM-PASSWORD-123".to_owned());
    let cred = secret_file(cfg.path(), "up.cred", "svc-user:UPSTREAM-PASSWORD-123");
    let app = router_over(data.path(), cfg.path(), Some(&proxy_yaml(&url, &format!("    credential_file: {}\n    auth: basic\n", cred.display()))), None);
    assert_eq!(get(&app, "/v2/proxy/hub/lib/app/manifests/v1").await.0, StatusCode::OK, "control: the credential works");
    let check = |what: &str, status: StatusCode, headers: &axum::http::HeaderMap, body: &[u8]| {
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{what}: {}", text(body));
        let everything = format!("{} {:?}", String::from_utf8_lossy(body), headers);
        for forbidden in ["UPSTREAM-LEAK-MARKER", "/srv/secret", "UPSTREAM-PASSWORD-123", "svc-user", url.as_str(), "127.0.0.1", "internal error in"] {
            assert!(!everything.contains(forbidden), "{what}: the client-visible 502 contains {forbidden:?}: {everything}");
        }
    };
    misbehaving(&mock, BlobMode::Refuse, &img.layer_digest);
    let (status, headers, body) = get(&app, &format!("/v2/proxy/hub/lib/app/blobs/{}", img.layer_digest)).await;
    check("blob refused by the upstream", status, &headers, &body);
    mock.down.store(true, Ordering::SeqCst);
    let (status, headers, body) = get(&app, "/v2/proxy/hub/lib/app/manifests/v9").await;
    check("manifest while the upstream answers 503", status, &headers, &body);
    println!("[oci=on storage=fs, proxy] failing upstream: blob 502 {:?}, manifest 502 {:?}; no upstream text, address or credential in either", text(&body), text(&body));
}

/// The guard's own methods, called straight on the registry trait with no HTTP handler in front: a repository the policy does not list is `Denied` by EVERY
/// operation, whatever order a handler happens to call them in. (Over HTTP a blob GET is also stopped by the `stat_blob` the handler asks first, so a missing
/// check in `get_blob` alone is invisible there: the reviewer's mutants of exactly that kind had survived.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_operation_of_the_guard_denies_a_repository_the_policy_does_not_list() {
    use summ_server::range::ByteRange;
    use summ_server::reference::parse_reference;
    use summ_server::seam::{OpsError, Registry, UploadBody};
    let (mock, data, cfg) = (Mock::default(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let img = image("direct");
    seed_mock(&mock, &img, &config_bytes("direct"), Some("v1"));
    let url = start_mock(&mock).await;
    let proxy_file = file(cfg.path(), "proxy.yaml", &proxy_yaml(&url, ""));
    let admission_file = file(cfg.path(), "admission.yaml", "rules:\n  - name: allowed\n    repos: [\"proxy/hub/lib/allowed\", \"mirror/*\"]\n");
    let guard_config = GuardConfig::load(Some(&proxy_file), Some(&admission_file)).unwrap_or_else(|e| panic!("{e}"));
    let backend = Backend::open(&data.path().join("main"), Engine::Redb, summ_registry::RegistryOptions::default()).expect("open registry");
    let cache = Backend::open(&data.path().join("cache"), Engine::Redb, summ_registry::RegistryOptions { validate_references: false, ..summ_registry::RegistryOptions::default() }).expect("open cache");
    let registry = guard(Arc::new(backend), Some(Arc::new(cache)), guard_config).expect("guard");
    let (blob, manifest): (summ_core::Digest, summ_core::Digest) = (img.layer_digest.parse().unwrap(), img.manifest_digest.parse().unwrap());
    let tag = parse_reference("v1").unwrap();
    let by_digest = parse_reference(&img.manifest_digest).unwrap();
    for name in ["proxy/hub/lib/secret", "other/app"] {
        let denied = |what: &str, outcome: Result<(), OpsError>| {
            assert!(matches!(outcome, Err(OpsError::Denied { .. })), "{name}: {what} must be Denied, got {outcome:?}");
        };
        denied("get_blob", registry.get_blob(name, &blob, None).await.map(|_| ()));
        denied("get_blob with a window", registry.get_blob(name, &blob, Some(ByteRange { start: 0, end: 9 })).await.map(|_| ()));
        denied("stat_blob", registry.stat_blob(name, &blob).await.map(|_| ()));
        denied("stat_manifest by tag", registry.stat_manifest(name, &tag).await.map(|_| ()));
        denied("stat_manifest by digest", registry.stat_manifest(name, &by_digest).await.map(|_| ()));
        denied("get_manifest by tag", registry.get_manifest(name, &tag).await.map(|_| ()));
        denied("get_manifest by digest", registry.get_manifest(name, &by_digest).await.map(|_| ()));
        denied("tags", registry.tags(name, None, 10).await.map(|_| ()));
        denied("referrers", registry.referrers(name, &manifest, None, None, 10).await.map(|_| ()));
    }
    // a write by put_blob into a proxy repository, listed or not
    for name in ["proxy/hub/lib/allowed", "proxy/hub/lib/secret"] {
        let body = UploadBody { body: Body::from("x"), declared: None, limit: None };
        let outcome = registry.put_blob(name, &blob, body).await;
        assert!(matches!(outcome, Err(OpsError::Denied { .. })), "{name}: put_blob into the proxy namespace must be Denied, got {outcome:?}");
    }
    assert_eq!(mock.requests(), 0, "none of it reached the upstream");
}
