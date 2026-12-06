//! The registry talks to blob storage only through `summ_storage::BlobBackend`: the real Freighter router (flag `oci` ON, storage=fs,
//! metadata=redb test engine) over a registry whose blob backend is a recording wrapper around the filesystem store.
//!
//! Run with `cargo test -p freighter-server --features oci-test-engine --test oci_blob_seam`.
#![cfg(feature = "oci-test-engine")]

pub mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use common::{MockIndexProvider, MockStorageProvider, ServiceStateBuilder};
use freighter_api_types::ownership::response::ListedOwner;
use freighter_auth::{AuthError, AuthProvider, AuthResult};
use freighter_server::{oci, router_with};
use sha2::{Digest as _, Sha256};
use summ_core::{Digest, Result as SummResult};
use summ_server::backend::{Backend, Engine};
use summ_storage::{Blob, BlobBackend, BlobStore, DigestAlgorithm, Upload, UploadId};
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

/// Forwards to the filesystem store and records the method names, in order.
struct Recording {
    inner: BlobStore,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

impl Recording {
    fn note(&self, name: &'static str) {
        self.calls.lock().unwrap().push(name);
    }
}

#[async_trait]
impl BlobBackend for Recording {
    async fn stat(&self, digest: &Digest) -> SummResult<Option<u64>> {
        self.note("stat");
        BlobBackend::stat(&self.inner, digest).await
    }
    async fn contains(&self, digest: &Digest) -> SummResult<bool> {
        self.note("contains");
        BlobBackend::contains(&self.inner, digest).await
    }
    async fn open_blob(&self, digest: &Digest) -> SummResult<Blob> {
        self.note("open_blob");
        BlobBackend::open_blob(&self.inner, digest).await
    }
    async fn delete_blob(&self, digest: &Digest) -> SummResult<bool> {
        self.note("delete_blob");
        BlobBackend::delete_blob(&self.inner, digest).await
    }
    async fn create_upload(&self, id: &UploadId, algorithm: DigestAlgorithm) -> SummResult<Upload> {
        self.note("create_upload");
        BlobBackend::create_upload(&self.inner, id, algorithm).await
    }
    async fn resume_upload(&self, id: &UploadId, algorithm: DigestAlgorithm, offset: u64, state: Option<&[u8]>) -> SummResult<Upload> {
        self.note("resume_upload");
        BlobBackend::resume_upload(&self.inner, id, algorithm, offset, state).await
    }
    async fn rehash_upload(&self, upload: &mut Upload, algorithm: DigestAlgorithm) -> SummResult<()> {
        self.note("rehash_upload");
        BlobBackend::rehash_upload(&self.inner, upload, algorithm).await
    }
    async fn commit_upload(&self, upload: Upload, expected: &Digest) -> SummResult<u64> {
        self.note("commit_upload");
        BlobBackend::commit_upload(&self.inner, upload, expected).await
    }
    async fn cancel_upload(&self, id: &UploadId) -> SummResult<()> {
        self.note("cancel_upload");
        BlobBackend::cancel_upload(&self.inner, id).await
    }
}

fn sha(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    format!("sha256:{}", d.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

fn router_over(dir: &std::path::Path, calls: Arc<Mutex<Vec<&'static str>>>) -> Router {
    let state = ServiceStateBuilder::default();
    let config = state.config.clone();
    let blobs: Arc<dyn BlobBackend> = Arc::new(Recording { inner: BlobStore::open(dir).unwrap(), calls });
    let registry: Arc<dyn summ_server::seam::Registry> =
        Arc::new(Backend::open_with_blobs(dir, Engine::Redb, summ_registry::RegistryOptions::default(), blobs).expect("open registry"));
    router_with(
        config,
        Box::new(MockIndexProvider::default()),
        Box::new(MockStorageProvider),
        Box::new(TestAuth),
        |state| oci::from_parts(registry, state),
    )
}

async fn send(app: &Router, method: Method, uri: &str, body: Vec<u8>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let auth = format!("Basic {}", STANDARD.encode(format!("ci:{TOKEN}")));
    let req = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, auth).body(Body::from(body)).unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    (status, headers, to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
}

#[tokio::test]
async fn every_blob_operation_of_the_registry_goes_through_the_backend_trait() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = router_over(dir.path(), Arc::clone(&calls));
    let count = |name: &str| calls.lock().unwrap().iter().filter(|c| **c == name).count();

    // push: POST then PUT with the digest
    let blob = vec![7u8; 70_000];
    let digest = sha(&blob);
    let (status, headers, _) = send(&app, Method::POST, "/v2/test/app/blobs/uploads/", vec![]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let location = headers.get(header::LOCATION).unwrap().to_str().unwrap().to_owned();
    let (status, _, _) = send(&app, Method::PUT, &format!("{location}?digest={digest}"), blob.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(count("create_upload") >= 1 && count("commit_upload") == 1, "{:?}", calls.lock().unwrap());

    // HEAD and GET by digest
    let (status, headers, body) = send(&app, Method::HEAD, &format!("/v2/test/app/blobs/{digest}"), vec![]).await;
    assert_eq!((status, body.len()), (StatusCode::OK, 0));
    assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(), "70000");
    // HEAD is answered from the registry metadata: it never opens the blob (it must not degrade into GET and discard the body)
    assert_eq!(count("open_blob"), 0, "HEAD opened the blob: {:?}", calls.lock().unwrap());
    let opens = count("open_blob");
    let (status, _, body) = send(&app, Method::GET, &format!("/v2/test/app/blobs/{digest}"), vec![]).await;
    assert_eq!((status, body), (StatusCode::OK, blob.clone()));
    assert_eq!(count("open_blob"), opens + 1);

    // a mount into another repository is a reference add: no new upload session, no copy
    let uploads = count("create_upload");
    let (status, _, _) = send(&app, Method::POST, &format!("/v2/test/other/blobs/uploads/?mount={digest}&from=test/app"), vec![]).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(count("create_upload"), uploads, "a mount does not open an upload: {:?}", calls.lock().unwrap());
    let (status, _, body) = send(&app, Method::GET, &format!("/v2/test/other/blobs/{digest}"), vec![]).await;
    assert_eq!((status, body), (StatusCode::OK, blob));

    // a wrong digest is refused by the backend, and nothing is stored
    let (_, headers, _) = send(&app, Method::POST, "/v2/test/app/blobs/uploads/", vec![]).await;
    let location = headers.get(header::LOCATION).unwrap().to_str().unwrap().to_owned();
    let wrong = sha(b"something else");
    let (status, _, body) = send(&app, Method::PUT, &format!("{location}?digest={wrong}"), b"the real bytes".to_vec()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("DIGEST_INVALID"));
    assert_eq!(count("commit_upload"), 2, "the refused commit still went through the backend");
    let (status, _, _) = send(&app, Method::HEAD, &format!("/v2/test/app/blobs/{wrong}"), vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
