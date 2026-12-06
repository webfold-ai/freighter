//! `freighter sync` against the real Freighter router (flag `oci` ON, storage=fs, metadata=redb test engine) as the destination
//! and an in-process mock upstream registry, one test per behaviour and per hostile-value class.
//!
//! Run with `cargo test -p freighter-server --features oci-test-engine --test oci_sync`.
#![cfg(feature = "oci-test-engine")]

pub mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderValue, Method, Request, Response, StatusCode};
use axum::Router;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use common::{MockIndexProvider, MockStorageProvider, ServiceStateBuilder};
use freighter_api_types::ownership::response::ListedOwner;
use freighter_auth::{AuthError, AuthProvider, AuthResult};
use freighter_oci_sync::{parse_config, run, summary_lines, validate, RunResult, ShutdownSignal};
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

// ------------------------------------------------------------------------------------------------------ the destination

/// Every request the destination saw: `METHOD path`.
type Log = Arc<Mutex<Vec<String>>>;

struct Dest {
    app: Router,
    url: String,
    log: Log,
    _dir: tempfile::TempDir,
}

async fn count_requests(State(log): State<Log>, req: Request<Body>, next: axum::middleware::Next) -> Response<Body> {
    log.lock().unwrap().push(format!("{} {}", req.method(), req.uri().path()));
    next.run(req).await
}

async fn start_dest() -> Dest {
    let dir = tempfile::tempdir().unwrap();
    let state = ServiceStateBuilder::default();
    let config = state.config.clone();
    let registry: Arc<dyn summ_server::seam::Registry> =
        Arc::new(Backend::open(dir.path(), Engine::Redb, summ_registry::RegistryOptions::default()).expect("open registry"));
    let app = router_with(
        config,
        Box::new(MockIndexProvider::default()),
        Box::new(MockStorageProvider),
        Box::new(TestAuth),
        |state| oci::from_parts(registry, state),
    );
    let log: Log = Arc::default();
    let counted = app.clone().layer(axum::middleware::from_fn_with_state(log.clone(), count_requests));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, counted.into_make_service()).await.unwrap();
    });
    Dest { app, url, log, _dir: dir }
}

impl Dest {
    async fn status(&self, method: Method, uri: &str) -> StatusCode {
        let auth = format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}")));
        let req = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, auth).body(Body::empty()).unwrap();
        self.app.clone().oneshot(req).await.unwrap().status()
    }

    async fn head_manifest_digest(&self, repo: &str, reference: &str) -> Option<String> {
        let auth = format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}")));
        let req = Request::builder()
            .method(Method::HEAD)
            .uri(format!("/v2/{repo}/manifests/{reference}"))
            .header(header::AUTHORIZATION, auth)
            .header(header::ACCEPT, "application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json")
            .body(Body::empty())
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        if resp.status() != StatusCode::OK {
            return None;
        }
        resp.headers().get("docker-content-digest").and_then(|v| v.to_str().ok()).map(str::to_owned)
    }

    /// Requests that can change the destination.
    fn mutations(&self) -> usize {
        self.log.lock().unwrap().iter().filter(|l| !l.starts_with("GET ") && !l.starts_with("HEAD ")).count()
    }

    fn requests(&self) -> usize {
        self.log.lock().unwrap().len()
    }

    fn mark(&self) -> usize {
        self.log.lock().unwrap().len()
    }

    fn since(&self, mark: usize) -> Vec<String> {
        self.log.lock().unwrap()[mark..].to_vec()
    }
}

// ------------------------------------------------------------------------------------------------------ the mock upstream

#[derive(Clone)]
struct Blob {
    digest: String,
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct Manifest {
    digest: String,
    media_type: &'static str,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct MockState {
    manifests: BTreeMap<String, Manifest>, // by digest
    tags: BTreeMap<String, String>,        // tag -> manifest digest
    blobs: BTreeMap<String, Vec<u8>>,      // by digest
    listed_tags: Vec<String>,              // what /tags/list returns (may be hostile)
    tamper_blob: Option<String>,           // serve other bytes for this blob digest
    tamper_manifest: bool,                 // serve other bytes for every manifest
    require_basic: Option<String>,         // "user:password" required
    rate_limit_once: bool,                 // first manifest GET answers 429 Retry-After: 1
    stall: bool,                           // never answer a manifest GET
    endless_manifest: bool,                // a manifest GET answers 512 MiB with no Content-Length
    oversize_declared: bool,               // a manifest GET declares (and sends) 5 MiB
}

#[derive(Clone, Default)]
struct Mock {
    state: Arc<Mutex<MockState>>,
    log: Log,
    served_429: Arc<AtomicU32>,
}

fn oci_manifest(config: &Blob, layers: &[&Blob]) -> Manifest {
    let layers_json: Vec<String> = layers
        .iter()
        .map(|l| format!(r#"{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}","size":{}}}"#, l.digest, l.bytes.len()))
        .collect();
    let json = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{}]}}"#,
        config.digest,
        config.bytes.len(),
        layers_json.join(",")
    );
    let bytes = json.into_bytes();
    Manifest { digest: sha(&bytes), media_type: "application/vnd.oci.image.manifest.v1+json", bytes }
}

fn raw_manifest(json: String) -> Manifest {
    let bytes = json.into_bytes();
    Manifest { digest: sha(&bytes), media_type: "application/vnd.oci.image.manifest.v1+json", bytes }
}

fn blob(seed: &str, len: usize) -> Blob {
    let mut bytes = Vec::with_capacity(len);
    let mut h = Sha256::digest(seed.as_bytes()).to_vec();
    while bytes.len() < len {
        bytes.extend_from_slice(&h);
        h = Sha256::digest(&h).to_vec();
    }
    bytes.truncate(len);
    Blob { digest: sha(&bytes), bytes }
}

impl Mock {
    fn add_blob(&self, b: &Blob) {
        self.state.lock().unwrap().blobs.insert(b.digest.clone(), b.bytes.clone());
    }

    fn add_manifest(&self, m: &Manifest, tag: Option<&str>) {
        let mut s = self.state.lock().unwrap();
        s.manifests.insert(m.digest.clone(), m.clone());
        if let Some(t) = tag {
            s.tags.insert(t.to_owned(), m.digest.clone());
        }
    }

    fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

fn plain(status: StatusCode, body: Vec<u8>) -> Response<Body> {
    Response::builder().status(status).body(Body::from(body)).unwrap()
}

async fn mock_handler(State(mock): State<Mock>, req: Request<Body>) -> Response<Body> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    mock.log.lock().unwrap().push(format!("{method} {path}"));
    let (require_basic, stall) = {
        let s = mock.state.lock().unwrap();
        (s.require_basic.clone(), s.stall)
    };
    if let Some(pair) = require_basic {
        let want = format!("Basic {}", STANDARD.encode(pair));
        let got = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
        if got != want {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(header::WWW_AUTHENTICATE, r#"Basic realm="mock""#)
                .body(Body::empty())
                .unwrap();
        }
    }
    let _ = to_bytes(req.into_body(), 1 << 20).await;
    if path == "/v2/" || path == "/v2" {
        return plain(StatusCode::OK, Vec::new());
    }
    let Some(rest) = path.strip_prefix("/v2/") else { return plain(StatusCode::NOT_FOUND, Vec::new()) };
    if let Some((_name, reference)) = rest.rsplit_once("/manifests/") {
        if stall && method == Method::GET {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        if method == Method::GET && mock.state.lock().unwrap().rate_limit_once && mock.served_429.fetch_add(1, Ordering::SeqCst) == 0 {
            return Response::builder().status(StatusCode::TOO_MANY_REQUESTS).header("retry-after", "1").body(Body::empty()).unwrap();
        }
        {
            let (endless, oversize) = {
                let s = mock.state.lock().unwrap();
                (s.endless_manifest, s.oversize_declared)
            };
            if method == Method::GET && endless {
                let chunks = (0..8192).map(|_| Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'{'; 65_536])));
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.oci.image.manifest.v1+json")
                    .body(Body::from_stream(tokio_stream::iter(chunks)))
                    .unwrap();
            }
            if method == Method::GET && oversize {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.oci.image.manifest.v1+json")
                    .header(header::CONTENT_LENGTH, 5 * 1024 * 1024)
                    .body(Body::from(vec![b'{'; 5 * 1024 * 1024]))
                    .unwrap();
            }
        }
        let s = mock.state.lock().unwrap();
        let digest = if reference.starts_with("sha256:") { Some(reference.to_owned()) } else { s.tags.get(reference).cloned() };
        let Some(m) = digest.and_then(|d| s.manifests.get(&d).cloned()) else { return plain(StatusCode::NOT_FOUND, Vec::new()) };
        let mut bytes = m.bytes.clone();
        if s.tamper_manifest && !bytes.is_empty() {
            let last = bytes.len() - 1;
            bytes[last] = if bytes[last] == b'}' { b' ' } else { b'}' };
        }
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, m.media_type)
            .header("docker-content-digest", HeaderValue::from_str(&m.digest).unwrap())
            .header(header::CONTENT_LENGTH, bytes.len());
        if method == Method::HEAD {
            builder = builder.header(header::CONTENT_LENGTH, bytes.len());
            return builder.body(Body::empty()).unwrap();
        }
        return builder.body(Body::from(bytes)).unwrap();
    }
    if let Some((_name, digest)) = rest.rsplit_once("/blobs/") {
        let s = mock.state.lock().unwrap();
        let Some(bytes) = s.blobs.get(digest).cloned() else { return plain(StatusCode::NOT_FOUND, Vec::new()) };
        let mut bytes = bytes;
        if s.tamper_blob.as_deref() == Some(digest) && !bytes.is_empty() {
            bytes[0] ^= 0xff;
        }
        let builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header("docker-content-digest", HeaderValue::from_str(digest).unwrap())
            .header(header::CONTENT_LENGTH, bytes.len());
        if method == Method::HEAD {
            return builder.body(Body::empty()).unwrap();
        }
        return builder.body(Body::from(bytes)).unwrap();
    }
    if rest.ends_with("/tags/list") {
        let s = mock.state.lock().unwrap();
        let name = rest.trim_end_matches("/tags/list");
        let body = serde_json::json!({"name": name, "tags": s.listed_tags}).to_string();
        return Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, "application/json").body(Body::from(body)).unwrap();
    }
    plain(StatusCode::NOT_FOUND, Vec::new())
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

// ------------------------------------------------------------------------------------------------------ the sync driver

fn secret_file(dir: &std::path::Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path.to_string_lossy().into_owned()
}

struct Setup {
    dest: Dest,
    mock: Mock,
    mock_url: String,
    dir: tempfile::TempDir,
}

async fn setup() -> Setup {
    Setup { dest: start_dest().await, mock: Mock::default(), mock_url: String::new(), dir: tempfile::tempdir().unwrap() }.with_mock().await
}

impl Setup {
    async fn with_mock(mut self) -> Self {
        self.mock_url = start_mock(&self.mock).await;
        self
    }

    /// A config with the given mappings (YAML list items), the destination token `token`, and an optional source credential.
    fn config(&self, token: &str, source_credential: Option<&str>, mappings: &str, extra_source: &str) -> String {
        let dest_cred = secret_file(self.dir.path(), "dest-cred", &format!("{token}\n"));
        let source_cred = source_credential
            .map(|c| format!("    credential_file: {}\n    auth: basic\n", secret_file(self.dir.path(), "src-cred", &format!("{c}\n"))))
            .unwrap_or_default();
        format!(
            "destination:\n  url: {}\n  username: ci\n  credential_file: {dest_cred}\nsources:\n  up:\n    url: {}\n{source_cred}{extra_source}mappings:\n{mappings}",
            self.dest.url, self.mock_url
        )
    }

    async fn run(&self, config_text: &str) -> RunResult {
        let validated = validate(parse_config(config_text).unwrap_or_else(|e| panic!("{e}\n{config_text}"))).unwrap_or_else(|e| panic!("{e}"));
        let shutdown = ShutdownSignal::new();
        run(validated, &shutdown).await.expect("the run starts")
    }
}

fn pin_mapping(target: &str, digest: &str, tag: &str) -> String {
    format!("  - source: up\n    repo: lib/app\n    target: {target}\n    pins:\n      - digest: {digest}\n        tag: {tag}\n")
}

fn standard_image(mock: &Mock) -> (Manifest, Vec<Blob>) {
    let config = blob("config", 300);
    let layer1 = blob("layer-one", 200_000);
    let layer2 = blob("layer-two", 90_000);
    for b in [&config, &layer1, &layer2] {
        mock.add_blob(b);
    }
    let m = oci_manifest(&config, &[&layer1, &layer2]);
    mock.add_manifest(&m, Some("v1"));
    (m, vec![config, layer1, layer2])
}

// ------------------------------------------------------------------------------------------------------ the tests

#[tokio::test(flavor = "current_thread")]
async fn a_pinned_image_is_mirrored_with_equal_digests_and_a_second_run_transfers_nothing() {
    let s = setup().await;
    let (m, blobs) = standard_image(&s.mock);
    let cfg = s.config(TOKEN, None, &pin_mapping("mirror/app", &m.digest, "v1"), "");

    let first = s.run(&cfg).await;
    for line in summary_lines(&first) {
        println!("[oci=on storage=fs] {line}");
    }
    assert_eq!(first.exit_code(), 0, "{:?}", summary_lines(&first));
    assert!(first.pin_failures.is_empty());
    assert_eq!(first.report.stats.images_synced, 1);
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await.as_deref(), Some(m.digest.as_str()), "manifest digest equal");
    assert_eq!(s.dest.head_manifest_digest("mirror/app", &m.digest).await.as_deref(), Some(m.digest.as_str()), "and by digest");
    for b in &blobs {
        assert_eq!(s.dest.status(Method::HEAD, &format!("/v2/mirror/app/blobs/{}", b.digest)).await, StatusCode::OK, "blob {}", b.digest);
    }
    let expected_bytes: usize = blobs.iter().map(|b| b.bytes.len()).sum();
    assert_eq!(first.report.stats.bytes_transferred as usize, expected_bytes, "every layer and the config crossed once");

    let dest_mark = s.dest.mark();
    let source_before = s.mock.requests().len();
    let second = s.run(&cfg).await;
    for line in summary_lines(&second) {
        println!("[oci=on storage=fs, second run] {line}");
    }
    assert_eq!(second.exit_code(), 0);
    assert_eq!(second.report.stats.bytes_transferred, 0, "a second run moves no bytes");
    assert_eq!(second.report.stats.blobs_transferred, 0);
    assert_eq!(second.report.stats.images_skipped, 1);
    let dest_requests = s.dest.since(dest_mark);
    let source_requests = s.mock.requests().len() - source_before;
    println!("[oci=on storage=fs, second run] destination requests={} {:?}; source requests={}", dest_requests.len(), dest_requests, source_requests);
    assert!(dest_requests.iter().all(|r| r.starts_with("HEAD ") || r.starts_with("GET ")), "the second run writes nothing: {dest_requests:?}");
    assert_eq!(source_requests, 0, "a pinned image the destination already holds does not contact the source");
}

#[tokio::test(flavor = "current_thread")]
async fn a_multi_arch_index_and_a_second_repository_use_dedup_and_mount() {
    let s = setup().await;
    let shared = blob("shared-layer", 150_000);
    let amd_cfg = blob("amd-config", 200);
    let arm_cfg = blob("arm-config", 210);
    let amd_only = blob("amd-only", 50_000);
    let arm_only = blob("arm-only", 60_000);
    for b in [&shared, &amd_cfg, &arm_cfg, &amd_only, &arm_only] {
        s.mock.add_blob(b);
    }
    let amd = oci_manifest(&amd_cfg, &[&shared, &amd_only]);
    let arm = oci_manifest(&arm_cfg, &[&shared, &arm_only]);
    s.mock.add_manifest(&amd, None);
    s.mock.add_manifest(&arm, None);
    let index = Manifest {
        digest: String::new(),
        media_type: "application/vnd.oci.image.index.v1+json",
        bytes: format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{},"platform":{{"architecture":"amd64","os":"linux"}}}},{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{},"platform":{{"architecture":"arm64","os":"linux"}}}}]}}"#,
            amd.digest, amd.bytes.len(), arm.digest, arm.bytes.len()
        )
        .into_bytes(),
    };
    let index = Manifest { digest: sha(&index.bytes), ..index };
    s.mock.add_manifest(&index, Some("multi"));

    // two destination repositories from the same pinned index in ONE run: the second reuses what the first stored
    let mappings = format!("{}{}", pin_mapping("mirror/a", &index.digest, "multi"), pin_mapping("mirror/b", &index.digest, "multi"));
    let result = s.s_run(&mappings).await;
    for line in summary_lines(&result) {
        println!("[oci=on storage=fs, multi-arch, two repos] {line}");
    }
    assert_eq!(result.exit_code(), 0, "{:?}", summary_lines(&result));
    for repo in ["mirror/a", "mirror/b"] {
        assert_eq!(s.dest.head_manifest_digest(repo, "multi").await.as_deref(), Some(index.digest.as_str()), "{repo}: the index digest is equal");
        for child in [&amd, &arm] {
            assert_eq!(s.dest.head_manifest_digest(repo, &child.digest).await.as_deref(), Some(child.digest.as_str()), "{repo}: child {}", child.digest);
        }
    }
    let total_unique: usize = [&shared, &amd_cfg, &arm_cfg, &amd_only, &arm_only].iter().map(|b| b.bytes.len()).sum();
    let stats = &result.report.stats;
    println!(
        "[oci=on storage=fs, multi-arch, two repos] unique bytes={total_unique} bytes_transferred={} blobs transferred={} skipped={} mounted={}",
        stats.bytes_transferred, stats.blobs_transferred, stats.blobs_skipped, stats.blobs_mounted
    );
    assert!(stats.bytes_transferred as usize <= total_unique, "no blob crossed twice");
    assert!(stats.blobs_skipped + stats.blobs_mounted > 0, "the second repository and the shared layer were not re-transferred");
}

impl Setup {
    /// Run with default credentials and the given mapping list.
    async fn s_run(&self, mappings: &str) -> RunResult {
        let cfg = self.config(TOKEN, None, mappings, "");
        self.run(&cfg).await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_tampered_blob_is_refused_by_digest_and_the_tag_never_moves() {
    let s = setup().await;
    let (m, blobs) = standard_image(&s.mock);
    s.mock.state.lock().unwrap().tamper_blob = Some(blobs[1].digest.clone());
    let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
    for line in summary_lines(&result) {
        println!("[oci=on storage=fs, tampered blob] {line}");
    }
    assert_ne!(result.exit_code(), 0);
    assert_eq!(result.report.stats.images_failed, 1);
    assert!(!result.pin_failures.is_empty(), "the pin did not verify");
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None, "the tag did not move");
    assert_eq!(s.dest.head_manifest_digest("mirror/app", &m.digest).await, None, "no manifest by digest either");
    assert_eq!(s.dest.status(Method::HEAD, &format!("/v2/mirror/app/blobs/{}", blobs[1].digest)).await, StatusCode::NOT_FOUND, "the tampered blob is not stored");
}

#[tokio::test(flavor = "current_thread")]
async fn a_tampered_manifest_is_refused_before_anything_is_written() {
    let s = setup().await;
    let (m, _blobs) = standard_image(&s.mock);
    s.mock.state.lock().unwrap().tamper_manifest = true;
    let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
    assert_ne!(result.exit_code(), 0);
    assert_eq!(s.dest.mutations(), 0, "zero writes at the destination: {:?}", s.dest.since(0));
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None);
}

#[tokio::test(flavor = "current_thread")]
async fn hostile_digests_in_a_source_manifest_are_refused_with_no_side_effects() {
    let hostile = [
        ("path traversal in the algorithm", "../../x:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned()),
        ("sha512", format!("sha512:{}", "ab".repeat(64))),
        ("short hex", "sha256:abcd".to_owned()),
        ("path after the hex", format!("sha256:{}/../../evil", "ab".repeat(32))),
        ("a slash in the algorithm", format!("sha256/..:{}", "ab".repeat(32))),
        ("a query in the digest", format!("sha256:{}?x=1", "ab".repeat(32))),
    ];
    for (class, bad) in hostile {
        let s = setup().await;
        let config = blob("c", 100);
        let layer = blob("l", 100);
        s.mock.add_blob(&config);
        s.mock.add_blob(&layer);
        let json = format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":100}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}","size":100}}]}}"#,
            config.digest, bad
        );
        let m = raw_manifest(json);
        s.mock.add_manifest(&m, Some("v1"));
        let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
        assert_ne!(result.exit_code(), 0, "{class}: must fail");
        assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None, "{class}: no tag");
        let dest_paths = s.dest.since(0);
        assert!(dest_paths.iter().all(|r| !r.contains("..") && !r.contains('?')), "{class}: a hostile value reached the destination: {dest_paths:?}");
        let source_paths = s.mock.requests();
        assert!(source_paths.iter().all(|r| !r.contains("..") && !r.contains("evil") && !r.contains('?')), "{class}: a hostile value reached a request path at the source: {source_paths:?}");
        assert!(
            s.dest.since(0).iter().all(|r| !r.starts_with("PUT /v2/mirror/app/manifests/")),
            "{class}: no manifest was written at the destination"
        );
        println!("[oci=on storage=fs, hostile digest: {class}] refused; destination requests={} mutations={}", s.dest.requests(), s.dest.mutations());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn hostile_tag_names_from_a_source_listing_are_dropped_and_counted() {
    let s = setup().await;
    let (m, _blobs) = standard_image(&s.mock);
    s.mock.state.lock().unwrap().listed_tags = vec![
        "v1".to_owned(),
        "../../etc/passwd".to_owned(),
        "a/b".to_owned(),
        "-bad".to_owned(),
        "t".repeat(200),
        "x y".to_owned(),
        "%2e%2e".to_owned(),
    ];
    let mapping = "  - source: up\n    repo: lib/app\n    target: mirror/app\n    filter:\n      glob: [\"*\"]\n".to_owned();
    let result = s.s_run(&mapping).await;
    for line in summary_lines(&result) {
        println!("[oci=on storage=fs, hostile tag listing] {line}");
    }
    assert_eq!(result.refused_source_tags, 6, "six hostile names dropped");
    assert_eq!(result.exit_code(), 0, "the one valid tag still syncs: {:?}", summary_lines(&result));
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await.as_deref(), Some(m.digest.as_str()));
    let source_paths = s.mock.requests();
    assert!(source_paths.iter().all(|r| !r.contains("..") && !r.contains("passwd") && !r.contains("%2e")), "{source_paths:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_wrong_destination_credential_fails_and_changes_nothing() {
    let s = setup().await;
    let (m, _blobs) = standard_image(&s.mock);
    let cfg = s.config("fr1_definitely-wrong", None, &pin_mapping("mirror/app", &m.digest, "v1"), "");
    let result = s.run(&cfg).await;
    for line in summary_lines(&result) {
        println!("[oci=on storage=fs, wrong destination credential] {line}");
    }
    assert_ne!(result.exit_code(), 0);
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None);
    assert!(s.dest.since(0).iter().filter(|r| !r.starts_with("HEAD")).count() <= 8, "bounded attempts: {:?}", s.dest.since(0));
}

#[tokio::test(flavor = "current_thread")]
async fn a_source_credential_is_sent_and_a_wrong_one_fails_without_touching_the_destination() {
    let s = setup().await;
    let (m, _blobs) = standard_image(&s.mock);
    s.mock.state.lock().unwrap().require_basic = Some("puller:s3cret-pass".to_owned());
    let good = s.config(TOKEN, Some("puller:s3cret-pass"), &pin_mapping("mirror/app", &m.digest, "v1"), "");
    let ok = s.run(&good).await;
    assert_eq!(ok.exit_code(), 0, "{:?}", summary_lines(&ok));
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await.as_deref(), Some(m.digest.as_str()));

    let s2 = setup().await;
    let (m2, _b) = standard_image(&s2.mock);
    s2.mock.state.lock().unwrap().require_basic = Some("puller:s3cret-pass".to_owned());
    let bad = s2.config(TOKEN, Some("puller:wrong-password"), &pin_mapping("mirror/app", &m2.digest, "v1"), "");
    let failed = s2.run(&bad).await;
    assert_ne!(failed.exit_code(), 0);
    assert_eq!(s2.dest.mutations(), 0, "the wrong source credential wrote nothing at the destination");
    // the credential never appears in anything the run printed
    let printed = summary_lines(&failed).join("\n");
    assert!(!printed.contains("wrong-password") && !printed.contains("s3cret-pass"), "{printed}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_rate_limited_source_is_retried_after_retry_after() {
    let s = setup().await;
    let (m, _blobs) = standard_image(&s.mock);
    s.mock.state.lock().unwrap().rate_limit_once = true;
    let started = Instant::now();
    let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
    let elapsed = started.elapsed();
    println!("[oci=on storage=fs, 429 once with Retry-After: 1] elapsed={elapsed:?}; {:?}", summary_lines(&result).last());
    assert_eq!(result.exit_code(), 0, "{:?}", summary_lines(&result));
    assert!(elapsed >= Duration::from_secs(1), "the run waited out Retry-After: {elapsed:?}");
    assert!(s.mock.served_429.load(Ordering::SeqCst) >= 2, "the manifest GET was retried");
}

#[tokio::test(flavor = "current_thread")]
async fn the_time_limit_stops_a_run_against_a_source_that_never_answers() {
    let s = setup().await;
    let (m, _blobs) = standard_image(&s.mock);
    s.mock.state.lock().unwrap().stall = true;
    let mapping = pin_mapping("mirror/app", &m.digest, "v1");
    let cfg = s.config(TOKEN, None, &mapping, "").replace("mappings:\n", "options:\n  timeout_secs: 1\nmappings:\n");
    let started = Instant::now();
    let result = s.run(&cfg).await;
    let elapsed = started.elapsed();
    println!("[oci=on storage=fs, stalled source, timeout_secs=1] returned after {elapsed:?}; exit={}", result.exit_code());
    assert!(elapsed < Duration::from_secs(60), "the run returned: {elapsed:?}");
    assert_ne!(result.exit_code(), 0);
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None);
}

// ------------------------------------------------------------------------------------------------------ review of #13: bounds and the engine's own checks

/// Reset the kernel's peak-RSS counter of this process (`/proc/self/clear_refs`, "5") and read it back: the high-water mark since the reset, in KiB.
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

/// An OCI manifest of EXACTLY `total` bytes (padded through an annotation) over the given config and layer descriptors.
fn padded_manifest(config: &Blob, layer: &Blob, total: usize) -> Manifest {
    let build = |pad: usize| {
        format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}","size":{}}}],"annotations":{{"pad":"{}"}}}}"#,
            config.digest,
            config.bytes.len(),
            layer.digest,
            layer.bytes.len(),
            "x".repeat(pad)
        )
        .into_bytes()
    };
    let base = build(0).len();
    let bytes = build(total - base);
    assert_eq!(bytes.len(), total);
    Manifest { digest: sha(&bytes), media_type: "application/vnd.oci.image.manifest.v1+json", bytes }
}

const CAP: usize = 4 * 1024 * 1024;

#[tokio::test(flavor = "current_thread")]
async fn a_manifest_over_the_cap_is_refused_by_declared_length_and_by_streaming_and_at_the_cap_is_read() {
    // exactly at the cap: read, parsed and synced; one byte over: refused with a named error and nothing written
    for (total, expect_ok) in [(CAP, true), (CAP + 1, false)] {
        let s = setup().await;
        let (config, layer) = (blob("pad-config", 100), blob("pad-layer", 1000));
        s.mock.add_blob(&config);
        s.mock.add_blob(&layer);
        let m = padded_manifest(&config, &layer, total);
        s.mock.add_manifest(&m, Some("v1"));
        let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
        let lines = summary_lines(&result).join("\n");
        println!("[oci=on storage=fs, manifest of {total} bytes] exit={} {}", result.exit_code(), lines.lines().next().unwrap_or(""));
        if expect_ok {
            assert_eq!(result.exit_code(), 0, "a manifest of exactly the cap is read: {lines}");
            assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await.as_deref(), Some(m.digest.as_str()));
        } else {
            assert_ne!(result.exit_code(), 0);
            assert!(lines.contains("larger than") || lines.contains("too large") || lines.contains("exceed") || lines.contains("answer"), "a named error: {lines}");
            assert_eq!(s.dest.mutations(), 0, "nothing written at the destination: {:?}", s.dest.since(0));
            assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None);
        }
    }

    // declared over the cap (Content-Length 5 MiB): refused before any body byte is read
    let s = setup().await;
    let (config, layer) = (blob("c2", 100), blob("l2", 1000));
    s.mock.add_blob(&config);
    s.mock.add_blob(&layer);
    let m = oci_manifest(&config, &[&layer]);
    s.mock.add_manifest(&m, Some("v1"));
    s.mock.state.lock().unwrap().oversize_declared = true;
    let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
    assert_ne!(result.exit_code(), 0);
    assert_eq!(s.dest.mutations(), 0);
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None);

    // no Content-Length and an endless body (512 MiB offered): reading stops at the cap, memory stays bounded, the tag never moves
    let s = setup().await;
    let m = oci_manifest(&config, &[&layer]);
    s.mock.add_manifest(&m, Some("v1"));
    s.mock.state.lock().unwrap().endless_manifest = true;
    reset_peak();
    let before = peak_kib();
    let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
    let after = peak_kib();
    println!("[oci=on storage=fs, endless manifest] exit={} peak RSS {before} -> {after} KiB (cap {} KiB)", result.exit_code(), CAP / 1024);
    assert_ne!(result.exit_code(), 0);
    assert!(after.saturating_sub(before) < 96 * 1024, "RSS grew by {} KiB reading an endless manifest", after.saturating_sub(before));
    assert_eq!(s.dest.mutations(), 0);
    assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None);
}

#[tokio::test(flavor = "current_thread")]
async fn a_blob_that_does_not_carry_the_bytes_its_descriptor_declares_is_refused() {
    // the digest is right for the bytes, but the descriptor declares another size: too small (the source sends more) and too large (it sends fewer)
    for (class, declared_delta) in [("descriptor smaller than the blob", -1000i64), ("descriptor larger than the blob", 5000i64)] {
        let s = setup().await;
        let config = blob("size-config", 200);
        let layer = blob("size-layer", 200_000);
        s.mock.add_blob(&config);
        s.mock.add_blob(&layer);
        let declared = (layer.bytes.len() as i64 + declared_delta) as usize;
        let json = format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}","size":{declared}}}]}}"#,
            config.digest,
            config.bytes.len(),
            layer.digest
        );
        let m = raw_manifest(json);
        s.mock.add_manifest(&m, Some("v1"));
        let result = s.s_run(&pin_mapping("mirror/app", &m.digest, "v1")).await;
        let lines = summary_lines(&result).join("\n");
        println!("[oci=on storage=fs, {class}] exit={} {}", result.exit_code(), lines.lines().next().unwrap_or(""));
        assert_ne!(result.exit_code(), 0, "{class}: {lines}");
        assert!(lines.contains("descriptor declares"), "{class}: a named error: {lines}");
        assert_eq!(s.dest.head_manifest_digest("mirror/app", "v1").await, None, "{class}: the tag never moves");
        assert_eq!(s.dest.status(Method::HEAD, &format!("/v2/mirror/app/blobs/{}", layer.digest)).await, StatusCode::NOT_FOUND, "{class}: nothing stored");
    }
}

// ---- a lax destination: accepts whatever it is sent, so the ENGINE's own checks are what the rows below test

#[derive(Default)]
struct LaxState {
    blobs: std::collections::BTreeSet<String>,
    manifests: BTreeMap<String, (String, Vec<u8>)>, // reference (tag or digest) -> (digest, bytes)
    fail_blob_put: Option<String>,                  // a blob digest whose PUT answers 500
    lie_digest: Option<String>,                     // the digest every manifest HEAD reports
}

#[derive(Clone, Default)]
struct Lax {
    state: Arc<Mutex<LaxState>>,
    log: Log,
}

async fn lax_handler(State(lax): State<Lax>, req: Request<Body>) -> Response<Body> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().unwrap_or("").to_owned();
    lax.log.lock().unwrap().push(format!("{method} {path}"));
    let body = to_bytes(req.into_body(), 64 << 20).await.unwrap_or_default().to_vec();
    let empty = |status: StatusCode| Response::builder().status(status).body(Body::empty()).unwrap();
    if path == "/v2/" {
        return empty(StatusCode::OK);
    }
    let Some(rest) = path.strip_prefix("/v2/") else { return empty(StatusCode::NOT_FOUND) };
    if let Some((_n, digest)) = rest.rsplit_once("/blobs/")
        && !digest.starts_with("uploads")
    {
        if lax.state.lock().unwrap().blobs.contains(digest) {
            return Response::builder().status(StatusCode::OK).header(header::CONTENT_LENGTH, 0).body(Body::empty()).unwrap();
        }
        return empty(StatusCode::NOT_FOUND);
    }
    if rest.ends_with("/blobs/uploads/") {
        let name = rest.trim_end_matches("/blobs/uploads/");
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .header(header::LOCATION, format!("/v2/{name}/blobs/uploads/session1"))
            .body(Body::empty())
            .unwrap();
    }
    if rest.contains("/blobs/uploads/") {
        if method == Method::PUT {
            let digest = query.split('&').find_map(|kv| kv.strip_prefix("digest=")).unwrap_or("").replace("%3A", ":");
            if lax.state.lock().unwrap().fail_blob_put.as_deref() == Some(digest.as_str()) {
                return empty(StatusCode::INTERNAL_SERVER_ERROR);
            }
            lax.state.lock().unwrap().blobs.insert(digest);
            return empty(StatusCode::CREATED);
        }
        return Response::builder().status(StatusCode::ACCEPTED).header(header::LOCATION, path.clone()).body(Body::empty()).unwrap();
    }
    if let Some((_n, reference)) = rest.rsplit_once("/manifests/") {
        if method == Method::PUT {
            let digest = sha(&body);
            let mut s = lax.state.lock().unwrap();
            s.manifests.insert(reference.to_owned(), (digest.clone(), body.clone()));
            s.manifests.insert(digest.clone(), (digest.clone(), body));
            return Response::builder().status(StatusCode::CREATED).header("docker-content-digest", digest).body(Body::empty()).unwrap();
        }
        let s = lax.state.lock().unwrap();
        return match s.manifests.get(reference) {
            Some((digest, bytes)) => {
                let shown = s.lie_digest.clone().unwrap_or_else(|| digest.clone());
                let b = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.oci.image.manifest.v1+json")
                    .header("docker-content-digest", shown)
                    .header(header::CONTENT_LENGTH, bytes.len());
                if method == Method::HEAD { b.body(Body::empty()).unwrap() } else { b.body(Body::from(bytes.clone())).unwrap() }
            }
            None => empty(StatusCode::NOT_FOUND),
        };
    }
    empty(StatusCode::NOT_FOUND)
}

async fn start_lax(lax: &Lax) -> String {
    let app = Router::new().fallback(lax_handler).with_state(lax.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service()).await.unwrap();
    });
    url
}

impl Setup {
    fn config_to(&self, dest_url: &str, mappings: &str) -> String {
        self.config(TOKEN, None, mappings, "").replace(&self.dest.url, dest_url)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_pin_the_destination_does_not_confirm_is_a_failure_even_when_the_engine_says_synced() {
    let s = setup().await;
    let (m, _blobs) = standard_image(&s.mock);
    let lax = Lax::default();
    lax.state.lock().unwrap().lie_digest = Some(format!("sha256:{}", "0".repeat(64)));
    let url = start_lax(&lax).await;
    let result = s.run(&s.config_to(&url, &pin_mapping("mirror/app", &m.digest, "v1"))).await;
    println!("[oci=on storage=fs, lax destination reporting another digest] {:?}", summary_lines(&result).last());
    assert_eq!(result.report.stats.images_synced, 1, "the lax destination accepted everything");
    assert_eq!(result.pin_failures, vec!["mirror/app:v1".to_owned()], "the destination reports a digest that is not the pin");
    assert_eq!(result.exit_code(), 1);
    // control: the same destination telling the truth confirms the pin
    let s2 = setup().await;
    let (m2, _b) = standard_image(&s2.mock);
    let honest = Lax::default();
    let url2 = start_lax(&honest).await;
    let ok = s2.run(&s2.config_to(&url2, &pin_mapping("mirror/app", &m2.digest, "v1"))).await;
    assert!(ok.pin_failures.is_empty(), "{:?}", ok.pin_failures);
    assert_eq!(ok.exit_code(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn after_a_blob_failure_the_engine_itself_never_pushes_the_manifest() {
    let s = setup().await;
    let (m, blobs) = standard_image(&s.mock);
    let lax = Lax::default();
    lax.state.lock().unwrap().fail_blob_put = Some(blobs[1].digest.clone());
    let url = start_lax(&lax).await;
    let result = s.run(&s.config_to(&url, &pin_mapping("mirror/app", &m.digest, "v1"))).await;
    println!("[oci=on storage=fs, lax destination, a blob PUT answers 500] {:?}", summary_lines(&result).last());
    assert_eq!(result.report.stats.images_failed, 1);
    assert_ne!(result.exit_code(), 0);
    let manifest_puts = lax.log.lock().unwrap().iter().filter(|l| l.starts_with("PUT ") && l.contains("/manifests/")).count();
    assert_eq!(manifest_puts, 0, "the engine pushed a manifest after a blob failed: {:?}", lax.log.lock().unwrap());
}
