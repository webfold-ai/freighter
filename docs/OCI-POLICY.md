# OCI proxy cache and admission control (phase P4)

Both exist only with the cargo feature `oci` AND `service.oci.enabled: true`, and each is switched on by a file named under `service.oci`:

```yaml
service:
  oci:
    enabled: true
    data_dir: /var/lib/freighter/oci
    proxy_file: /etc/freighter/oci-proxy.yaml        # optional
    admission_file: /etc/freighter/oci-admission.yaml # optional
```

A file that is named but missing, unreadable or invalid stops the registry from starting (fail closed). `proxy_file` or `admission_file` with `enabled: false`, or in a binary built without `oci`, is refused too: a policy that is not enforced is never ignored. Neither file is re-read while the registry runs.

## Admission control

An allow-list of repositories, optionally pinned to manifest digests, applied to PULLS (manifest and blob reads, tag lists, referrers, and a mount's source repository). A pull the list does not allow gets `403` with the OCI error code `DENIED` and a message that names the reason and the rule. Pushes are not affected (they are authorized per repository by the credential).

```yaml
default: deny            # optional; deny (the default) or allow
rules:
  - name: base-images    # [a-z0-9][a-z0-9._-]{0,63}, unique, quoted in a denial
    repos: ["mirror/*", "proxy/hub/alpine"]   # an exact name, "prefix/*" (anything below prefix/), or "*"
  - name: web-pinned
    repos: ["apps/web"]
    digests: ["sha256:<64 lowercase hex>"]     # if present, only these manifest digests of those repositories
```
- A repository no rule matches is denied (default `deny`) before anything else happens, so a denied proxy repository costs no upstream request.
- A manifest is decided on its resolved digest, so a rule with `digests` holds whether the image is named by tag or by digest; a denied manifest is never sent.
- Not covered, stated: the catalog (`/v2/_catalog`) is not filtered; the policy is per repository and manifest, so a client that already knows a blob digest can read that blob from any repository the policy allows.

## Proxy cache

Repositories `<prefix>/<upstream repository>` are a pull-through cache of an upstream registry.

```yaml
upstreams:
  - prefix: proxy/hub                 # lowercase OCI name; prefixes must not overlap
    url: https://registry-1.docker.io # https, or http on a loopback address only
    library_namespace: true           # proxy/hub/alpine means library/alpine upstream
    credential_file: /etc/freighter/hub-pull   # optional "username:password", owner-only (0600), never argv or environment
    auth: token-exchange              # or: basic
```
- A hit is served from the store with no upstream request. A miss fetches from the upstream, checks the digest (a manifest requested by digest must hash to it; a blob is verified by the store while it is written and a mismatch stores nothing), stores, and serves. A refused fetch caches nothing.
- The proxy namespace is read-only for clients (a write, delete or mount into it is `DENIED`).
- Tags are cached on first fetch and not revalidated: pin by digest for an immutable reference.
- The cache lives in its own store under `<data_dir>/proxy-cache` (manifests are stored before the blobs they name, so reference validation is off there and only there) and is not listed in the catalog. A HEAD of a blob is answered from the descriptors of the cached manifest, so it can report a size for a blob whose bytes are fetched on the first GET.
- Concurrent first requests for one object make one upstream fetch.
- Nothing evicts: the cache grows; removing a repository is not possible through the registry (it is read-only), so a size limit and eviction are a later phase.

## Limits on what an upstream may send (`limits:` in the proxy file)

A fetch on a cache MISS is bounded in size, silence and time, so a hostile or broken upstream cannot fill the cache's disk or hold a request open. Every key is optional:

```yaml
upstreams:
  - prefix: proxy/hub
    url: https://registry-1.docker.io
limits:
  max_blob_bytes: 17179869184   # default 16 GiB: nothing past it is read or stored
  idle_timeout_secs: 60         # default: the longest the upstream may be silent (before it answers, and between two chunks)
  blob_deadline_secs: 3600      # default: the longest one blob fetch may take in all, however steadily the bytes arrive
```

- **Size.** When a cached manifest names the blob, the fetch must carry exactly the descriptor's bytes (a shorter or longer body is refused); a descriptor above `max_blob_bytes` is refused before the
  upstream is asked. Whatever the descriptor says, the fetch is cut at `max_blob_bytes`; with no descriptor (a digest no cached manifest names) only that cap applies.
- **Silence and time.** The upstream must answer, and send each next chunk, within `idle_timeout_secs`, and the whole fetch must end within `blob_deadline_secs`. A manifest pull has the deadline too.
  `idle_timeout_secs` may not exceed `blob_deadline_secs`; zero is refused.
- **On any failure** nothing is stored (the partial file is removed) and the client receives no bytes of the failed fetch: it is answered only after the whole blob is stored and verified. The answer is a
  `502` whose message is one of these texts (never the upstream's words, its address or a credential; those go to the server log): "the blob is larger than limits.max_blob_bytes", "the upstream blob does not
  carry the size its descriptor declares", "the upstream stalled for longer than limits.idle_timeout_secs", "the upstream blob did not arrive within limits.blob_deadline_secs", "the upstream did not answer in
  time", "the upstream blob does not hash to the digest requested", "the upstream refused or failed the blob request". The same URL asked again is a fresh fetch.

## Read this before you turn the proxy on (review of #15)

- **A proxy file with NO admission file starts with no admission at all**: every authenticated client can pull any repository under the proxy prefixes through to the configured upstreams. The registry logs a WARNING at startup when that is the configuration. Name an `admission_file` unless an open pull-through for every credential is what you want.
- **Allowed-but-unknown answers 404, not-listed answers 403**: a client can learn the allow-list one repository name at a time (a name the list allows and the upstream or cache lacks is `404`, a name it does not allow is `403`). That is inherent to deciding by repository name; the list is not a secret from an authenticated client.
- **A pinned-digest rule denies only AFTER the fetch**: the upstream is asked for the manifest and the manifest is stored first (bounded by the 4 MiB manifest cap; the cache has no eviction), then the digest is checked. A blob of the unpinned image can still be fetched by digest from the pinned repository: the pin is on manifests, not on blob digests.
- **`max_blob_bytes` defaults to 16 GiB.** With no cached manifest naming a blob, only that cap bounds it, per digest, into a store with no eviction: for an upstream you do not trust, set a smaller value.
- **Manifest requests** have the total deadline (`blob_deadline_secs`, default 3600 s) but no idle timeout of their own.
- **Open follow-ups, not fixed here:** the per-object lock table is never pruned; a manifest stall holds other requests for the same object up to the deadline (the lock is held across the fetch); an upstream failure is answered with the OCI code `UNSUPPORTED` and status `502` (the spec has no code that reads as "temporarily unavailable"; clients should go by the status).
