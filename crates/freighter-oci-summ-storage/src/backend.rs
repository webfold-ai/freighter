// SPDX-License-Identifier: Apache-2.0
// Freighter addition to the lift of summcr/summ summ-storage at 1b1604b943e951e278477294b783d72d5707eec7; see UPSTREAM.md
//! The seam between the registry and where blob bytes live.
//!
//! [`BlobBackend`] is the set of operations the registry layer (`summ-server-handlers`' `Backend`) performs on blob storage, lifted out
//! of the concrete [`BlobStore`] so a second backend can sit behind the same handlers. [`BlobStore`] (local filesystem, content-addressed
//! by digest, atomic commit by rename) is the one implementation and is unchanged: `FsBlobBackend` is another name for it, and the
//! trait impl below only forwards to its inherent methods.
//!
//! What the seam does NOT yet abstract, stated so nobody reads more into it: [`Blob`] and [`Upload`] are still the filesystem types
//! (an open descriptor; a local staging file with a running hash). A backend whose reads come from somewhere else will need `Blob` to
//! hold a byte source instead of a file; that change belongs with the backend that needs it, where it can be tested against a real one.
//! Uploads are local staging by design (an OCI chunked upload is a sequence of PATCH requests with a running digest), and only
//! [`BlobBackend::commit_upload`] moves the finished bytes to their home.

use async_trait::async_trait;
use summ_core::{Digest, Result};

use crate::algorithm::DigestAlgorithm;
use crate::read::Blob;
use crate::store::BlobStore;
use crate::upload::{Upload, UploadId};

/// The filesystem blob backend: [`BlobStore`] under the name the seam gives it.
pub type FsBlobBackend = BlobStore;

/// Where committed blobs live and how an upload becomes one.
///
/// Every method is the one [`BlobStore`] already has, with the same meaning:
/// - [`stat`](Self::stat) backs `HEAD /v2/<name>/blobs/<digest>` and must not read the body;
/// - [`contains`](Self::contains) is existence only, it says nothing about which repositories may serve the blob;
/// - [`open_blob`](Self::open_blob) fails with `SummError::NotFound` for an absent digest;
/// - [`delete_blob`](Self::delete_blob) is `false` when the blob was already gone;
/// - [`commit_upload`](Self::commit_upload) verifies the content against `expected` BEFORE the blob becomes visible and returns its size;
///   a mismatch is `SummError::InvalidDigest` and nothing is stored.
#[async_trait]
pub trait BlobBackend: Send + Sync + 'static {
    /// Size of a blob, or `None` if it is not here.
    async fn stat(&self, digest: &Digest) -> Result<Option<u64>>;

    /// Whether a blob is present.
    async fn contains(&self, digest: &Digest) -> Result<bool> {
        Ok(self.stat(digest).await?.is_some())
    }

    /// Open a blob for reading.
    async fn open_blob(&self, digest: &Digest) -> Result<Blob>;

    /// Remove a blob. `false` if it was already gone.
    async fn delete_blob(&self, digest: &Digest) -> Result<bool>;

    /// Begin a new upload under a caller-supplied id; fails if the id is in use.
    async fn create_upload(&self, id: &UploadId, algorithm: DigestAlgorithm) -> Result<Upload>;

    /// Reopen an upload at `offset`, restoring the running hash from `hasher_state` or rehashing the staged bytes.
    async fn resume_upload(
        &self,
        id: &UploadId,
        algorithm: DigestAlgorithm,
        offset: u64,
        hasher_state: Option<&[u8]>,
    ) -> Result<Upload>;

    /// Rehash an upload's staged bytes under another algorithm.
    async fn rehash_upload(&self, upload: &mut Upload, algorithm: DigestAlgorithm) -> Result<()>;

    /// Verify the upload against `expected`, make it the blob `expected`, and return its size.
    async fn commit_upload(&self, upload: Upload, expected: &Digest) -> Result<u64>;

    /// Discard an upload. Cancelling one that is already gone is not an error.
    async fn cancel_upload(&self, id: &UploadId) -> Result<()>;
}

#[async_trait]
impl BlobBackend for BlobStore {
    async fn stat(&self, digest: &Digest) -> Result<Option<u64>> {
        BlobStore::stat(self, digest).await
    }

    async fn contains(&self, digest: &Digest) -> Result<bool> {
        BlobStore::contains(self, digest).await
    }

    async fn open_blob(&self, digest: &Digest) -> Result<Blob> {
        BlobStore::open_blob(self, digest).await
    }

    async fn delete_blob(&self, digest: &Digest) -> Result<bool> {
        BlobStore::delete_blob(self, digest).await
    }

    async fn create_upload(&self, id: &UploadId, algorithm: DigestAlgorithm) -> Result<Upload> {
        BlobStore::create_upload(self, id, algorithm).await
    }

    async fn resume_upload(
        &self,
        id: &UploadId,
        algorithm: DigestAlgorithm,
        offset: u64,
        hasher_state: Option<&[u8]>,
    ) -> Result<Upload> {
        BlobStore::resume_upload(self, id, algorithm, offset, hasher_state).await
    }

    async fn rehash_upload(&self, upload: &mut Upload, algorithm: DigestAlgorithm) -> Result<()> {
        BlobStore::rehash_upload(self, upload, algorithm).await
    }

    async fn commit_upload(&self, upload: Upload, expected: &Digest) -> Result<u64> {
        BlobStore::commit_upload(self, upload, expected).await
    }

    async fn cancel_upload(&self, id: &UploadId) -> Result<()> {
        BlobStore::cancel_upload(self, id).await
    }
}
