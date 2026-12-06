// SPDX-License-Identifier: Apache-2.0
// Lifted from clowdhaus/ocync crates/ocync-distribution at 37474712c70d1d1e8d21cc0b5359e528496ed068; see UPSTREAM.md
//! Tag listing with pagination for OCI repositories.

use serde::Deserialize;

use crate::aimd::RegistryAction;
use crate::client::RegistryClient;
use crate::error::Error;
use crate::retry::{Budgeted, MAX_LISTING_RETRIES, RetryBudget, retrying};
use crate::spec::RepositoryName;

/// Maximum number of tag list pages to follow before treating the pagination
/// as broken (e.g. a registry returning a self-referencing `Link: rel="next"`).
const MAX_TAG_PAGES: usize = 10_000;

// The tag listing deliberately sends no `n`.
//
// Asking for a page size can only cost round trips, never save them, because
// the registries answer a request without `n` at least as generously as one
// with it. Measured 2026-08-28:
//
// - Docker Hub returns every tag in one response with no `Link` header
//   (`library/python`, 3,911 tags, 1 request). With `n=1000` the same
//   listing takes 4.
// - `distribution/distribution` sets its internal limit to -1 when `n` is
//   absent and lists all tags; `maxtags` is applied only to an explicit `n`.
//   Harbor, GitLab, Quay and self-hosted `registry:2` inherit that.
// - ECR Public already pages at 1000 without being asked
//   (`docker/library/python`), and ECR rejects an `n` above 1000, so the
//   largest value it would accept changes nothing.
//
// So there is no registry where sending `n` helps and two large families
// where it multiplies the request count. The `Link` loop below still follows
// pagination for the registries that choose to impose it.

/// Response body from the tag listing API.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TagListResponse {
    /// The repository name (required by the spec but unused after deserialization).
    #[allow(dead_code)]
    name: String,
    /// The list of tags, or empty if none exist.
    #[serde(default, deserialize_with = "crate::json::null_as_default")]
    pub(crate) tags: Vec<String>,
}

/// Parse a `Link` header to extract the URL for the `rel="next"` page.
///
/// The OCI Distribution spec uses RFC 5988 Link headers for pagination:
/// `<url>; rel="next"`. URLs are extracted from `<...>` delimiters first
/// to avoid splitting on commas that may appear within the URL itself.
pub(crate) fn parse_next_link(link_header: &str) -> Option<String> {
    let mut remaining = link_header;
    while !remaining.is_empty() {
        // Find the next link-value: starts with '<', URL ends at '>'.
        let Some(start) = remaining.find('<') else {
            break;
        };
        let after_start = &remaining[start + 1..];
        let Some(end) = after_start.find('>') else {
            break;
        };
        let url = &after_start[..end];
        let after_url = &after_start[end + 1..];

        // Find the end of this link-value (next '<' that starts a new link).
        let attrs_end = after_url.find('<').unwrap_or(after_url.len());
        let attrs = &after_url[..attrs_end];

        if attrs.contains("rel=\"next\"") {
            return Some(url.to_owned());
        }

        remaining = &after_url[attrs_end..];
    }
    None
}

impl RegistryClient {
    /// List all tags in a repository, following `Link: rel="next"` pages.
    pub async fn list_tags(&self, repository: &RepositoryName) -> Result<Vec<String>, Error> {
        let mut all_tags = Vec::new();
        let mut path = "tags/list".to_owned();
        let mut page_count: usize = 0;
        // One budget for the whole walk; see MAX_LISTING_RETRIES.
        let retry_budget = RetryBudget::new(MAX_LISTING_RETRIES);

        loop {
            page_count += 1;
            if page_count > MAX_TAG_PAGES {
                return Err(Error::RegistryProtocol {
                    reason: format!(
                        "tag listing exceeded {MAX_TAG_PAGES} pages; possible infinite loop from malformed Link headers"
                    ),
                });
            }
            // Retried as one unit, body included. A throttle or a dropped
            // connection here is transient, and nothing above the prepare
            // phase would re-send it: the mapping would just fail. Reading
            // the body inside the retry matters because a connection reset
            // part way through a page is exactly the failure a re-send fixes.
            let (next_url, tag_list) =
                retrying("tag listing", &mut Budgeted(&retry_budget), |_| async {
                    let resp = self
                        .get(repository, &path, None, RegistryAction::TagList)
                        .await?;

                    let next_url = resp
                        .headers()
                        .get("link")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_next_link);

                    let tag_list: TagListResponse =
                        crate::json::answer(resp, crate::json::MAX_TAG_PAGE).await?;
                    Ok((next_url, tag_list))
                })
                .await?;
            all_tags.extend(tag_list.tags);

            match next_url {
                Some(url) => {
                    // `get` builds the URL from the path after `/v2/{repository}/`,
                    // and the Link may be absolute or relative.
                    let prefix = format!("/v2/{repository}/");
                    if let Some(stripped) = url.strip_prefix(&prefix) {
                        path = stripped.to_owned();
                    } else if url.starts_with("http://") || url.starts_with("https://") {
                        if let Ok(parsed) = url::Url::parse(&url) {
                            let full_path = parsed.path();
                            if let Some(stripped) = full_path.strip_prefix(&prefix) {
                                path = match parsed.query() {
                                    Some(q) => format!("{stripped}?{q}"),
                                    None => stripped.to_owned(),
                                };
                            } else {
                                // Fallback: use the full path as-is.
                                path = match parsed.query() {
                                    Some(q) => format!("{}?{q}", &full_path[1..]),
                                    None => full_path[1..].to_owned(),
                                };
                            }
                        } else {
                            break;
                        }
                    } else {
                        // Plain relative path.
                        path = url;
                    }
                }
                None => break,
            }
        }

        Ok(all_tags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tag_list_response() {
        let json = r#"{"name": "library/nginx", "tags": ["latest", "1.25", "1.24"]}"#;
        let resp: TagListResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.name, "library/nginx");
        assert_eq!(resp.tags, vec!["latest", "1.25", "1.24"]);
    }

    #[test]
    fn parse_tag_list_response_empty_tags() {
        let json = r#"{"name": "library/nginx", "tags": []}"#;
        let resp: TagListResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.name, "library/nginx");
        assert!(resp.tags.is_empty());
    }

    #[test]
    fn parse_tag_list_response_null_tags() {
        // Some registries return null instead of an empty array.
        let json = r#"{"name": "library/nginx", "tags": null}"#;
        let resp: TagListResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.name, "library/nginx");
        assert!(resp.tags.is_empty());
    }

    #[test]
    fn parse_tag_list_response_missing_tags() {
        // serde(default) handles missing field.
        let json = r#"{"name": "library/nginx"}"#;
        let resp: TagListResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.name, "library/nginx");
        assert!(resp.tags.is_empty());
    }

    #[test]
    fn parse_next_link_with_next() {
        let header = r#"</v2/repo/tags/list?n=100&last=tag99>; rel="next""#;
        let result = parse_next_link(header);
        assert_eq!(
            result,
            Some("/v2/repo/tags/list?n=100&last=tag99".to_owned())
        );
    }

    #[test]
    fn parse_next_link_without_next() {
        let header = r#"</v2/repo/tags/list?n=100>; rel="previous""#;
        let result = parse_next_link(header);
        assert!(result.is_none());
    }

    #[test]
    fn parse_next_link_empty() {
        let result = parse_next_link("");
        assert!(result.is_none());
    }

    #[test]
    fn parse_next_link_multiple_rels() {
        let header = r#"</v2/repo/tags/list?n=100&last=a>; rel="prev", </v2/repo/tags/list?n=100&last=z>; rel="next""#;
        let result = parse_next_link(header);
        assert_eq!(result, Some("/v2/repo/tags/list?n=100&last=z".to_owned()));
    }

    #[test]
    fn parse_next_link_url_containing_comma() {
        // A URL with a comma must not be split incorrectly.
        let header = r#"</v2/repo/tags/list?filter=a,b&last=z>; rel="next""#;
        let result = parse_next_link(header);
        assert_eq!(
            result,
            Some("/v2/repo/tags/list?filter=a,b&last=z".to_owned())
        );
    }

    /// A registry that always returns the same `Link: rel="next"` URL must be
    /// stopped by the page-count guard, not loop forever.
    #[tokio::test]
    async fn tag_pagination_guard_fires() {
        let server = wiremock::MockServer::start().await;

        // Every request returns one tag and a self-referencing Link header.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(r"/v2/repo/tags/list.*"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"name": "repo", "tags": ["t"]}))
                    .append_header("link", r#"</v2/repo/tags/list?n=1&last=t>; rel="next""#),
            )
            .mount(&server)
            .await;

        let base_url = url::Url::parse(&server.uri()).unwrap();
        let client = crate::client::RegistryClientBuilder::new(base_url)
            .build()
            .unwrap();

        let repo = RepositoryName::new("repo").unwrap();
        let err = client.list_tags(&repo).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("exceeded") && msg.contains("pages"),
            "unexpected error: {msg}"
        );
    }

    /// A tag list page that arrives whole and is not the JSON expected is
    /// asked for once, not re-sent. Breaks if an unreadable answer is
    /// retried, which spends the registry's rate limit on a body that
    /// cannot change.
    #[tokio::test]
    async fn an_unreadable_tag_list_is_asked_for_once() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v2/repo/tags/list"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("<html>"))
            .expect(1)
            .mount(&server)
            .await;

        let base_url = url::Url::parse(&server.uri()).unwrap();
        let client = crate::client::RegistryClientBuilder::new(base_url)
            .build()
            .unwrap();

        let repo = RepositoryName::new("repo").unwrap();
        let err = client.list_tags(&repo).await.unwrap_err();
        assert!(
            matches!(err, Error::UnreadableAnswer { .. }),
            "unexpected error: {err}"
        );
    }

    /// A registry's 429 reaches the prepare-phase retry with its
    /// `Retry-After`: the page is not re-sent before it, and one longer than
    /// `MAX_HONORED_RETRY_AFTER` is not re-sent at all. Breaks if the header
    /// is dropped between the response and the retry (the retry comes after
    /// about 250 ms) or the cap is dropped (the second request is made).
    #[tokio::test]
    async fn a_tag_listing_waits_out_retry_after_unless_too_long() {
        /// How the listing ends.
        #[derive(Debug, PartialEq)]
        enum Ends {
            Listed,
            Throttled,
        }
        // (Retry-After, requests the registry should see, how the listing ends)
        let cases = [(1u64, 2u64, Ends::Listed), (3600, 1, Ends::Throttled)];
        for (asked, requests, ends) in cases {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/v2/repo/tags/list"))
                .respond_with(
                    wiremock::ResponseTemplate::new(429)
                        .append_header("retry-after", asked.to_string().as_str()),
                )
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/v2/repo/tags/list"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"name": "repo", "tags": ["t"]})),
                )
                .expect(requests - 1)
                .mount(&server)
                .await;

            let base_url = url::Url::parse(&server.uri()).unwrap();
            let client = crate::client::RegistryClientBuilder::new(base_url)
                .build()
                .unwrap();
            let repo = RepositoryName::new("repo").unwrap();

            let started = std::time::Instant::now();
            // Bounded so a dropped cap fails here instead of sleeping the hour out.
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(10), client.list_tags(&repo))
                    .await
                    .expect("the listing returned within 10 s");
            match ends {
                Ends::Listed => {
                    result.expect("the listing succeeds after the wait");
                    assert!(
                        started.elapsed() >= std::time::Duration::from_secs(asked),
                        "re-sent after {:?}",
                        started.elapsed()
                    );
                }
                Ends::Throttled => assert_eq!(
                    result.unwrap_err().status_code(),
                    Some(http::StatusCode::TOO_MANY_REQUESTS)
                ),
            }
        }
    }
    /// A tag-list page is read under its own cap (16 MiB, Freighter addition): a page of exactly the cap is read, one byte over is refused by its declared
    /// length with a named error. Breaks if the page read goes uncapped or the cap is moved.
    #[tokio::test]
    async fn a_tag_page_over_the_cap_is_refused_and_one_at_the_cap_is_read() {
        let cap = crate::json::MAX_TAG_PAGE;
        let page = br#"{"name":"repo","tags":["a","b"]}"#;
        for (total, expect_ok) in [(cap, true), (cap + 1, false)] {
            let mut body = page.to_vec();
            body.resize(total, b' ');
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/v2/repo/tags/list"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(body, "application/json"))
                .mount(&server)
                .await;
            let client = crate::client::RegistryClientBuilder::new(url::Url::parse(&server.uri()).unwrap()).build().unwrap();
            let got = client.list_tags(&RepositoryName::new("repo").unwrap()).await;
            if expect_ok {
                assert_eq!(got.unwrap(), vec!["a".to_owned(), "b".to_owned()], "a page of exactly the cap is read");
            } else {
                match got {
                    Err(Error::AnswerTooLarge { max, .. }) => assert_eq!(max, cap),
                    other => panic!("one byte over the cap must be AnswerTooLarge, got {other:?}"),
                }
            }
        }
    }

    /// An endless tag page with no Content-Length (512 MiB offered) is refused as it streams: the server cannot write more than the cap and the socket
    /// buffers, and the process peak RSS is printed beside it. Breaks if the page read goes uncapped.
    #[tokio::test]
    async fn an_endless_tag_page_with_no_length_is_refused_and_bounded() {
        use std::io::{Read as _, Write as _};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cap = crate::json::MAX_TAG_PAGE;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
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
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
                    if stream.write_all(head.as_bytes()).is_err() {
                        return;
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
                        counter.fetch_max(sent, Ordering::SeqCst);
                    }
                });
            }
        });
        let client = crate::client::RegistryClientBuilder::new(url::Url::parse(&format!("http://127.0.0.1:{port}")).unwrap()).build().unwrap();
        let _ = std::fs::write("/proc/self/clear_refs", "5");
        let got = client.list_tags(&RepositoryName::new("repo").unwrap()).await;
        match got {
            Err(Error::AnswerTooLarge { max, .. }) => assert_eq!(max, cap),
            other => panic!("an endless page must be AnswerTooLarge, got {other:?}"),
        }
        drop(client);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let written = most.load(Ordering::SeqCst);
        let peak = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("VmHWM:").map(|v| v.trim().to_owned())))
            .unwrap_or_default();
        println!("[tag page, endless no-length answer] server wrote {written} bytes of 512 MiB offered (cap {cap}); process peak RSS {peak}");
        assert!(written < cap + 32 * 1024 * 1024, "the server wrote {written} bytes: the read did not stop at the cap");
    }

}
