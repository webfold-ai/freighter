// SPDX-License-Identifier: Apache-2.0
// Freighter addition to the lift of summcr/summ summ-storage at 1b1604b943e951e278477294b783d72d5707eec7; see UPSTREAM.md
//! The `BlobBackend` seam: the same behaviours through `&dyn BlobBackend` on the plain filesystem store and through a wrapper that
//! records every call. If a method of the trait were not forwarded to the store, or the trait's default `contains` disagreed with
//! `stat`, the properties below would fail.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use sha2::{Digest as _, Sha256};
use summ_core::{Digest, Result, SummError};
use summ_storage::{Blob, BlobBackend, BlobStore, ByteRange, DigestAlgorithm, FsBlobBackend, Upload, UploadId};
use tempfile::TempDir;

fn sha256_of(bytes: &[u8]) -> Digest {
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&Sha256::digest(bytes));
    Digest::Sha256(raw)
}

/// Forwards to the store and records the method names, in order.
struct Recording {
    inner: FsBlobBackend,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

impl Recording {
    fn note(&self, name: &'static str) {
        self.calls.lock().unwrap().push(name);
    }
}

#[async_trait]
impl BlobBackend for Recording {
    async fn stat(&self, digest: &Digest) -> Result<Option<u64>> {
        self.note("stat");
        BlobBackend::stat(&self.inner, digest).await
    }
    // `contains` is deliberately NOT overridden: the trait's default must route through `stat`.
    async fn open_blob(&self, digest: &Digest) -> Result<Blob> {
        self.note("open_blob");
        BlobBackend::open_blob(&self.inner, digest).await
    }
    async fn delete_blob(&self, digest: &Digest) -> Result<bool> {
        self.note("delete_blob");
        BlobBackend::delete_blob(&self.inner, digest).await
    }
    async fn create_upload(&self, id: &UploadId, algorithm: DigestAlgorithm) -> Result<Upload> {
        self.note("create_upload");
        BlobBackend::create_upload(&self.inner, id, algorithm).await
    }
    async fn resume_upload(&self, id: &UploadId, algorithm: DigestAlgorithm, offset: u64, state: Option<&[u8]>) -> Result<Upload> {
        self.note("resume_upload");
        BlobBackend::resume_upload(&self.inner, id, algorithm, offset, state).await
    }
    async fn rehash_upload(&self, upload: &mut Upload, algorithm: DigestAlgorithm) -> Result<()> {
        self.note("rehash_upload");
        BlobBackend::rehash_upload(&self.inner, upload, algorithm).await
    }
    async fn commit_upload(&self, upload: Upload, expected: &Digest) -> Result<u64> {
        self.note("commit_upload");
        BlobBackend::commit_upload(&self.inner, upload, expected).await
    }
    async fn cancel_upload(&self, id: &UploadId) -> Result<()> {
        self.note("cancel_upload");
        BlobBackend::cancel_upload(&self.inner, id).await
    }
}

/// Every behaviour of the seam, against any backend.
async fn exercise(backend: &dyn BlobBackend) {
    let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let digest = sha256_of(&body);

    // absent
    assert_eq!(backend.stat(&digest).await.unwrap(), None);
    assert!(!backend.contains(&digest).await.unwrap());
    assert!(matches!(backend.open_blob(&digest).await, Err(SummError::NotFound)));
    assert!(!backend.delete_blob(&digest).await.unwrap(), "deleting an absent blob is false");

    // a wrong digest is refused BEFORE the blob exists
    let id = UploadId::new("wrong-digest").unwrap();
    let mut up = backend.create_upload(&id, DigestAlgorithm::Sha256).await.unwrap();
    up.append(0, Bytes::copy_from_slice(&body)).await.unwrap();
    let wrong = sha256_of(b"something else");
    assert!(matches!(backend.commit_upload(up, &wrong).await, Err(SummError::InvalidDigest(_))));
    assert_eq!(backend.stat(&wrong).await.unwrap(), None, "nothing stored under the wrong digest");
    assert_eq!(backend.stat(&digest).await.unwrap(), None, "nothing stored under the right one either");

    // a chunked upload that is suspended and resumed, then committed
    let id = UploadId::new("chunked").unwrap();
    let mut up = backend.create_upload(&id, DigestAlgorithm::Sha256).await.unwrap();
    up.append(0, Bytes::copy_from_slice(&body[..100_000])).await.unwrap();
    let (offset, state) = (up.offset(), up.hasher_state().ok());
    drop(up);
    let mut up = backend.resume_upload(&id, DigestAlgorithm::Sha256, offset, state.as_deref()).await.unwrap();
    assert_eq!(up.offset(), 100_000);
    up.append(100_000, Bytes::copy_from_slice(&body[100_000..])).await.unwrap();
    assert_eq!(backend.commit_upload(up, &digest).await.unwrap(), body.len() as u64);

    // present: stat, contains, the whole body, a range
    assert_eq!(backend.stat(&digest).await.unwrap(), Some(body.len() as u64));
    assert!(backend.contains(&digest).await.unwrap());
    let blob = backend.open_blob(&digest).await.unwrap();
    assert_eq!(blob.size(), body.len() as u64);
    let mut got = Vec::new();
    let mut stream = blob.stream();
    while let Some(chunk) = stream.next().await {
        got.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(got, body, "a pulled blob is the pushed blob");
    let blob = backend.open_blob(&digest).await.unwrap();
    let range = blob.resolve(ByteRange::Inclusive { start: 1000, end: 1999 }).expect("a satisfiable range");
    let mut part = Vec::new();
    let mut stream = blob.stream_range(range);
    while let Some(chunk) = stream.next().await {
        part.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(part, &body[1000..2000]);

    // a cancelled upload leaves nothing, and cancelling twice is fine
    let id = UploadId::new("cancelled").unwrap();
    let mut up = backend.create_upload(&id, DigestAlgorithm::Sha256).await.unwrap();
    up.append(0, Bytes::from_static(b"abandoned")).await.unwrap();
    drop(up);
    backend.cancel_upload(&id).await.unwrap();
    backend.cancel_upload(&id).await.unwrap();
    assert_eq!(backend.stat(&sha256_of(b"abandoned")).await.unwrap(), None);

    // delete
    assert!(backend.delete_blob(&digest).await.unwrap());
    assert!(!backend.contains(&digest).await.unwrap());
    assert!(!backend.delete_blob(&digest).await.unwrap(), "deleting twice: the second is false");
}

#[tokio::test]
async fn the_filesystem_store_behaves_through_the_trait() {
    let dir = TempDir::new().unwrap();
    let store: Arc<dyn BlobBackend> = Arc::new(BlobStore::open(dir.path()).unwrap());
    exercise(store.as_ref()).await;
}

#[tokio::test]
async fn a_wrapping_backend_sees_every_operation_and_the_default_contains_goes_through_stat() {
    let dir = TempDir::new().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = Recording { inner: BlobStore::open(dir.path()).unwrap(), calls: Arc::clone(&calls) };
    exercise(&backend).await;
    let seen = calls.lock().unwrap().clone();
    for method in ["stat", "open_blob", "delete_blob", "create_upload", "resume_upload", "commit_upload", "cancel_upload"] {
        assert!(seen.contains(&method), "{method} was never called: {seen:?}");
    }
    // `contains` was called (exercise calls it) and, not overridden, it reached the store through `stat`
    assert!(seen.iter().filter(|m| **m == "stat").count() > 4, "{seen:?}");
}
