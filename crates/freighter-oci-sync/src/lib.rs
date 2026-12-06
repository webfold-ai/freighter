//! `freighter sync`: mirror digest-pinned (or tag-selected) images from upstream registries into a Freighter OCI registry,
//! over the lifted ocync sync engine (`freighter-oci-ocync-sync`).
//!
//! What this crate adds to the engine, and nothing else: a config file, credentials read from files with a shape check
//! (never argv, never an environment variable), shape checks on every value that reaches a request path, and a post-run
//! check that each pinned manifest at the destination has exactly the pinned digest. The engine does the transfer: manifest
//! and blob copy, blob-exists dedup, cross-repository mount, AIMD concurrency, retry with backoff and `Retry-After`.
//!
//! Hostile values: names, tags and digests are checked where they are used (config load, and again in the lifted client
//! for every digest or reference that goes into a request path, `ocync-distribution/src/wire.rs`). No environment variable
//! and no option relaxes a check.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ocync_distribution::auth::configured::Auth;
use ocync_distribution::auth::{AuthProvider, AuthScheme, Credentials, Presents, Scope, Token};
use ocync_distribution::client::{RegistryClient, RegistryClientBuilder};
use ocync_distribution::digest::Digest;
use ocync_distribution::error::Error as DistError;
use ocync_distribution::spec::{PlatformFilter, RepositoryName, Tag};
use ocync_sync::cache::TransferStateCache;
use ocync_sync::engine::{RegistryAlias, ResolvedArtifacts, ResolvedMapping, SyncEngine, TagPair, TargetEntry};
use ocync_sync::filter::{FilterConfig, SortOrder};
use ocync_sync::progress::{ProgressReporter, RunProgress};
use ocync_sync::retry::RetryConfig;
use ocync_sync::staging::BlobStage;
use ocync_sync::{ImageResult, ImageStatus, RunOutcome, SyncReport};
use serde::Deserialize;

/// Re-exported so the binary can stop a run on a signal without depending on the engine crate.
pub use ocync_sync::shutdown::ShutdownSignal;

// ---------------------------------------------------------------------------------------------------------------------
// Config

/// The sync config file. Unknown keys are refused, so a typo cannot silently drop a policy.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncConfig {
    /// The Freighter OCI registry that receives the images.
    pub destination: Destination,
    /// Upstream registries, by a short name the mappings refer to.
    #[serde(default)]
    pub sources: BTreeMap<String, Source>,
    /// What to mirror.
    pub mappings: Vec<Mapping>,
    /// Run limits.
    #[serde(default)]
    pub options: Options,
}

/// The destination registry and the credential file that unlocks it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    /// Base URL, `https://...` or `http://` on a loopback address only.
    pub url: String,
    /// The Basic username (Freighter ignores it, the token is the password).
    #[serde(default = "default_username")]
    pub username: String,
    /// A file holding the token, owner-only (mode 0600), or `-` for standard input.
    pub credential_file: String,
}

fn default_username() -> String {
    "freighter".to_owned()
}

/// An upstream registry.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// Base URL, `https://...` or `http://` on a loopback address only.
    pub url: String,
    /// Optional: a file holding `username:password`, owner-only (mode 0600), or `-` for standard input. Absent = anonymous.
    pub credential_file: Option<String>,
    /// How credentials reach the registry: the Docker token exchange (Docker Hub, GHCR, most registries) or Basic sent directly
    /// (a registry that challenges with Basic, as Freighter does).
    #[serde(default)]
    pub auth: SourceAuth,
}

/// How a source credential is presented.
#[derive(Debug, Default, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SourceAuth {
    /// `WWW-Authenticate: Bearer` realm exchange.
    #[default]
    TokenExchange,
    /// `Authorization: Basic` on every request.
    Basic,
}

/// One source repository to mirror into one destination repository.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    /// A key of `sources`.
    pub source: String,
    /// The repository at the source, for example `library/alpine`.
    pub repo: String,
    /// The repository at the destination.
    pub target: String,
    /// Images pinned by digest.
    #[serde(default)]
    pub pins: Vec<PinnedImage>,
    /// Exact tags to copy (same tag at the destination).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Tags selected from the source tag list by the ocync filter pipeline.
    pub filter: Option<Filter>,
    /// `os/arch[/variant]` filters for multi-arch indexes; empty = every platform.
    #[serde(default)]
    pub platforms: Vec<String>,
}

/// A digest-pinned image: the source manifest at `digest` is copied and tagged `tag` at the destination.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedImage {
    /// `sha256:<64 lowercase hex>`.
    pub digest: String,
    /// The destination tag. Default: `pin-` plus the first 12 hex digits of the digest.
    pub tag: Option<String>,
}

/// The ocync tag filter pipeline (a subset: glob, include, exclude, sort, latest, min_tags).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    /// Glob patterns (OR). Empty passes every tag.
    #[serde(default)]
    pub glob: Vec<String>,
    /// Always-include patterns.
    #[serde(default)]
    pub include: Vec<String>,
    /// Hard-deny patterns.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// `semver` or `alpha`.
    pub sort: Option<String>,
    /// Keep the first N after sorting (needs `sort`).
    pub latest: Option<usize>,
    /// Fail the mapping if fewer tags survive.
    pub min_tags: Option<usize>,
}

/// Run limits.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// Concurrent image transfers, 1 to 32.
    #[serde(default = "default_concurrency")]
    pub max_concurrent: usize,
    /// Wall-clock limit for the run, in seconds (1 to 86400). At the limit the run stops taking new work and drains.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self { max_concurrent: default_concurrency(), timeout_secs: default_timeout() }
    }
}

fn default_concurrency() -> usize {
    4
}

fn default_timeout() -> u64 {
    3600
}

/// A refused config or credential, with the reason. Raised before any network request.
#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn refuse<T>(why: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(why.into()))
}

/// Parse a config file's text. Validation of the values is [`validate`].
pub fn parse_config(text: &str) -> Result<SyncConfig, ConfigError> {
    serde_yaml::from_str(text).map_err(|e| ConfigError(format!("sync config: {e}")))
}

// ---------------------------------------------------------------------------------------------------------------------
// Shape checks

/// An OCI repository name: lowercase components of `[a-z0-9]+([._-][a-z0-9]+)*` joined by single `/`, at most 255 bytes.
pub fn check_repo_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty() || name.len() > 255 {
        return refuse(format!("repository name {name:?}: length must be 1 to 255"));
    }
    for part in name.split('/') {
        if !is_name_component(part) {
            return refuse(format!(
                "repository name {name:?}: each component must match [a-z0-9]+([._-][a-z0-9]+)*"
            ));
        }
    }
    Ok(())
}

fn is_name_component(part: &str) -> bool {
    let bytes = part.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !alnum(bytes[0]) || !alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    let mut prev_sep = false;
    for &b in bytes {
        if alnum(b) {
            prev_sep = false;
        } else if matches!(b, b'.' | b'_' | b'-') {
            if prev_sep {
                return false;
            }
            prev_sep = true;
        } else {
            return false;
        }
    }
    true
}

/// A digest as it may be pinned: `sha256:` and exactly 64 lowercase hex digits.
pub fn check_digest(digest: &str) -> Result<Digest, ConfigError> {
    let hex = digest.strip_prefix("sha256:");
    let Some(hex) = hex else {
        return refuse(format!("digest {digest:?}: must be sha256:<64 lowercase hex>"));
    };
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return refuse(format!("digest {digest:?}: must be sha256:<64 lowercase hex>"));
    }
    digest.parse::<Digest>().map_err(|e| ConfigError(format!("digest {digest:?}: {e}")))
}

/// A tag: `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`.
pub fn check_tag(tag: &str) -> Result<Tag, ConfigError> {
    Tag::new(tag).map_err(|e| ConfigError(format!("tag {tag:?}: {e}")))
}

fn check_alias(alias: &str) -> Result<(), ConfigError> {
    let ok = !alias.is_empty()
        && alias.len() <= 32
        && alias.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && alias.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    if ok { Ok(()) } else { refuse(format!("source name {alias:?}: must match [a-z0-9][a-z0-9_-]{{0,31}}")) }
}

fn check_username(user: &str) -> Result<(), ConfigError> {
    let ok = !user.is_empty()
        && user.len() <= 128
        && user.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'+' | b'-'));
    if ok { Ok(()) } else { refuse("username: must be 1 to 128 of [A-Za-z0-9._@+-]") }
}

/// A registry base URL: https, or http on loopback only; no userinfo, query, fragment or path.
pub fn check_registry_url(raw: &str) -> Result<url::Url, ConfigError> {
    let url = url::Url::parse(raw).map_err(|e| ConfigError(format!("registry url {raw:?}: {e}")))?;
    let host = url.host_str().unwrap_or("");
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1");
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return refuse(format!("registry url {raw:?}: https is required (http only on a loopback address)")),
    }
    if host.is_empty() || !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return refuse(format!("registry url {raw:?}: no userinfo, query or fragment, and a host"));
    }
    if !(url.path() == "/" || url.path().is_empty()) {
        return refuse(format!("registry url {raw:?}: a registry at a path prefix is not supported"));
    }
    Ok(url)
}

/// The checked, typed form of a config: nothing in it can still be hostile.
pub struct Validated {
    destination_url: url::Url,
    destination_user: String,
    destination_credential: String,
    sources: BTreeMap<String, ValidSource>,
    mappings: Vec<ValidMapping>,
    max_concurrent: NonZeroUsize,
    timeout: Duration,
}

struct ValidSource {
    url: url::Url,
    credential: Option<(String, String)>,
    auth: SourceAuth,
}

struct ValidMapping {
    source: String,
    repo: RepositoryName,
    target: RepositoryName,
    pins: Vec<(Digest, Tag)>,
    tags: Vec<Tag>,
    filter: Option<FilterConfig>,
    platforms: Vec<PlatformFilter>,
}

/// A secret that never prints.
struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Read a credential from an owner-only regular file, or from standard input (`-`), at most once per run.
fn read_secret(path: &str, stdin_used: &mut bool) -> Result<Secret, ConfigError> {
    let mut text = String::new();
    if path == "-" {
        if *stdin_used {
            return refuse("only one credential may be read from standard input");
        }
        *stdin_used = true;
        std::io::stdin()
            .lock()
            .take(8192)
            .read_to_string(&mut text)
            .map_err(|e| ConfigError(format!("reading a credential from standard input: {e}")))?;
    } else {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path).map_err(|e| ConfigError(format!("credential file {path:?}: {e}")))?;
        if !meta.file_type().is_file() {
            return refuse(format!("credential file {path:?}: must be a regular file (not a symlink)"));
        }
        if meta.mode() & 0o077 != 0 {
            return refuse(format!("credential file {path:?}: must not be readable by group or other (chmod 600)"));
        }
        let file = std::fs::File::open(path).map_err(|e| ConfigError(format!("credential file {path:?}: {e}")))?;
        file.take(8192)
            .read_to_string(&mut text)
            .map_err(|e| ConfigError(format!("credential file {path:?}: {e}")))?;
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    Ok(Secret(trimmed.to_owned()))
}

fn printable(s: &str) -> bool {
    s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn destination_token(secret: &Secret) -> Result<String, ConfigError> {
    let s = secret.0.as_str();
    if !(8..=1024).contains(&s.len()) || !printable(s) {
        return refuse("destination credential: must be 8 to 1024 printable characters, no whitespace");
    }
    Ok(s.to_owned())
}

fn source_pair(secret: &Secret) -> Result<(String, String), ConfigError> {
    let Some((user, pass)) = secret.0.split_once(':') else {
        return refuse("source credential: must be username:password");
    };
    check_username(user)?;
    if !(1..=1024).contains(&pass.len()) || !printable(pass) {
        return refuse("source credential: the password must be 1 to 1024 printable characters, no whitespace");
    }
    Ok((user.to_owned(), pass.to_owned()))
}

/// Check every value of a parsed config, and read its credentials. No network request is made. At most one credential may come
/// from standard input.
pub fn validate(config: SyncConfig) -> Result<Validated, ConfigError> {
    let mut stdin_used = false;
    let destination_url = check_registry_url(&config.destination.url)?;
    check_username(&config.destination.username)?;
    let destination_credential = destination_token(&read_secret(&config.destination.credential_file, &mut stdin_used)?)?;

    let mut sources = BTreeMap::new();
    for (alias, source) in &config.sources {
        check_alias(alias)?;
        let url = check_registry_url(&source.url)?;
        let credential = match &source.credential_file {
            Some(path) => Some(source_pair(&read_secret(path, &mut stdin_used)?)?),
            None => None,
        };
        sources.insert(alias.clone(), ValidSource { url, credential, auth: source.auth });
    }

    if config.mappings.is_empty() {
        return refuse("sync config: at least one mapping is required");
    }
    if !(1..=32).contains(&config.options.max_concurrent) {
        return refuse("options.max_concurrent: must be 1 to 32");
    }
    if !(1..=86_400).contains(&config.options.timeout_secs) {
        return refuse("options.timeout_secs: must be 1 to 86400");
    }
    let max_concurrent = NonZeroUsize::new(config.options.max_concurrent).expect("checked above");

    let mut mappings = Vec::new();
    for m in &config.mappings {
        if !sources.contains_key(&m.source) {
            return refuse(format!("mapping: unknown source {:?}", m.source));
        }
        check_repo_name(&m.repo)?;
        check_repo_name(&m.target)?;
        let repo = RepositoryName::new(m.repo.clone()).map_err(|e| ConfigError(e.to_string()))?;
        let target = RepositoryName::new(m.target.clone()).map_err(|e| ConfigError(e.to_string()))?;
        if m.pins.is_empty() && m.tags.is_empty() && m.filter.is_none() {
            return refuse(format!("mapping {}: needs pins, tags or a filter", m.repo));
        }
        if !m.pins.is_empty() && !m.platforms.is_empty() {
            return refuse(format!(
                "mapping {}: a platform filter rewrites an index, so a pinned index digest could not be kept; pin the child manifest digest, or drop the filter",
                m.repo
            ));
        }
        let mut pins = Vec::new();
        let mut seen_tags = BTreeSet::new();
        for pin in &m.pins {
            let digest = check_digest(&pin.digest)?;
            let tag_text = match &pin.tag {
                Some(t) => t.clone(),
                None => format!("pin-{}", &digest.hex()[..12]),
            };
            let tag = check_tag(&tag_text)?;
            if !seen_tags.insert(tag.as_str().to_owned()) {
                return refuse(format!("mapping {}: the destination tag {tag_text:?} is used twice", m.repo));
            }
            pins.push((digest, tag));
        }
        let mut tags = Vec::new();
        for t in &m.tags {
            let tag = check_tag(t)?;
            if !seen_tags.insert(tag.as_str().to_owned()) {
                return refuse(format!("mapping {}: the destination tag {t:?} is used twice", m.repo));
            }
            tags.push(tag);
        }
        let filter = match &m.filter {
            Some(f) => Some(build_filter(f)?),
            None => None,
        };
        let platforms = m
            .platforms
            .iter()
            .map(|p| p.parse::<PlatformFilter>().map_err(|e| ConfigError(format!("platform {p:?}: {e}"))))
            .collect::<Result<Vec<_>, _>>()?;
        mappings.push(ValidMapping { source: m.source.clone(), repo, target, pins, tags, filter, platforms });
    }

    Ok(Validated {
        destination_url,
        destination_user: config.destination.username,
        destination_credential,
        sources,
        mappings,
        max_concurrent,
        timeout: Duration::from_secs(config.options.timeout_secs),
    })
}

fn build_filter(f: &Filter) -> Result<FilterConfig, ConfigError> {
    let sort = match f.sort.as_deref() {
        None => None,
        Some("semver") => Some(SortOrder::Semver),
        Some("alpha") => Some(SortOrder::Alpha),
        Some(other) => return refuse(format!("filter.sort {other:?}: must be semver or alpha")),
    };
    if f.latest.is_some() && sort.is_none() {
        return refuse("filter.latest needs filter.sort");
    }
    for pattern in f.glob.iter().chain(&f.include).chain(&f.exclude) {
        if pattern.is_empty() || pattern.len() > 128 || !pattern.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
            return refuse(format!("filter pattern {pattern:?}: must be 1 to 128 printable characters"));
        }
    }
    Ok(FilterConfig {
        include: f.include.clone(),
        glob: f.glob.clone(),
        semver: None,
        defaults_exclude: Vec::new(),
        exclude: f.exclude.clone(),
        sort,
        latest: f.latest,
        min_tags: f.min_tags,
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// Auth for a registry that challenges with Basic (Freighter): the credential is sent directly.

/// Sends `Authorization: Basic base64(user:password)`, once; a refusal by the registry ends it, as a static token's does.
struct BasicDirect {
    value: String,
    registry: String,
    refused: std::sync::atomic::AtomicBool,
}

impl BasicDirect {
    fn new(registry: &str, user: &str, password: &str) -> Self {
        Self {
            value: STANDARD.encode(format!("{user}:{password}")),
            registry: registry.to_owned(),
            refused: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl fmt::Debug for BasicDirect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BasicDirect").field("registry", &self.registry).field("credential", &"<redacted>").finish()
    }
}

impl AuthProvider for BasicDirect {
    fn name(&self) -> &'static str {
        "basic-direct"
    }

    fn presents(&self) -> Presents {
        Presents::Credentials
    }

    fn get_token(&self, _scopes: &[Scope]) -> Pin<Box<dyn Future<Output = Result<Token, DistError>> + Send + '_>> {
        Box::pin(async move {
            if self.refused.load(std::sync::atomic::Ordering::Acquire) {
                return Err(DistError::AuthFailed {
                    registry: self.registry.clone(),
                    reason: "the credential was refused by the registry (401)".into(),
                });
            }
            Ok(Token::new(self.value.clone()).with_scheme(AuthScheme::Basic))
        })
    }

    fn refuse(&self, _refused: Token) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.refused.store(true, std::sync::atomic::Ordering::Release);
        })
    }
}

fn client_for(url: &url::Url, auth: SourceAuthKind<'_>) -> Result<Arc<RegistryClient>, SyncError> {
    let builder = RegistryClientBuilder::new(url.clone());
    let authority = url.host_str().unwrap_or("registry").to_owned();
    let builder = match auth {
        SourceAuthKind::Anonymous => builder.auth(Auth::anonymous(url, ocync_distribution::http_client())),
        SourceAuthKind::TokenExchange(user, pass) => builder.auth(Auth::basic(
            url,
            ocync_distribution::http_client(),
            Credentials::Basic { username: user.to_owned(), password: pass.to_owned() },
        )),
        SourceAuthKind::BasicDirect(user, pass) => builder.auth(BasicDirect::new(&authority, user, pass)),
    };
    Ok(Arc::new(builder.build().map_err(|e| SyncError::Setup(e.to_string()))?))
}

enum SourceAuthKind<'a> {
    Anonymous,
    TokenExchange(&'a str, &'a str),
    BasicDirect(&'a str, &'a str),
}

/// A client for an upstream registry: anonymous, with the Docker token exchange, or with Basic sent directly. Public for the proxy cache, which
/// talks to its upstreams with the same client, the same wire guard and the same credential handling as `freighter sync`.
pub fn registry_client(
    url: &url::Url,
    credential: Option<(&str, &str)>,
    auth: SourceAuth,
) -> Result<Arc<RegistryClient>, SyncError> {
    let kind = match (credential, auth) {
        (None, _) => SourceAuthKind::Anonymous,
        (Some((u, p)), SourceAuth::TokenExchange) => SourceAuthKind::TokenExchange(u, p),
        (Some((u, p)), SourceAuth::Basic) => SourceAuthKind::BasicDirect(u, p),
    };
    client_for(url, kind)
}

/// Read an upstream credential (`username:password`) from an owner-only regular file, with the same shape checks as a sync source.
/// Standard input is not accepted here.
pub fn read_credential_pair(path: &str) -> Result<(String, String), ConfigError> {
    if path == "-" {
        return refuse("a credential is read from a file here, not from standard input");
    }
    let mut stdin_used = false;
    source_pair(&read_secret(path, &mut stdin_used)?)
}

// ---------------------------------------------------------------------------------------------------------------------
// Run

/// Why a run could not start or finish as a whole.
#[derive(Debug)]
pub enum SyncError {
    /// Building a client failed.
    Setup(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(why) => write!(f, "sync setup: {why}"),
        }
    }
}

impl std::error::Error for SyncError {}

/// The outcome of a run: the engine's report, the pins whose destination digest could not be confirmed, and tags refused.
pub struct RunResult {
    /// The engine's per-image results and counters.
    pub report: SyncReport,
    /// `repo:tag` of pinned images whose destination manifest digest is not the pinned digest (or is absent).
    pub pin_failures: Vec<String>,
    /// Source tags dropped because their name was not a valid tag (a hostile source listing).
    pub refused_source_tags: usize,
}

impl RunResult {
    /// The process exit code: 0 clean, 1 some failed, 2 all failed, and a pin that does not verify counts as a failure.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match (self.report.outcome(), self.pin_failures.is_empty()) {
            (RunOutcome::Clean, true) => 0,
            (RunOutcome::AllFailed, _) => 2,
            _ => 1,
        }
    }
}

struct LogProgress;

impl ProgressReporter for LogProgress {
    fn image_started(&self, source: &str, target: &str) {
        tracing::info!(%source, %target, "sync: image started");
    }

    fn image_completed(&self, result: &ImageResult) {
        tracing::info!(
            source = %result.source,
            target = %result.target,
            bytes = result.bytes_transferred,
            transferred = result.blob_stats.transferred,
            skipped = result.blob_stats.skipped,
            mounted = result.blob_stats.mounted,
            "sync: image completed"
        );
    }

    fn run_heartbeat(&self, snapshot: RunProgress) {
        tracing::info!(?snapshot, "sync: heartbeat");
    }

    fn run_completed(&self, _report: &SyncReport) {}
}

/// Run a validated config to completion. The returned future is not `Send` (the engine shares state with `Rc`): drive it on the
/// current thread (`block_on`, or a `LocalSet`). `shutdown` stops new work and drains in-flight transfers.
pub async fn run(config: Validated, shutdown: &ShutdownSignal) -> Result<RunResult, SyncError> {
    let destination = client_for(
        &config.destination_url,
        SourceAuthKind::BasicDirect(&config.destination_user, &config.destination_credential),
    )?;

    let mut source_clients: BTreeMap<String, Arc<RegistryClient>> = BTreeMap::new();
    for (alias, source) in &config.sources {
        let kind = match (&source.credential, source.auth) {
            (None, _) => SourceAuthKind::Anonymous,
            (Some((u, p)), SourceAuth::TokenExchange) => SourceAuthKind::TokenExchange(u, p),
            (Some((u, p)), SourceAuth::Basic) => SourceAuthKind::BasicDirect(u, p),
        };
        source_clients.insert(alias.clone(), client_for(&source.url, kind)?);
    }

    let mut resolved = Vec::new();
    let mut refused_source_tags = 0usize;
    let mut expected_pins: Vec<(RepositoryName, Tag, Digest)> = Vec::new();
    for m in &config.mappings {
        let source_client = Arc::clone(&source_clients[&m.source]);
        let mut pairs: Vec<TagPair> = Vec::new();
        for (digest, tag) in &m.pins {
            pairs.push(TagPair::pinned(digest.clone(), tag));
            expected_pins.push((m.target.clone(), tag.clone(), digest.clone()));
        }
        for tag in &m.tags {
            pairs.push(TagPair::same(tag.as_str()));
        }
        let mut candidate_count = None;
        if let Some(filter) = &m.filter {
            match source_client.list_tags(&m.repo).await {
                Ok(listed) => {
                    candidate_count = Some(listed.len());
                    let (valid, refused): (Vec<&String>, Vec<&String>) =
                        listed.iter().partition(|t| Tag::new(t.as_str()).is_ok());
                    refused_source_tags += refused.len();
                    let names: Vec<&str> = valid.iter().map(|t| t.as_str()).collect();
                    match filter.apply(&names) {
                        Ok(kept) => {
                            for tag in kept {
                                if !pairs.iter().any(|p| p.target == tag) {
                                    pairs.push(TagPair::same(tag));
                                }
                            }
                        }
                        Err(e) => tracing::error!(repo = %m.repo, error = %e, "sync: tag filter refused the mapping"),
                    }
                }
                Err(e) => tracing::error!(repo = %m.repo, error = %e, "sync: listing the source tags failed"),
            }
        }
        let platforms = if m.platforms.is_empty() { None } else { Some(m.platforms.clone()) };
        resolved.push(ResolvedMapping {
            source_authority: source_client.registry_authority().clone(),
            source_client,
            source_repo: m.repo.clone(),
            target_repo: m.target.clone(),
            targets: vec![TargetEntry::new(RegistryAlias::new("freighter"), Arc::clone(&destination), None)],
            tags: pairs,
            platforms,
            head_first: false,
            immutable_glob: None,
            // referrers (signatures, SBOMs) are not mirrored in this phase: the destination has no referrers API
            artifacts_config: Rc::new(ResolvedArtifacts { enabled: false, ..ResolvedArtifacts::default() }),
            candidate_count,
            filter_report: None,
        });
    }

    let engine = SyncEngine::new(RetryConfig::default(), config.max_concurrent);
    let cache = Rc::new(RefCell::new(TransferStateCache::new()));
    let progress = LogProgress;
    let timeout = config.timeout;
    let run = engine.run(resolved, cache, BlobStage::disabled(), &progress, Some(shutdown));
    tokio::pin!(run);
    let report = tokio::select! {
        report = &mut run => report,
        () = tokio::time::sleep(timeout) => {
            tracing::error!(?timeout, "sync: the time limit was reached; draining in-flight transfers");
            shutdown.trigger();
            run.await
        }
    };

    let mut pin_failures = Vec::new();
    for (repo, tag, digest) in expected_pins {
        let ok = matches!(destination.manifest_head(&repo, tag.as_str()).await, Ok(Some(d)) if d == digest);
        if !ok {
            pin_failures.push(format!("{repo}:{tag}"));
        }
    }
    Ok(RunResult { report, pin_failures, refused_source_tags })
}

/// A one-line summary per image and the totals, for the command's standard output.
#[must_use]
pub fn summary_lines(result: &RunResult) -> Vec<String> {
    let mut lines = Vec::new();
    for image in &result.report.images {
        let status = match &image.status {
            ImageStatus::Synced => "synced".to_owned(),
            ImageStatus::Skipped { reason } => format!("skipped ({reason})"),
            ImageStatus::Failed { kind, error, status_code, .. } => {
                format!("FAILED {kind}: {error}{}", status_code.map(|c| format!(" [http {c}]")).unwrap_or_default())
            }
        };
        lines.push(format!(
            "freighter sync: {} -> {}: {status}; bytes={} blobs transferred={} skipped={} mounted={}",
            image.source,
            image.target,
            image.bytes_transferred,
            image.blob_stats.transferred,
            image.blob_stats.skipped,
            image.blob_stats.mounted
        ));
    }
    let s = &result.report.stats;
    lines.push(format!(
        "freighter sync: totals: images synced={} skipped={} failed={}; blobs transferred={} skipped={} mounted={}; bytes={}; pin_failures={}; refused_source_tags={}; pin_skips={} (pinned images the destination already held: the source was not contacted for them) source_manifest_pulls={}; duration={:.2}s",
        s.images_synced,
        s.images_skipped,
        s.images_failed,
        s.blobs_transferred,
        s.blobs_skipped,
        s.blobs_mounted,
        s.bytes_transferred,
        result.pin_failures.len(),
        result.refused_source_tags,
        s.discovery_pin_skips,
        s.discovery_cache_misses,
        result.report.duration.as_secs_f64()
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn repository_names_follow_the_oci_grammar() {
        for good in ["a", "library/alpine", "my-org/my_repo.v2", "a/b/c/d", "a1/b2"] {
            check_repo_name(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in [
            "", "A/b", "a//b", "/a", "a/", "a/../b", "a/./b", "..", ".", "a..b", "a--b", "-a", "a-", "a b", "a%2fb", "a\\b", "a:b",
            "a/b/", "é", "a/\u{0}",
        ] {
            assert!(check_repo_name(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(check_repo_name(&"a".repeat(256)).is_err());
    }

    #[test]
    fn digests_are_sha256_lowercase_hex_exactly() {
        check_digest(&format!("sha256:{HEX}")).unwrap();
        for bad in [
            format!("sha256:{}", HEX.to_uppercase()),
            format!("sha512:{HEX}{HEX}"),
            format!("sha256:{}", &HEX[1..]),
            format!("sha256:{HEX}0"),
            format!("sha256:{HEX}/../x"),
            format!("../x:{HEX}"),
            HEX.to_owned(),
            String::new(),
        ] {
            assert!(check_digest(&bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn tags_and_urls_and_usernames_are_checked() {
        check_tag("3.20-r1").unwrap();
        for bad in ["", "-x", ".x", "a/b", "a b", &"t".repeat(129), "a:b", "a@b"] {
            assert!(check_tag(bad).is_err(), "tag {bad:?}");
        }
        check_registry_url("https://registry-1.docker.io").unwrap();
        check_registry_url("http://127.0.0.1:3000").unwrap();
        for bad in [
            "http://registry.example",
            "ftp://x",
            "https://u:p@x.example",
            "https://x.example/prefix",
            "https://x.example/?q=1",
            "https://x.example/#f",
            "file:///etc/passwd",
            "https://",
            "not a url",
        ] {
            assert!(check_registry_url(bad).is_err(), "url {bad:?}");
        }
        check_username("ci").unwrap();
        assert!(check_username("a b").is_err() && check_username("").is_err() && check_username("a:b").is_err());
    }

    fn write_secret(dir: &std::path::Path, name: &str, body: &str, mode: u32) -> String {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn credential_files_must_be_owner_only_regular_files_of_a_valid_shape() {
        let dir = tempfile::tempdir().unwrap();
        let mut stdin_used = false;
        let ok = write_secret(dir.path(), "ok", "fr1_abcdef123456\n", 0o600);
        assert_eq!(destination_token(&read_secret(&ok, &mut stdin_used).unwrap()).unwrap(), "fr1_abcdef123456");
        let loose = write_secret(dir.path(), "loose", "fr1_abcdef123456\n", 0o640);
        assert!(read_secret(&loose, &mut stdin_used).is_err(), "group-readable refused");
        let world = write_secret(dir.path(), "world", "fr1_abcdef123456\n", 0o604);
        assert!(read_secret(&world, &mut stdin_used).is_err(), "world-readable refused");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&ok, &link).unwrap();
        assert!(read_secret(&link.to_string_lossy(), &mut stdin_used).is_err(), "a symlink is refused");
        assert!(read_secret(&dir.path().to_string_lossy(), &mut stdin_used).is_err(), "a directory is refused");
        assert!(read_secret("/nonexistent/x", &mut stdin_used).is_err());
        for (body, why) in [("short\n", "too short"), ("has space inside\n", "whitespace"), ("tab\there123\n", "control"), ("\n", "empty")] {
            let path = write_secret(dir.path(), "bad", body, 0o600);
            let secret = read_secret(&path, &mut stdin_used).unwrap();
            assert!(destination_token(&secret).is_err(), "{why}");
        }
        assert!(source_pair(&Secret("nocolon".into())).is_err());
        assert!(source_pair(&Secret("us er:pw".into())).is_err());
        assert!(source_pair(&Secret("user:".into())).is_err());
        assert_eq!(source_pair(&Secret("user:pass".into())).unwrap(), ("user".to_owned(), "pass".to_owned()));
        assert_eq!(format!("{:?}", Secret("hunter22".into())), "Secret(<redacted>)");
    }

    fn config_with(dir: &std::path::Path, mapping: &str) -> String {
        let cred = write_secret(dir, "dest", "fr1_abcdef123456\n", 0o600);
        format!(
            "destination:\n  url: http://127.0.0.1:3000\n  credential_file: {cred}\nsources:\n  hub:\n    url: https://registry-1.docker.io\nmappings:\n{mapping}"
        )
    }

    #[test]
    fn a_hostile_value_in_the_config_is_refused_before_any_client_exists() {
        let dir = tempfile::tempdir().unwrap();
        let good = format!("  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    pins:\n      - digest: sha256:{HEX}\n");
        validate(parse_config(&config_with(dir.path(), &good)).unwrap()).unwrap_or_else(|e| panic!("{e}"));
        let hostile = [
            format!("  - source: hub\n    repo: Library/Alpine\n    target: mirror/alpine\n    pins:\n      - digest: sha256:{HEX}\n"),
            format!("  - source: hub\n    repo: library/alpine\n    target: mirror/../etc\n    pins:\n      - digest: sha256:{HEX}\n"),
            format!("  - source: hub\n    repo: library/alpine\n    target: mirror//alpine\n    pins:\n      - digest: sha256:{HEX}\n"),
            "  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    pins:\n      - digest: sha256:zz\n".to_owned(),
            format!("  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    pins:\n      - digest: sha256:{HEX}\n        tag: \"../x\"\n"),
            "  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    tags: [\"a/b\"]\n".to_owned(),
            "  - source: nope\n    repo: library/alpine\n    target: mirror/alpine\n    tags: [latest]\n".to_owned(),
            "  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n".to_owned(),
            "  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    tags: [latest]\n    platforms: [\"linux\"]\n".to_owned(),
            format!("  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    platforms: [\"linux/amd64\"]\n    pins:\n      - digest: sha256:{HEX}\n"),
            "  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    filter: {latest: 2}\n".to_owned(),
            "  - source: hub\n    repo: library/alpine\n    target: mirror/alpine\n    tags: [latest]\n    surprise: 1\n".to_owned(),
        ];
        for mapping in hostile {
            let result = parse_config(&config_with(dir.path(), &mapping)).and_then(validate);
            assert!(result.is_err(), "must be refused: {mapping}");
        }
    }

    #[test]
    fn the_destination_must_be_https_or_loopback_and_its_credential_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let cred = write_secret(dir.path(), "dest", "fr1_abcdef123456\n", 0o600);
        let body = "mappings:\n  - source: hub\n    repo: a/b\n    target: c/d\n    tags: [latest]\nsources:\n  hub:\n    url: https://registry-1.docker.io\n";
        let plain = format!("destination:\n  url: http://registry.example\n  credential_file: {cred}\n{body}");
        assert!(parse_config(&plain).and_then(validate).is_err(), "http to a non-loopback host is refused");
        let loose = write_secret(dir.path(), "loose", "fr1_abcdef123456\n", 0o644);
        let loose_cfg = format!("destination:\n  url: http://127.0.0.1:3000\n  credential_file: {loose}\n{body}");
        assert!(parse_config(&loose_cfg).and_then(validate).is_err(), "a world-readable credential file is refused");
        assert!(parse_config(&format!("destination:\n  url: http://127.0.0.1:3000\n  credential_file: {cred}\n  token: inline\n{body}")).is_err());
    }
}
