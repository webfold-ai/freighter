//! Proxy cache and admission control for the Freighter OCI registry (phase P4; cargo feature `oci` only).
//!
//! One decorator, [`Guard`], implements the registry seam (`summ_server::seam::Registry`) over the real registry and adds two things, each
//! switched on by a file named in `service.oci`:
//!
//! - **Admission control** (`admission_file`): an allow-list of repositories, optionally pinned to manifest digests. A pull
//!   that the list does not allow is answered `403` with the OCI error code `DENIED` and a message that names the reason and the rule. Reads
//!   by tag are decided after the tag resolves, so a rule that pins digests holds whichever way the image is named. The policy is checked
//!   BEFORE any upstream fetch of the proxy cache for the repository level, and again on the resolved digest before any byte is served.
//! - **Proxy cache** (`proxy_file`): repositories under a configured prefix are a pull-through cache of an upstream registry, stored by
//!   digest in the registry's own store. A cache hit is served without contacting the upstream. A miss fetches from the upstream, checks the digest
//!   (a manifest pulled by digest must hash to it; a blob is verified by the store while it is written, and a mismatch stores nothing),
//!   stores, and serves. The proxy namespace is read-only for clients: every write there is `DENIED`.
//!
//! Limits, stated: a TAG is cached on first fetch and not revalidated (pin by digest for an immutable reference); the catalog is not
//! filtered by the admission policy; the policy is per repository and manifest, so a client that already knows a blob digest can read
//! it from any repository the policy allows (a mount from a repository the policy denies is refused); concurrent first requests for one
//! object are coalesced into one upstream fetch; a HEAD of a blob is answered from the descriptors of the cached manifest, so it can report a
//! size for a blob whose bytes are fetched on the first GET; the proxy namespaces live in a store of their own (`proxy-cache/`), apart from
//! the main registry, and are not listed in the catalog.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use freighter_oci_sync::{check_digest, check_registry_url, check_repo_name, ConfigError, SourceAuth};
use futures_util::{StreamExt as _, TryStreamExt as _};
use ocync_distribution::client::RegistryClient;
use ocync_distribution::digest::Digest as UpstreamDigest;
use ocync_distribution::spec::RepositoryName as UpstreamRepo;
use serde::Deserialize;
use summ_core::Digest;
use summ_server::range::ByteRange;
use summ_server::reference::Reference;
use summ_server::seam::{
    BlobRead, HistoryCursor, ManifestInfo, ManifestPut, ManifestStat, OpsError, OpsResult, Page, PullCountDay, PullCountScope, PurgeReport,
    Referrers, Registry, RepoDetail, RepoPage, TagEventInfo, TagInfo, UploadBody,
};

// ---------------------------------------------------------------------------------------------------------------------
// Admission policy

/// The admission policy file. Unknown keys are refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyFile {
    /// What a pull that no rule allows gets: `deny` (the default) or `allow` (a policy that only documents rules).
    #[serde(default)]
    pub default: DefaultAction,
    /// The allow rules.
    #[serde(default)]
    pub rules: Vec<RuleFile>,
}

/// The default of a policy.
#[derive(Debug, Default, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DefaultAction {
    /// Pulls no rule allows are denied.
    #[default]
    Deny,
    /// Pulls no rule allows are allowed.
    Allow,
}

/// One allow rule.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleFile {
    /// A short name, quoted in a denial.
    pub name: String,
    /// Repository patterns: an exact name, `prefix/*` (anything below `prefix/`), or `*` (every repository).
    pub repos: Vec<String>,
    /// If present, only these manifest digests (`sha256:<64 hex>`) are allowed for the repositories of this rule.
    #[serde(default)]
    pub digests: Vec<String>,
}

#[derive(Debug)]
struct Rule {
    name: String,
    patterns: Vec<Pattern>,
    digests: Vec<String>,
}

#[derive(Debug)]
enum Pattern {
    All,
    Exact(String),
    Below(String),
}

impl Pattern {
    fn matches(&self, repo: &str) -> bool {
        match self {
            Pattern::All => true,
            Pattern::Exact(name) => name == repo,
            Pattern::Below(prefix) => repo.strip_prefix(prefix.as_str()).is_some_and(|rest| rest.starts_with('/') && rest.len() > 1),
        }
    }
}

/// A validated admission policy.
#[derive(Debug)]
pub struct Policy {
    default: DefaultAction,
    rules: Vec<Rule>,
}

/// The verdict on a pull.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Allowed (by this rule, or by the policy default).
    Allow(String),
    /// Denied, with the reason that is sent to the client.
    Deny(String),
}

fn check_rule_name(name: &str) -> Result<(), ConfigError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(ConfigError(format!("rule name {name:?}: must match [a-z0-9][a-z0-9._-]{{0,63}}"))) }
}

impl Policy {
    /// Parse and validate a policy file's text.
    ///
    /// # Errors
    /// A message naming the offending value; the registry refuses to start with a policy it cannot read (fail closed).
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let file: PolicyFile = serde_yaml::from_str(text).map_err(|e| ConfigError(format!("admission policy: {e}")))?;
        let mut rules = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for rule in file.rules {
            check_rule_name(&rule.name)?;
            if !seen.insert(rule.name.clone()) {
                return Err(ConfigError(format!("admission policy: rule name {:?} is used twice", rule.name)));
            }
            if rule.repos.is_empty() {
                return Err(ConfigError(format!("admission policy: rule {:?} has no repos", rule.name)));
            }
            let mut patterns = Vec::new();
            for p in &rule.repos {
                patterns.push(if p == "*" {
                    Pattern::All
                } else if let Some(prefix) = p.strip_suffix("/*") {
                    check_repo_name(prefix)?;
                    Pattern::Below(prefix.to_owned())
                } else {
                    check_repo_name(p)?;
                    Pattern::Exact(p.clone())
                });
            }
            let mut digests = Vec::new();
            for d in &rule.digests {
                check_digest(d)?;
                digests.push(d.clone());
            }
            rules.push(Rule { name: rule.name, patterns, digests });
        }
        Ok(Self { default: file.default, rules })
    }

    /// Repository-level decision: may anything be pulled from `repo` (tags, blobs, referrers)? Denied only if no rule matches the repository
    /// and the default is deny.
    #[must_use]
    pub fn check_repo(&self, repo: &str) -> Verdict {
        if let Some(rule) = self.rules.iter().find(|r| r.patterns.iter().any(|p| p.matches(repo))) {
            return Verdict::Allow(rule.name.clone());
        }
        match self.default {
            DefaultAction::Allow => Verdict::Allow("default".to_owned()),
            DefaultAction::Deny => Verdict::Deny(format!("admission: repository \"{repo}\" is not in the allow-list (no rule matches it)")),
        }
    }

    /// Manifest-level decision: may the manifest `digest` of `repo` be pulled?
    #[must_use]
    pub fn check_manifest(&self, repo: &str, digest: &str) -> Verdict {
        let matching: Vec<&Rule> = self.rules.iter().filter(|r| r.patterns.iter().any(|p| p.matches(repo))).collect();
        if let Some(rule) = matching.iter().find(|r| r.digests.is_empty() || r.digests.iter().any(|d| d == digest)) {
            return Verdict::Allow(rule.name.clone());
        }
        if let Some(rule) = matching.first() {
            return Verdict::Deny(format!(
                "admission: manifest {digest} of repository \"{repo}\" is not allowed by rule \"{}\" (the rule pins other digests)",
                rule.name
            ));
        }
        match self.default {
            DefaultAction::Allow => Verdict::Allow("default".to_owned()),
            DefaultAction::Deny => Verdict::Deny(format!("admission: repository \"{repo}\" is not in the allow-list (no rule matches it)")),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Proxy configuration

/// The proxy configuration file. Unknown keys are refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyFile {
    /// The upstream registries.
    pub upstreams: Vec<UpstreamFile>,
    /// What a fetch from an upstream may take: size, silence and time. Every key is optional.
    #[serde(default)]
    pub limits: LimitsFile,
}

/// `limits:` of the proxy file. Unknown keys are refused. Applied to every fetch the cache makes on a miss, so an upstream that streams without
/// end, stalls or drips cannot fill the cache's disk or hold a request open.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsFile {
    /// The most bytes one blob fetched from an upstream may carry. Nothing past it is read or stored. Default 16 GiB (a layer is gigabytes).
    #[serde(default = "default_max_blob_bytes")]
    pub max_blob_bytes: u64,
    /// The longest an upstream may be silent: before it answers a request, and between two chunks of a body. Default 60 s.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// The longest one blob fetch may take in all, however steadily the bytes arrive. Default 3600 s.
    #[serde(default = "default_blob_deadline_secs")]
    pub blob_deadline_secs: u64,
}

fn default_max_blob_bytes() -> u64 {
    16 * 1024 * 1024 * 1024
}

fn default_idle_timeout_secs() -> u64 {
    60
}

fn default_blob_deadline_secs() -> u64 {
    3600
}

impl Default for LimitsFile {
    fn default() -> Self {
        Self { max_blob_bytes: default_max_blob_bytes(), idle_timeout_secs: default_idle_timeout_secs(), blob_deadline_secs: default_blob_deadline_secs() }
    }
}

/// The validated limits.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    max_blob_bytes: u64,
    idle: Duration,
    deadline: Duration,
}

impl LimitsFile {
    fn validate(&self) -> Result<Limits, ConfigError> {
        if self.max_blob_bytes == 0 || self.idle_timeout_secs == 0 || self.blob_deadline_secs == 0 {
            return Err(ConfigError("proxy config: limits.max_blob_bytes, idle_timeout_secs and blob_deadline_secs must be greater than zero".into()));
        }
        if self.idle_timeout_secs > self.blob_deadline_secs {
            return Err(ConfigError("proxy config: limits.idle_timeout_secs must not exceed limits.blob_deadline_secs".into()));
        }
        Ok(Limits { max_blob_bytes: self.max_blob_bytes, idle: Duration::from_secs(self.idle_timeout_secs), deadline: Duration::from_secs(self.blob_deadline_secs) })
    }
}

/// One upstream registry and the repository prefix it is cached under.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamFile {
    /// Repositories `<prefix>/<upstream repository>` are served from this upstream.
    pub prefix: String,
    /// Base URL, `https://...` (http only on a loopback address).
    pub url: String,
    /// Optional `username:password` file (owner-only, 0600). Absent = anonymous.
    pub credential_file: Option<String>,
    /// How the credential is presented (default: the Docker token exchange).
    #[serde(default)]
    pub auth: SourceAuth,
    /// Docker Hub style: `<prefix>/alpine` means `library/alpine` upstream.
    #[serde(default)]
    pub library_namespace: bool,
}

struct Upstream {
    prefix: String,
    client: Arc<RegistryClient>,
    library_namespace: bool,
}

/// What the guard needs to be built: an optional policy and an optional proxy configuration, both already validated.
pub struct GuardConfig {
    policy: Option<Policy>,
    upstreams: Vec<Upstream>,
    limits: Limits,
}

impl GuardConfig {
    /// Read and validate the files named in `service.oci`. `None` for a file that is not configured.
    ///
    /// # Errors
    /// A message naming the problem: the registry refuses to start rather than run without a policy it was told to enforce.
    pub fn load(proxy_file: Option<&std::path::Path>, admission_file: Option<&std::path::Path>) -> Result<Self, ConfigError> {
        let policy = match admission_file {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|e| ConfigError(format!("admission policy {}: {e}", path.display())))?;
                Some(Policy::parse(&text)?)
            }
            None => None,
        };
        let (upstreams, limits) = match proxy_file {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|e| ConfigError(format!("proxy config {}: {e}", path.display())))?;
                Self::parse_proxy(&text)?
            }
            None => (Vec::new(), LimitsFile::default().validate()?),
        };
        Ok(Self { policy, upstreams, limits })
    }

    /// Parse the proxy configuration text (credential files are read here).
    ///
    /// # Errors
    /// A message naming the problem.
    pub fn parse_upstreams(text: &str) -> Result<Vec<Upstream>, ConfigError> {
        Self::parse_proxy(text).map(|(upstreams, _)| upstreams)
    }

    /// Parse the proxy configuration text into its upstreams and its validated limits (credential files are read here).
    ///
    /// # Errors
    /// A message naming the problem.
    pub fn parse_proxy(text: &str) -> Result<(Vec<Upstream>, Limits), ConfigError> {
        let file: ProxyFile = serde_yaml::from_str(text).map_err(|e| ConfigError(format!("proxy config: {e}")))?;
        if file.upstreams.is_empty() {
            return Err(ConfigError("proxy config: at least one upstream is required".into()));
        }
        let limits = file.limits.validate()?;
        let mut out: Vec<Upstream> = Vec::new();
        for up in file.upstreams {
            check_repo_name(&up.prefix)?;
            for other in &out {
                let (a, b) = (other.prefix.as_str(), up.prefix.as_str());
                if a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/")) {
                    return Err(ConfigError(format!("proxy config: prefixes {a:?} and {b:?} overlap")));
                }
            }
            let url = check_registry_url(&up.url)?;
            let credential = match &up.credential_file {
                Some(path) => Some(freighter_oci_sync::read_credential_pair(path)?),
                None => None,
            };
            let client = freighter_oci_sync::registry_client(&url, credential.as_ref().map(|(u, p)| (u.as_str(), p.as_str())), up.auth)
                .map_err(|e| ConfigError(e.to_string()))?;
            out.push(Upstream { prefix: up.prefix, client, library_namespace: up.library_namespace });
        }
        Ok((out, limits))
    }

    /// Whether a proxy cache is configured (the caller then opens the cache store).
    #[must_use]
    pub fn has_proxy(&self) -> bool {
        !self.upstreams.is_empty()
    }

    /// Whether anything is configured.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.policy.is_some() || !self.upstreams.is_empty()
    }
}

/// Wrap `inner` with the configured admission policy and proxy cache. With nothing configured it returns `inner` itself.
/// # Errors
/// A message if an upstream is configured and no `cache` registry was given.
pub fn guard(inner: Arc<dyn Registry>, cache: Option<Arc<dyn Registry>>, config: GuardConfig) -> Result<Arc<dyn Registry>, String> {
    if !config.is_active() {
        return Ok(inner);
    }
    if !config.upstreams.is_empty() && cache.is_none() {
        return Err("a proxy cache is configured but no cache store was opened".to_owned());
    }
    if !config.upstreams.is_empty() && config.policy.is_none() {
        tracing::warn!("proxy cache is configured with NO admission policy (service.oci.admission_file): every authenticated client can pull any repository under the proxy prefixes through to the upstreams");
    }
    Ok(Arc::new(Guard { inner, cache, policy: config.policy, upstreams: config.upstreams, limits: config.limits, flights: Mutex::new(HashMap::new()) }))
}

// ---------------------------------------------------------------------------------------------------------------------
// The guard

struct Guard {
    inner: Arc<dyn Registry>,
    /// The store of the proxy namespaces: a registry of its own whose manifest validation is OFF, because a cached manifest is stored before the
    /// blobs it names (they are fetched when a client asks for them). `None` when no upstream is configured.
    cache: Option<Arc<dyn Registry>>,
    policy: Option<Policy>,
    upstreams: Vec<Upstream>,
    /// What a fetch from an upstream may take (size, silence, time).
    limits: Limits,
    /// One lock per object being fetched, so concurrent first requests make one upstream fetch.
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

fn denied(reason: String) -> OpsError {
    OpsError::Denied { reason }
}

/// An upstream that misbehaved, as the client of the cache sees it: a `502` that names the reason. `reason` is one of this file's fixed texts, never
/// an upstream's own words, an address or a credential (those go to the log).
fn upstream(reason: &str) -> OpsError {
    OpsError::Upstream { reason: reason.to_owned() }
}

impl Guard {
    fn admit_repo(&self, name: &str) -> OpsResult<()> {
        match self.policy.as_ref().map(|p| p.check_repo(name)) {
            Some(Verdict::Deny(reason)) => Err(denied(reason)),
            _ => Ok(()),
        }
    }

    fn admit_manifest(&self, name: &str, digest: &Digest) -> OpsResult<()> {
        match self.policy.as_ref().map(|p| p.check_manifest(name, &digest.to_string())) {
            Some(Verdict::Deny(reason)) => Err(denied(reason)),
            _ => Ok(()),
        }
    }

    /// The registry that holds `name`: the cache store for a proxy namespace, the main registry for everything else.
    fn store(&self, name: &str) -> &Arc<dyn Registry> {
        match (&self.cache, self.upstream_for(name)) {
            (Some(cache), Some(_)) => cache,
            _ => &self.inner,
        }
    }

    fn upstream_for(&self, name: &str) -> Option<(&Upstream, String)> {
        self.upstreams.iter().find_map(|up| {
            let rest = name.strip_prefix(up.prefix.as_str())?.strip_prefix('/')?;
            if rest.is_empty() {
                return None;
            }
            let repo = if up.library_namespace && !rest.contains('/') { format!("library/{rest}") } else { rest.to_owned() };
            Some((up, repo))
        })
    }

    fn read_only(&self, name: &str) -> OpsResult<()> {
        if self.upstream_for(name).is_some() {
            return Err(denied(format!("proxy: repository \"{name}\" is a read-only pull-through cache; it cannot be written")));
        }
        Ok(())
    }

    async fn flight(&self, key: String) -> Arc<tokio::sync::Mutex<()>> {
        let mut flights = self.flights.lock().expect("flights lock");
        Arc::clone(flights.entry(key).or_default())
    }

    /// Fetch a manifest from the upstream into the store. `Ok(())` when it is stored. The pull has its own size cap (the lifted client reads at most 4 MiB);
    /// here it also has a deadline.
    async fn fetch_manifest(&self, up: &Upstream, upstream_repo: &str, name: &str, reference: &Reference) -> OpsResult<()> {
        let repo = UpstreamRepo::new(upstream_repo.to_owned()).map_err(|e| OpsError::Internal(format!("upstream repository name: {e}")))?;
        let pulled = match tokio::time::timeout(self.limits.deadline, up.client.manifest_pull(&repo, &reference.to_string())).await {
            Err(_) => {
                tracing::error!(repo = %name, reference = %reference, "proxy cache: the upstream did not deliver the manifest within limits.blob_deadline_secs");
                return Err(upstream("the upstream did not deliver the manifest in time"));
            }
            Ok(Err(e)) if e.is_not_found() => return Err(OpsError::ManifestUnknown),
            Ok(Err(e)) => {
                tracing::error!(repo = %name, reference = %reference, error = %e, "proxy cache: the upstream manifest pull failed");
                return Err(upstream("the upstream refused or failed the manifest request"));
            }
            Ok(Ok(pulled)) => pulled,
        };
        tracing::info!(repo = %name, reference = %reference, digest = %pulled.digest, "proxy cache miss: manifest fetched from the upstream");
        self.store(name)
            .put_manifest(name, reference, pulled.media_type.as_str(), &[], Bytes::from(pulled.raw_bytes))
            .await
            .map(|_| ())
    }

    /// Fetch a blob from the upstream into the store; the store verifies the digest while it writes.
    ///
    /// Bounded on every side, and nothing is stored or served on a failure (the store removes a partial file, and the client is served only after the
    /// whole blob is stored and verified):
    /// - size: when a cached manifest names the blob here, the fetch must carry exactly the descriptor's bytes; whatever the descriptor says, the
    ///   fetch is cut at `limits.max_blob_bytes` (a descriptor above it is refused before the upstream is asked);
    /// - silence: the upstream must answer, and send each next chunk, within `limits.idle_timeout_secs`;
    /// - time: the whole fetch within `limits.blob_deadline_secs`.
    async fn fetch_blob(&self, up: &Upstream, upstream_repo: &str, name: &str, digest: &Digest) -> OpsResult<()> {
        let repo = UpstreamRepo::new(upstream_repo.to_owned()).map_err(|e| OpsError::Internal(format!("upstream repository name: {e}")))?;
        let wire: UpstreamDigest =
            digest.to_string().parse().map_err(|e| OpsError::Internal(format!("digest {digest}: {e}")))?;
        let limits = self.limits;
        // The size the cached manifest declares for this blob, when one names it here (`stat_blob` answers from the descriptors).
        let declared = self.store(name).stat_blob(name, digest).await.ok();
        if declared.is_some_and(|size| size > limits.max_blob_bytes) {
            tracing::error!(repo = %name, %digest, declared = ?declared, max = limits.max_blob_bytes, "proxy cache: the descriptor declares a blob larger than limits.max_blob_bytes; the upstream was not asked");
            return Err(upstream("the blob is larger than limits.max_blob_bytes"));
        }
        let deadline = Instant::now() + limits.deadline;
        let stream = match tokio::time::timeout(limits.idle, up.client.blob_pull(&repo, &wire)).await {
            Err(_) => {
                tracing::error!(repo = %name, %digest, "proxy cache: the upstream did not answer the blob request within limits.idle_timeout_secs");
                return Err(upstream("the upstream did not answer in time"));
            }
            Ok(Err(e)) if e.is_not_found() => return Err(OpsError::BlobUnknown),
            Ok(Err(e)) => {
                tracing::error!(repo = %name, %digest, error = %e, "proxy cache: the upstream blob request failed");
                return Err(upstream("the upstream refused or failed the blob request"));
            }
            Ok(Ok(stream)) => stream,
        };
        tracing::info!(repo = %name, %digest, "proxy cache miss: blob streamed from the upstream");
        // Why the body stopped, kept here because the store only sees an I/O error.
        let failure: Arc<Mutex<Option<&'static str>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&failure);
        let guarded = futures_util::stream::unfold(Box::pin(stream), move |mut body| {
            let slot = Arc::clone(&slot);
            async move {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    *slot.lock().expect("failure slot") = Some("the upstream blob did not arrive within limits.blob_deadline_secs");
                    return Some((Err(std::io::Error::other("deadline")), body));
                }
                let wait = limits.idle.min(remaining);
                match tokio::time::timeout(wait, body.next()).await {
                    Ok(Some(Ok(chunk))) => Some((Ok(chunk), body)),
                    Ok(Some(Err(e))) => {
                        tracing::error!(error = %e, "proxy cache: the upstream blob stream failed");
                        *slot.lock().expect("failure slot") = Some("the upstream blob stream failed");
                        Some((Err(std::io::Error::other("upstream stream")), body))
                    }
                    Ok(None) => None,
                    Err(_) => {
                        *slot.lock().expect("failure slot") = Some(if wait < limits.idle {
                            "the upstream blob did not arrive within limits.blob_deadline_secs"
                        } else {
                            "the upstream stalled for longer than limits.idle_timeout_secs"
                        });
                        Some((Err(std::io::Error::other("timeout")), body))
                    }
                }
            }
        });
        let body = Body::from_stream(guarded);
        let stored = self.store(name).put_blob(name, digest, UploadBody { body, declared, limit: Some(limits.max_blob_bytes) }).await;
        match stored {
            Ok(()) => Ok(()),
            Err(e) => {
                let named = *failure.lock().expect("failure slot");
                tracing::error!(repo = %name, %digest, error = ?e, reason = ?named, "proxy cache: the blob fetch failed; nothing was stored");
                Err(match (named, e) {
                    (Some(reason), _) => upstream(reason),
                    (None, OpsError::BodyTooLarge { .. }) => upstream("the upstream blob is larger than limits.max_blob_bytes"),
                    (None, OpsError::SizeMismatch { .. }) => upstream("the upstream blob does not carry the size its descriptor declares"),
                    (None, OpsError::BodyIncomplete(_)) => upstream("the upstream blob ended early"),
                    (None, OpsError::DigestMismatch) => upstream("the upstream blob does not hash to the digest requested"),
                    (None, other) => other,
                })
            }
        }
    }
}

#[async_trait]
impl Registry for Guard {
    async fn repositories(&self, last: Option<&str>, limit: usize) -> OpsResult<Page<String>> {
        self.inner.repositories(last, limit).await
    }

    async fn tags(&self, name: &str, last: Option<&str>, limit: usize) -> OpsResult<Page<String>> {
        self.admit_repo(name)?;
        self.store(name).tags(name, last, limit).await
    }

    async fn delete_repository(&self, name: &str) -> OpsResult<()> {
        self.read_only(name)?;
        self.store(name).delete_repository(name).await
    }

    async fn purge(&self, dry_run: bool) -> OpsResult<PurgeReport> {
        self.inner.purge(dry_run).await
    }

    async fn last_purge(&self) -> OpsResult<Option<PurgeReport>> {
        self.inner.last_purge().await
    }

    async fn stat_manifest(&self, name: &str, reference: &Reference) -> OpsResult<ManifestStat> {
        self.admit_repo(name)?;
        let found = match self.store(name).stat_manifest(name, reference).await {
            Err(OpsError::ManifestUnknown | OpsError::RepoUnknown) if self.upstream_for(name).is_some() => None,
            other => Some(other?),
        };
        let stat = match found {
            Some(stat) => stat,
            None => {
                let (up, repo) = self.upstream_for(name).expect("checked above");
                let flight = self.flight(format!("m:{name}:{reference}")).await;
                let _held = flight.lock().await;
                match self.store(name).stat_manifest(name, reference).await {
                    Ok(stat) => stat,
                    Err(OpsError::ManifestUnknown | OpsError::RepoUnknown) => {
                        self.fetch_manifest(up, &repo, name, reference).await?;
                        self.store(name).stat_manifest(name, reference).await?
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        self.admit_manifest(name, &stat.digest)?;
        Ok(stat)
    }

    async fn get_manifest(&self, name: &str, reference: &Reference) -> OpsResult<(ManifestStat, Bytes)> {
        self.admit_repo(name)?;
        let first = self.store(name).get_manifest(name, reference).await;
        let got = match first {
            Err(OpsError::ManifestUnknown | OpsError::RepoUnknown) if self.upstream_for(name).is_some() => {
                let (up, repo) = self.upstream_for(name).expect("checked above");
                let flight = self.flight(format!("m:{name}:{reference}")).await;
                let _held = flight.lock().await;
                match self.store(name).get_manifest(name, reference).await {
                    Ok(got) => got,
                    Err(OpsError::ManifestUnknown | OpsError::RepoUnknown) => {
                        self.fetch_manifest(up, &repo, name, reference).await?;
                        self.store(name).get_manifest(name, reference).await?
                    }
                    Err(e) => return Err(e),
                }
            }
            other => other?,
        };
        self.admit_manifest(name, &got.0.digest)?;
        Ok(got)
    }

    async fn put_manifest(&self, name: &str, reference: &Reference, content_type: &str, tags: &[String], body: Bytes) -> OpsResult<ManifestPut> {
        self.read_only(name)?;
        self.store(name).put_manifest(name, reference, content_type, tags, body).await
    }

    async fn delete_manifest(&self, name: &str, reference: &Reference) -> OpsResult<()> {
        self.read_only(name)?;
        self.store(name).delete_manifest(name, reference).await
    }

    async fn stat_blob(&self, name: &str, digest: &Digest) -> OpsResult<u64> {
        self.admit_repo(name)?;
        match self.store(name).stat_blob(name, digest).await {
            Err(OpsError::BlobUnknown | OpsError::RepoUnknown) if self.upstream_for(name).is_some() => {
                let (up, repo) = self.upstream_for(name).expect("checked above");
                let flight = self.flight(format!("b:{name}:{digest}")).await;
                let _held = flight.lock().await;
                match self.store(name).stat_blob(name, digest).await {
                    Ok(size) => Ok(size),
                    Err(OpsError::BlobUnknown | OpsError::RepoUnknown) => {
                        self.fetch_blob(up, &repo, name, digest).await?;
                        self.store(name).stat_blob(name, digest).await
                    }
                    Err(e) => Err(e),
                }
            }
            other => other,
        }
    }

    async fn get_blob(&self, name: &str, digest: &Digest, window: Option<ByteRange>) -> OpsResult<BlobRead> {
        self.admit_repo(name)?;
        match self.store(name).get_blob(name, digest, window.clone()).await {
            Err(OpsError::BlobUnknown | OpsError::RepoUnknown) if self.upstream_for(name).is_some() => {
                let (up, repo) = self.upstream_for(name).expect("checked above");
                let flight = self.flight(format!("b:{name}:{digest}")).await;
                let _held = flight.lock().await;
                // `stat_blob` answers from the cached manifest's descriptors, so it can say "present" for a blob whose bytes are not here
                // yet: the decision to fetch is the read itself, retried under the flight lock in case another request just filled it.
                match self.store(name).get_blob(name, digest, window.clone()).await {
                    Err(OpsError::BlobUnknown | OpsError::RepoUnknown) => {
                        self.fetch_blob(up, &repo, name, digest).await?;
                        self.store(name).get_blob(name, digest, window).await
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    async fn delete_blob(&self, name: &str, digest: &Digest) -> OpsResult<()> {
        self.read_only(name)?;
        self.store(name).delete_blob(name, digest).await
    }

    async fn mount_blob(&self, name: &str, digest: &Digest, from: Option<&str>) -> OpsResult<bool> {
        self.read_only(name)?;
        if let Some(source) = from {
            // a mount reads the blob of `from`: a repository the policy denies is not a source
            self.admit_repo(source)?;
        }
        self.store(name).mount_blob(name, digest, from).await
    }

    async fn create_upload(&self, name: &str, id: &str, algorithm: &str) -> OpsResult<()> {
        self.read_only(name)?;
        self.store(name).create_upload(name, id, algorithm).await
    }

    async fn upload_offset(&self, name: &str, id: &str) -> OpsResult<u64> {
        self.store(name).upload_offset(name, id).await
    }

    async fn append_upload(&self, name: &str, id: &str, expected_offset: u64, body: UploadBody) -> OpsResult<u64> {
        self.read_only(name)?;
        self.store(name).append_upload(name, id, expected_offset, body).await
    }

    async fn finish_upload(&self, name: &str, id: &str, expected_offset: u64, body: UploadBody, digest: &Digest) -> OpsResult<()> {
        self.read_only(name)?;
        self.store(name).finish_upload(name, id, expected_offset, body, digest).await
    }

    async fn cancel_upload(&self, name: &str, id: &str) -> OpsResult<()> {
        self.store(name).cancel_upload(name, id).await
    }

    async fn put_blob(&self, name: &str, digest: &Digest, body: UploadBody) -> OpsResult<()> {
        self.read_only(name)?;
        self.store(name).put_blob(name, digest, body).await
    }

    async fn referrers(
        &self,
        name: &str,
        subject: &Digest,
        artifact_type: Option<&str>,
        last: Option<&Digest>,
        limit: usize,
    ) -> OpsResult<Referrers> {
        self.admit_repo(name)?;
        self.store(name).referrers(name, subject, artifact_type, last, limit).await
    }

    async fn repository_summaries(&self, query: &str, last: Option<&str>, limit: usize) -> OpsResult<RepoPage> {
        self.inner.repository_summaries(query, last, limit).await
    }

    async fn repository_detail(&self, name: &str) -> OpsResult<RepoDetail> {
        self.store(name).repository_detail(name).await
    }

    async fn tag_details(&self, name: &str, last: Option<&str>, limit: usize) -> OpsResult<Page<TagInfo>> {
        self.store(name).tag_details(name, last, limit).await
    }

    async fn manifest_details(&self, name: &str, last: Option<&Digest>, limit: usize) -> OpsResult<Page<ManifestInfo>> {
        self.store(name).manifest_details(name, last, limit).await
    }

    async fn manifest_detail(&self, name: &str, reference: &Reference) -> OpsResult<ManifestInfo> {
        self.store(name).manifest_detail(name, reference).await
    }

    async fn tag_history(
        &self,
        name: &str,
        reference: &Reference,
        before: Option<u64>,
        last: Option<&str>,
        limit: usize,
    ) -> OpsResult<(Vec<TagEventInfo>, Option<HistoryCursor>)> {
        self.store(name).tag_history(name, reference, before, last, limit).await
    }

    async fn pull_counts(&self, name: &str, scope: &PullCountScope, from_day: u16, days: u16) -> OpsResult<Vec<PullCountDay>> {
        self.store(name).pull_counts(name, scope, from_day, days).await
    }
}

/// A one-line description of a policy, for the startup log.
#[must_use]
pub fn describe(config: &GuardConfig) -> BTreeMap<&'static str, String> {
    let mut m = BTreeMap::new();
    m.insert("admission", config.policy.as_ref().map_or_else(|| "off".to_owned(), |p| format!("on, {} rule(s), default {:?}", p.rules.len(), p.default)));
    m.insert("proxy", if config.upstreams.is_empty() { "off".to_owned() } else { format!("on, {} upstream(s): {}", config.upstreams.len(), config.upstreams.iter().map(|u| u.prefix.as_str()).collect::<Vec<_>>().join(", ")) });
    m.insert(
        "limits",
        format!("max_blob_bytes={} idle_timeout={}s blob_deadline={}s", config.limits.max_blob_bytes, config.limits.idle.as_secs(), config.limits.deadline.as_secs()),
    );
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HEX_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn policy() -> Policy {
        Policy::parse(&format!(
            "rules:\n  - name: base\n    repos: [\"mirror/*\", \"proxy/hub/library/alpine\"]\n  - name: pinned\n    repos: [\"apps/web\"]\n    digests: [\"sha256:{HEX_A}\"]\n"
        ))
        .unwrap()
    }

    #[test]
    fn the_allow_list_decides_by_repository_and_by_pinned_digest() {
        let p = policy();
        assert!(matches!(p.check_repo("mirror/alpine"), Verdict::Allow(r) if r == "base"));
        assert!(matches!(p.check_repo("mirror/a/b/c"), Verdict::Allow(_)));
        assert!(matches!(p.check_repo("proxy/hub/library/alpine"), Verdict::Allow(_)));
        for denied in ["mirror", "mirrors/x", "other/app", "proxy/hub/library/alpine2", "apps/webx", ""] {
            assert!(matches!(p.check_repo(denied), Verdict::Deny(_)), "{denied:?}");
        }
        // a pinned rule allows the repository but only that digest
        assert!(matches!(p.check_repo("apps/web"), Verdict::Allow(_)));
        assert!(matches!(p.check_manifest("apps/web", &format!("sha256:{HEX_A}")), Verdict::Allow(r) if r == "pinned"));
        match p.check_manifest("apps/web", &format!("sha256:{HEX_B}")) {
            Verdict::Deny(reason) => assert!(reason.contains("rule \"pinned\"") && reason.contains(HEX_B), "{reason}"),
            other => panic!("{other:?}"),
        }
        // an unpinned rule allows every digest of its repositories
        assert!(matches!(p.check_manifest("mirror/alpine", &format!("sha256:{HEX_B}")), Verdict::Allow(_)));
    }

    #[test]
    fn the_default_is_deny_and_a_denial_names_the_reason() {
        let p = Policy::parse("rules: []\n").unwrap();
        match p.check_repo("any/repo") {
            Verdict::Deny(reason) => assert!(reason.contains("not in the allow-list") && reason.contains("any/repo"), "{reason}"),
            other => panic!("{other:?}"),
        }
        let open = Policy::parse("default: allow\nrules: []\n").unwrap();
        assert!(matches!(open.check_repo("any/repo"), Verdict::Allow(_)));
    }

    #[test]
    fn a_hostile_or_malformed_policy_is_refused_at_load() {
        let bad = [
            "rules:\n  - name: r\n    repos: [\"Mirror/*\"]\n",
            "rules:\n  - name: r\n    repos: [\"a/../b\"]\n",
            "rules:\n  - name: r\n    repos: [\"a//b\"]\n",
            "rules:\n  - name: r\n    repos: []\n",
            "rules:\n  - name: r\n    repos: [\"a\"]\n    digests: [\"sha256:zz\"]\n",
            "rules:\n  - name: r\n    repos: [\"a\"]\n    digests: [\"sha512:abcd\"]\n",
            "rules:\n  - name: \"R R\"\n    repos: [\"a\"]\n",
            "rules:\n  - name: r\n    repos: [\"a\"]\n  - name: r\n    repos: [\"b\"]\n",
            "default: maybe\n",
            "rules:\n  - name: r\n    repos: [\"a\"]\n    surprise: 1\n",
            "not: [valid\n",
        ];
        for text in bad {
            assert!(Policy::parse(text).is_err(), "must be refused: {text}");
        }
    }

    #[test]
    fn proxy_prefixes_must_not_overlap_and_urls_must_be_https_or_loopback() {
        let two = "upstreams:\n  - prefix: proxy/hub\n    url: https://registry-1.docker.io\n  - prefix: proxy/hub/sub\n    url: https://ghcr.io\n";
        assert!(GuardConfig::parse_upstreams(two).is_err());
        assert!(GuardConfig::parse_upstreams("upstreams:\n  - prefix: proxy/hub\n    url: http://registry.example\n").is_err());
        assert!(GuardConfig::parse_upstreams("upstreams:\n  - prefix: Proxy/Hub\n    url: https://registry-1.docker.io\n").is_err());
        assert!(GuardConfig::parse_upstreams("upstreams: []\n").is_err());
        assert!(GuardConfig::parse_upstreams("upstreams:\n  - prefix: proxy/hub\n    url: https://registry-1.docker.io\n    token: x\n").is_err());
        let ok = GuardConfig::parse_upstreams("upstreams:\n  - prefix: proxy/hub\n    url: https://registry-1.docker.io\n    library_namespace: true\n").unwrap();
        assert_eq!(ok.len(), 1);
    }

    #[test]
    fn limits_default_to_a_bounded_fetch_and_a_nonsensical_limit_is_refused() {
        let l = LimitsFile::default().validate().unwrap();
        assert_eq!((l.max_blob_bytes, l.idle.as_secs(), l.deadline.as_secs()), (16 * 1024 * 1024 * 1024, 60, 3600));
        let parse = |text: &str| GuardConfig::parse_proxy(&format!("upstreams:\n  - prefix: proxy/hub\n    url: http://127.0.0.1:1\n{text}"));
        let (_, l) = parse("limits:\n  max_blob_bytes: 1048576\n  idle_timeout_secs: 2\n  blob_deadline_secs: 9\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((l.max_blob_bytes, l.idle.as_secs(), l.deadline.as_secs()), (1_048_576, 2, 9));
        for bad in [
            "limits:\n  max_blob_bytes: 0\n",
            "limits:\n  idle_timeout_secs: 0\n",
            "limits:\n  idle_timeout_secs: 100\n  blob_deadline_secs: 10\n",
            "limits:\n  max_blob: 5\n",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

}
