# Changes that operators and clients can observe

## axum 0.8 (P1a, #10)
The server moved from axum 0.7.9 to 0.8. Cargo behaviour is unchanged (same status codes on a 28-request matrix, the staging proof passes before and after),
but these observable details differ. They are listed here so that a dashboard, alert rule or client expectation can be checked against them.

### Metrics: the `endpoint` label of `freighter_request_duration_seconds`
The label is the router's matched path, and axum 0.8 spells path parameters differently. Series are recorded under the new strings; existing series under the old strings stop receiving samples.

| Old `endpoint` value (axum 0.7) | New `endpoint` value (axum 0.8) |
| --- | --- |
| `/index/*crate_index_path` | `/index/{*crate_index_path}` |
| `/downloads/:name/:version` | `/downloads/{name}/{version}` |
| `/api/v1/crates/:crate_name/:version/yank` | `/api/v1/crates/{crate_name}/{version}/yank` |
| `/api/v1/crates/:crate_name/:version/unyank` | `/api/v1/crates/{crate_name}/{version}/unyank` |
| `/api/v1/crates/:crate_name/owners` | `/api/v1/crates/{crate_name}/owners` |

Unchanged: `/`, `/me`, `/all`, `/healthcheck`, `/api/v1/crates`, `/api/v1/crates/new`, `/api/v1/crates/account`. Any query or alert that selects the old values by
equality or regex needs the new spelling (or a regex covering both during a transition). No compatibility relabelling is added: no consumer of these strings was found in the
webfold-ai and Ptyktos repositories (see the PR for what was searched).

### Responses
- `GET /index/config.json/` (trailing slash) is now answered by the index handler: 404 with a 27-byte body, where axum 0.7 answered 404 with a 51-byte body. Status unchanged.
- A malformed version in a path parameter (for example in a download URL) still answers 400, but the rejection body text is longer (72 -> 121 bytes).
- The `server` response header is now `axum/0.8` (it was the literal `axum/0.7`, which was already stale for axum 0.7.9).

## OCI Distribution surface (P1b): new, OFF by default
A second API surface, `/v2/...`, can be mounted by the Freighter server. It exists only when BOTH of these hold, so a deployment cannot expose it by accident:
the binary was built with the cargo feature `oci`, and `service.oci.enabled: true` (with `service.oci.data_dir`) is in the configuration. A binary built without the feature that is
configured with `enabled: true`, or `enabled: true` with `auth_required: false`, refuses to start. With the surface off, every cargo route answers as before.

- Authentication and authorization use the same `AuthProvider` as the Cargo API through a new resource-based method, `authorize(token, Resource, Verb)`, whose default maps onto the
  existing crate methods (pull and list need a valid credential, push is `publish`, delete is `auth_yank`). An OCI repository is recorded under the key `oci:<name>`, which no crate name can have.
  Credentials: HTTP Basic (the password is the token, as docker/containerd/skopeo/crane send), Bearer, or a bare token.
- Not mounted in P1b: the discovery API, the web UI, pull counters, purge and the repository sweeper (blobs of deleted manifests stay on disk).
- Storage is local: blobs and staged uploads are summ's own filesystem blob store and the metadata is RocksDB, both under `service.oci.data_dir`. These are recorded interim exceptions to
  "durable state is iotaDB" (docs/REGISTRY-PLAN.md); the iotaDB S3 face cannot store a large layer today (item 204).
- A rollback to a binary that does not know the `oci` key silently serves without the surface (unknown configuration keys are ignored); the cargo routes are unaffected.
