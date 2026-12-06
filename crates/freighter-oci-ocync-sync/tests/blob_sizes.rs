// Freighter addition (not from clowdhaus/ocync); see UPSTREAM.md.
//! The engine's own size checks on a source blob: a blob must carry exactly the bytes its descriptor declares, on the direct push path and on the
//! staging path, and the source is not read past the declared size by more than a chunk. A destination that accepts anything is used, so these rows
//! test the engine and not the destination's digest check. Each row has a control with the right size.
//!
//! `freighter sync` itself runs with staging disabled; the staging rows are for the engine's staging path, which stays in the lifted crate.

mod helpers;

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ocync_distribution::Digest;
use ocync_distribution::spec::{Descriptor, ImageManifest, MediaType};
use ocync_sync::SyncReport;
use ocync_sync::engine::TagPair;
use ocync_sync::staging::BlobStage;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use helpers::*;

const CHUNK: usize = 65_536;
const OFFERED_CHUNKS: usize = 8192; // 512 MiB offered by an endless source
const DECLARED: u64 = 1000;
/// What the source may have written past the declared size: the engine reads at most one chunk beyond it, the rest is kernel socket buffers.
const BOUND: usize = 32 * 1024 * 1024;

/// A source that answers every request with an endless chunked body (no Content-Length), counting the most bytes it managed to write on any one
/// connection. Returns its port and that counter.
fn endless_source() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let most = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&most);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let counter = Arc::clone(&counter);
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap_or(0) == 0 {
                        return;
                    }
                    request.push(byte[0]);
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                if stream.write_all(head.as_bytes()).is_err() {
                    return;
                }
                let chunk = vec![b'x'; CHUNK];
                let mut sent = 0usize;
                for _ in 0..OFFERED_CHUNKS {
                    let framed = stream
                        .write_all(b"10000\r\n")
                        .and_then(|()| stream.write_all(&chunk))
                        .and_then(|()| stream.write_all(b"\r\n"));
                    if framed.is_err() {
                        break;
                    }
                    sent += CHUNK;
                    counter.fetch_max(sent, Ordering::SeqCst);
                }
            });
        }
    });
    (port, most)
}

enum Layer<'a> {
    /// The source serves exactly these bytes; the descriptor declares `declared` bytes for them.
    Bytes { data: &'a [u8], declared: u64 },
    /// The source serves an endless body for a layer the descriptor declares as `DECLARED` bytes (the source redirects to the endless server).
    Endless(u16),
}

struct Outcome {
    report: SyncReport,
    /// Blob PUTs the destination received, as the digests they named.
    blob_puts: Vec<String>,
    manifest_puts: usize,
    layer: Digest,
}

async fn run(layer: Layer<'_>, stage: BlobStage) -> Outcome {
    let source = MockServer::start().await;
    let target = MockServer::start().await;
    let config = b"size-rows-config";
    let (layer_digest, declared) = match &layer {
        Layer::Bytes { data, declared } => (blob_digest(data), *declared),
        Layer::Endless(_) => (make_digest("e1"), DECLARED),
    };
    let manifest = ImageManifest {
        schema_version: 2,
        media_type: None,
        config: blob_descriptor(config, MediaType::OciConfig),
        layers: vec![Descriptor {
            media_type: MediaType::OciLayerGzip,
            digest: layer_digest.clone(),
            size: declared,
            platform: None,
            artifact_type: None,
            annotations: None,
        }],
        subject: None,
        artifact_type: None,
        annotations: None,
    };
    let (manifest_bytes, _) = serialize_manifest(&manifest);
    mount_source_manifest(&source, "src", "v1", &manifest_bytes).await;
    mount_blob_pull(&source, "src", &blob_digest(config), config).await;
    match &layer {
        Layer::Bytes { data, .. } => mount_blob_pull(&source, "src", &layer_digest, data).await,
        Layer::Endless(port) => {
            Mock::given(method("GET"))
                .and(path(format!("/v2/src/blobs/{layer_digest}")))
                .respond_with(ResponseTemplate::new(307).insert_header("location", format!("http://127.0.0.1:{port}/blob")))
                .mount(&source)
                .await;
        }
    }
    mount_manifest_head_not_found(&target, "dst", "v1").await;
    mount_blob_not_found(&target, "dst", &blob_digest(config)).await;
    mount_blob_not_found(&target, "dst", &layer_digest).await;
    mount_blob_push(&target, "dst").await;
    mount_manifest_push(&target, "dst", "v1").await;
    let mapping = mapping_with_distinct_repos(&source, &target, "src", "dst", vec![TagPair::same("v1")]);
    let report = run_engine(vec![mapping], fast_retry(), 4, empty_cache(), stage, None).await;
    let received = target.received_requests().await.unwrap_or_default();
    let blob_puts = received
        .iter()
        .filter(|r| r.method.as_str() == "PUT" && r.url.path().contains("/blobs/uploads/"))
        .map(|r| r.url.query().unwrap_or("").to_owned())
        .collect();
    let manifest_puts = received.iter().filter(|r| r.method.as_str() == "PUT" && r.url.path().contains("/manifests/")).count();
    Outcome { report, blob_puts, manifest_puts, layer: layer_digest }
}

/// Every file under `dir`, recursively, as its file name.
fn files_under(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(next).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() {
                pending.push(p);
            } else {
                found.push(p.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
    }
    found
}

fn layer_pushed(outcome: &Outcome) -> bool {
    let hex = outcome.layer.to_string();
    outcome.blob_puts.iter().any(|q| q.contains(hex.trim_start_matches("sha256:")))
}

fn staged_layer(dir: &Path, outcome: &Outcome) -> bool {
    let hex = outcome.layer.to_string();
    let hex = hex.trim_start_matches("sha256:");
    files_under(dir).iter().any(|name| name.contains(hex))
}

fn exact_layer() -> Vec<u8> {
    vec![b'L'; DECLARED as usize]
}

/// Control for both paths: a layer of exactly the declared size is synced, and with staging it is held in the stage.
#[tokio::test]
async fn a_blob_of_exactly_the_declared_size_is_synced_on_both_paths() {
    let data = exact_layer();
    let direct = run(Layer::Bytes { data: &data, declared: DECLARED }, BlobStage::disabled()).await;
    assert_eq!(direct.report.stats.images_synced, 1, "direct: {:?}", direct.report.images);
    assert_eq!(direct.manifest_puts, 1);
    assert!(layer_pushed(&direct), "the layer reached the destination: {:?}", direct.blob_puts);

    let dir = tempfile::tempdir().unwrap();
    let staged = run(Layer::Bytes { data: &data, declared: DECLARED }, BlobStage::new(dir.path().to_path_buf())).await;
    assert_eq!(staged.report.stats.images_synced, 1, "staging: {:?}", staged.report.images);
    assert_eq!(staged.manifest_puts, 1);
    assert!(layer_pushed(&staged));
    assert!(staged_layer(dir.path(), &staged), "the inspector sees a staged layer: {:?}", files_under(dir.path()));
}

/// DIRECT path, overlong: the source offers 512 MiB for a layer declared as 1000 bytes. The push is abandoned at the first chunk past the declared size.
#[tokio::test]
async fn direct_path_an_overlong_blob_is_refused_and_the_source_is_not_read_to_the_end() {
    let (port, most) = endless_source();
    let out = run(Layer::Endless(port), BlobStage::disabled()).await;
    let written = most.load(Ordering::SeqCst);
    println!("[direct, overlong] images_failed={} source wrote {written} of {} bytes offered; manifest PUTs {}", out.report.stats.images_failed, OFFERED_CHUNKS * CHUNK, out.manifest_puts);
    assert_eq!(out.report.stats.images_failed, 1, "{:?}", out.report.images);
    assert_eq!(out.manifest_puts, 0, "the manifest is not pushed after a blob failed");
    assert!(written < DECLARED as usize + BOUND, "the source wrote {written} bytes: the read did not stop at the declared size");
}

/// STAGING path, overlong: refused at the first chunk past the declared size, before anything is committed to the stage or pushed.
#[tokio::test]
async fn staging_path_an_overlong_blob_is_refused_and_nothing_is_staged_or_pushed() {
    let (port, most) = endless_source();
    let dir = tempfile::tempdir().unwrap();
    let out = run(Layer::Endless(port), BlobStage::new(dir.path().to_path_buf())).await;
    let written = most.load(Ordering::SeqCst);
    println!("[staging, overlong] images_failed={} source wrote {written} of {} bytes offered; staged files {:?}", out.report.stats.images_failed, OFFERED_CHUNKS * CHUNK, files_under(dir.path()));
    assert_eq!(out.report.stats.images_failed, 1, "{:?}", out.report.images);
    assert_eq!(out.manifest_puts, 0);
    assert!(written < DECLARED as usize + BOUND, "the source wrote {written} bytes: the read did not stop at the declared size");
    assert!(!layer_pushed(&out), "the layer was pushed: {:?}", out.blob_puts);
}

/// STAGING path, short: the source sends fewer bytes than the descriptor declares (the digest is right for what it sent). The blob is refused at the end of the
/// stream, so it is never committed to the stage and never pushed.
#[tokio::test]
async fn staging_path_a_short_blob_is_refused_and_nothing_is_staged_or_pushed() {
    let data = exact_layer();
    let dir = tempfile::tempdir().unwrap();
    let out = run(Layer::Bytes { data: &data, declared: DECLARED + 500 }, BlobStage::new(dir.path().to_path_buf())).await;
    println!("[staging, short] images_failed={} staged files {:?} blob PUTs {:?}", out.report.stats.images_failed, files_under(dir.path()), out.blob_puts);
    assert_eq!(out.report.stats.images_failed, 1, "{:?}", out.report.images);
    assert_eq!(out.manifest_puts, 0);
    assert!(!staged_layer(dir.path(), &out), "a short blob was committed to the stage: {:?}", files_under(dir.path()));
    assert!(!layer_pushed(&out), "a short blob was pushed: {:?}", out.blob_puts);
}
