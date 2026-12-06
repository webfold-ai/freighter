// SPDX-License-Identifier: Apache-2.0
// Lifted from clowdhaus/ocync crates/ocync-distribution at 37474712c70d1d1e8d21cc0b5359e528496ed068; see UPSTREAM.md
//! Manifest operations - pull, push, head checks, and referrers queries.

use http::StatusCode;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};

use crate::aimd::RegistryAction;
use crate::auth::Scope;
use crate::client::{RegistryClient, build_url};
use crate::digest::Digest;
use crate::error::Error;
use crate::sha256::Sha256;
use crate::spec::{ImageIndex, ManifestKind, MediaType, RepositoryName};

/// The header in which a registry reports a manifest's digest.
const DOCKER_CONTENT_DIGEST: &str = "docker-content-digest";

/// Result of a manifest pull (GET) request.
#[derive(Debug, Clone)]
pub struct ManifestPull {
    /// The parsed manifest.
    pub manifest: ManifestKind,
    /// The raw bytes as received from the registry (preserved verbatim for push).
    pub raw_bytes: Vec<u8>,
    /// The media type reported by the registry.
    pub media_type: MediaType,
    /// The digest computed from the raw bytes.
    pub digest: Digest,
}

/// Build the Accept header value for manifest requests.
fn manifest_accept_header() -> String {
    [
        MediaType::OciManifest.as_str(),
        MediaType::OciIndex.as_str(),
        MediaType::DockerManifestV2.as_str(),
        MediaType::DockerManifestList.as_str(),
    ]
    .join(", ")
}

/// Build the path segment for a manifest: `/manifests/{reference}`.
fn manifest_path(reference: &str) -> String {
    format!("manifests/{reference}")
}

/// Build the path segment for the referrers API: `/referrers/{digest}`.
fn referrers_path(digest: &Digest) -> String {
    format!("referrers/{digest}")
}

impl RegistryClient {
    /// The digest a registry reports for a manifest, `None` on 404.
    pub async fn manifest_head(
        &self,
        repository: &RepositoryName,
        reference: &str,
    ) -> Result<Option<Digest>, Error> {
        crate::wire::reference(reference)?;
        let path = manifest_path(reference);
        match self
            .head(
                repository,
                &path,
                Some(&manifest_accept_header()),
                RegistryAction::ManifestHead,
            )
            .await
        {
            Ok(resp) => {
                let headers = resp.headers();

                let digest_str = headers
                    .get(DOCKER_CONTENT_DIGEST)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Error::RegistryProtocol {
                        reason: "manifest HEAD response missing Docker-Content-Digest header"
                            .into(),
                    })?;
                let digest: Digest = digest_str.parse().map_err(|_| Error::RegistryProtocol {
                    reason: format!("invalid digest in Docker-Content-Digest header: {digest_str}"),
                })?;
                Ok(Some(digest))
            }
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Pull a manifest, accepting every supported media type, with its digest
    /// computed from the raw bytes.
    ///
    /// When `reference` is a SHA-256 digest, bytes that hash to another digest
    /// fail with [`Error::DigestMismatch`]. Other algorithms are not checked:
    /// the client computes only SHA-256.
    pub async fn manifest_pull(
        &self,
        repository: &RepositoryName,
        reference: &str,
    ) -> Result<ManifestPull, Error> {
        crate::wire::reference(reference)?;
        let path = manifest_path(reference);
        let accept = manifest_accept_header();
        let resp = self
            .get(
                repository,
                &path,
                Some(&accept),
                RegistryAction::ManifestRead,
            )
            .await?;

        let media_type: MediaType = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(MediaType::OciManifest.as_str())
            .into();

        let raw_bytes = crate::json::manifest_body(resp).await?;

        let hash = Sha256::digest(&raw_bytes);
        let digest = Digest::from_sha256(hash);

        if let Ok(expected) = reference.parse::<Digest>()
            && expected.is_sha256()
            && expected != digest
        {
            return Err(Error::DigestMismatch {
                expected,
                actual: digest,
            });
        }

        let manifest = ManifestKind::from_json(&media_type, &raw_bytes)?;

        Ok(ManifestPull {
            manifest,
            raw_bytes,
            media_type,
            digest,
        })
    }

    /// Push a manifest's bytes exactly as given, returning their digest.
    pub async fn manifest_push(
        &self,
        repository: &RepositoryName,
        reference: &str,
        media_type: &MediaType,
        raw_bytes: &[u8],
    ) -> Result<Digest, Error> {
        crate::wire::reference(reference)?;
        let hash = Sha256::digest(raw_bytes);
        let digest = Digest::from_sha256(hash);

        let url = build_url(&self.base_url, repository, &manifest_path(reference))?;
        let scopes = [Scope::pull_push(repository.as_str())];

        let content_type =
            HeaderValue::from_str(media_type.as_str()).map_err(|e| Error::InvalidHeaderValue {
                header: "Content-Type".into(),
                reason: e.to_string(),
            })?;

        let resp = self
            .send_with_aimd(
                RegistryAction::ManifestWrite,
                &scopes,
                "manifest push",
                |headers| {
                    self.http
                        .put(url.clone())
                        .headers(headers)
                        .header(CONTENT_TYPE, content_type.clone())
                        .header(CONTENT_LENGTH, raw_bytes.len().to_string())
                        .body(raw_bytes.to_vec())
                },
            )
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(Error::from_response(resp, None).await);
        }

        Ok(digest)
    }

    /// Query the referrers API for `digest`, optionally filtered by
    /// `artifact_type`. `None` when the registry lacks the API (404).
    pub async fn referrers(
        &self,
        repository: &RepositoryName,
        digest: &Digest,
        artifact_type: Option<&str>,
    ) -> Result<Option<ImageIndex>, Error> {
        crate::wire::digest(digest)?;
        let path = referrers_path(digest);
        let accept = MediaType::OciIndex.as_str();

        let mut url = build_url(&self.base_url, repository, &path)?;
        if let Some(at) = artifact_type {
            url.query_pairs_mut().append_pair("artifactType", at);
        }

        let scopes = [Scope::pull(repository.as_str())];

        let resp = self
            .send_with_aimd(
                RegistryAction::Referrers,
                &scopes,
                "referrers",
                |mut headers| {
                    if let Ok(val) = HeaderValue::from_str(accept) {
                        headers.insert(reqwest::header::ACCEPT, val);
                    }
                    self.http.get(url.clone()).headers(headers)
                },
            )
            .await?;

        classify_referrers_response(resp).await
    }
}

/// Classify a referrers response.
async fn classify_referrers_response(resp: reqwest::Response) -> Result<Option<ImageIndex>, Error> {
    let status = resp.status();

    match status {
        StatusCode::OK => {
            let index: ImageIndex = crate::json::answer(resp, crate::json::MAX_MANIFEST).await?;
            Ok(Some(index))
        }
        StatusCode::NOT_FOUND => Ok(None),
        _ => Err(Error::from_response(resp, None).await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_path_format() {
        assert_eq!(manifest_path("latest"), "manifests/latest");
        assert_eq!(manifest_path("v1.0"), "manifests/v1.0");
    }

    #[test]
    fn referrers_path_format() {
        let digest: Digest =
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .parse()
                .unwrap();
        assert_eq!(
            referrers_path(&digest),
            "referrers/sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    /// A manifest pulled by digest must hash to it; a tag is not checked.
    /// Breaks if the check is dropped, fires for a tag, or compares the wrong
    /// digests.
    #[tokio::test]
    async fn a_manifest_pulled_by_digest_must_hash_to_it() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let body = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":1},"layers":[]}"#;
        let actual = Digest::from_sha256(Sha256::digest(body));
        let other: Digest = format!("sha256:{}", "b".repeat(64)).parse().unwrap();

        let server = MockServer::start().await;
        for reference in [actual.to_string(), other.to_string(), "latest".to_string()] {
            Mock::given(method("GET"))
                .and(path(format!("/v2/repo/manifests/{reference}")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(body.to_vec(), MediaType::OciManifest.as_str()),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let client =
            crate::client::RegistryClientBuilder::new(url::Url::parse(&server.uri()).unwrap())
                .build()
                .unwrap();
        let repo = RepositoryName::new("repo").unwrap();

        let pulled = client.manifest_pull(&repo, actual.as_str()).await.unwrap();
        assert_eq!(pulled.digest, actual);
        client.manifest_pull(&repo, "latest").await.unwrap();
        match client.manifest_pull(&repo, other.as_str()).await {
            Err(Error::DigestMismatch {
                expected,
                actual: got,
            }) => assert_eq!((expected, got), (other, actual)),
            got => panic!("expected a digest mismatch, got {got:?}"),
        }
    }

    /// A referrers query is its own action, so ACR meters it in its own
    /// window: the Referrers window grows and the manifest read window does
    /// not. Breaks if the query is sent as a manifest read.
    #[tokio::test]
    async fn referrers_are_sent_as_their_own_action() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex("^/v2/repo/referrers/"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let port = url::Url::parse(&server.uri()).unwrap().port().unwrap();
        let host = "myreg.azurecr.io";
        let client = crate::client::RegistryClientBuilder::new(
            url::Url::parse(&format!("http://{host}:{port}")).unwrap(),
        )
        .resolve(host, std::net::SocketAddr::from(([127, 0, 0, 1], port)))
        .build()
        .unwrap();
        let repo = RepositoryName::new("repo").unwrap();
        let digest = Digest::from_sha256(Sha256::digest(b"subject"));

        assert!(
            client
                .referrers(&repo, &digest, None)
                .await
                .unwrap()
                .is_none()
        );

        assert_eq!(client.aimd.window_limit(RegistryAction::Referrers), 2);
        assert_eq!(client.aimd.window_limit(RegistryAction::ManifestRead), 1);
    }

    /// A referrers answer is read under the manifest cap, as a manifest is
    /// (Freighter addition: the reviewer of #13 found no row feeding the
    /// referrers path). Exactly the cap is read; one byte over is refused by
    /// its declared length with a named error. Breaks if the referrers read
    /// goes uncapped.
    #[tokio::test]
    async fn a_referrers_answer_over_the_cap_is_refused_and_one_at_the_cap_is_read() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let cap = crate::json::MAX_MANIFEST;
        let index = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[]}"#;
        // A valid index followed by whitespace to exactly `total` bytes.
        let padded = |total: usize| {
            let mut body = index.to_vec();
            body.resize(total, b' ');
            body
        };
        let repo = RepositoryName::new("repo").unwrap();
        let digest = Digest::from_sha256(Sha256::digest(b"subject"));

        for (total, expect_ok) in [(cap, true), (cap + 1, false)] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path_regex("^/v2/repo/referrers/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(padded(total), MediaType::OciIndex.as_str()),
                )
                .expect(1)
                .mount(&server)
                .await;
            let client =
                crate::client::RegistryClientBuilder::new(url::Url::parse(&server.uri()).unwrap())
                    .build()
                    .unwrap();
            let got = client.referrers(&repo, &digest, None).await;
            if expect_ok {
                assert!(
                    matches!(got, Ok(Some(_))),
                    "an answer of exactly the cap is read: {got:?}"
                );
            } else {
                match got {
                    Err(Error::AnswerTooLarge { max, .. }) => assert_eq!(max, cap),
                    other => panic!("one byte over the cap must be AnswerTooLarge, got {other:?}"),
                }
            }
        }
    }

    /// A referrers answer with no Content-Length and an endless body (512 MiB
    /// offered) is refused as it streams: the read stops at the cap, so the
    /// server cannot get more than the cap and the socket buffers out, and
    /// the process peak RSS is printed beside it. Breaks if the referrers
    /// read goes uncapped.
    #[tokio::test]
    async fn an_endless_referrers_answer_with_no_length_is_refused_and_bounded() {
        use std::io::{Read as _, Write as _};

        let cap = crate::json::MAX_MANIFEST;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    return 0usize;
                }
                request.push(byte[0]);
            }
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.oci.image.index.v1+json\r\nTransfer-Encoding: chunked\r\n\r\n";
            if stream.write_all(head.as_bytes()).is_err() {
                return 0;
            }
            let chunk = vec![b' '; 65_536];
            let mut sent = 0usize;
            for _ in 0..8192 {
                let framed = stream
                    .write_all(b"10000\r\n")
                    .and_then(|()| stream.write_all(&chunk))
                    .and_then(|()| stream.write_all(b"\r\n"));
                if framed.is_err() {
                    break;
                }
                sent += chunk.len();
            }
            sent
        });
        let client = crate::client::RegistryClientBuilder::new(
            url::Url::parse(&format!("http://127.0.0.1:{port}")).unwrap(),
        )
        .build()
        .unwrap();
        let repo = RepositoryName::new("repo").unwrap();
        let digest = Digest::from_sha256(Sha256::digest(b"subject"));

        let _ = std::fs::write("/proc/self/clear_refs", "5");
        let got = client.referrers(&repo, &digest, None).await;
        match got {
            Err(Error::AnswerTooLarge { max, .. }) => assert_eq!(max, cap),
            other => panic!("an endless answer must be AnswerTooLarge, got {other:?}"),
        }
        drop(client);
        // Joined off the runtime thread: the client's connection task must run to close the socket, which unblocks the writer.
        let sent = tokio::task::spawn_blocking(move || server.join().unwrap())
            .await
            .unwrap();
        let peak = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("VmHWM:").map(|v| v.trim().to_owned()))
            })
            .unwrap_or_default();
        println!(
            "[referrers, endless no-length answer] server wrote {sent} bytes of 512 MiB offered (cap {cap}); process peak RSS {peak}"
        );
        assert!(
            sent < cap + 32 * 1024 * 1024,
            "the server wrote {sent} bytes: the read did not stop at the cap"
        );
    }

    #[test]
    fn accept_header_contains_all_manifest_types() {
        let accept = manifest_accept_header();
        assert!(accept.contains(MediaType::OciManifest.as_str()));
        assert!(accept.contains(MediaType::OciIndex.as_str()));
        assert!(accept.contains(MediaType::DockerManifestV2.as_str()));
        assert!(accept.contains(MediaType::DockerManifestList.as_str()));
    }
}
