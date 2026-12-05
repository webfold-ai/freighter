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
