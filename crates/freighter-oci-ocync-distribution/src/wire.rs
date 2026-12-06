// SPDX-License-Identifier: Apache-2.0
// Freighter addition to the lift of clowdhaus/ocync crates/ocync-distribution at 37474712c70d1d1e8d21cc0b5359e528496ed068; see UPSTREAM.md
//! Shape checks for the values that end up in a request PATH, applied at the point of use.
//!
//! A digest or a manifest reference can come from a registry's response (a descriptor, a tag list), so it is hostile until
//! checked: a digest is `sha256:` plus exactly 64 lowercase hex digits, a manifest reference is such a digest or a tag.
//! The checks sit in the public methods that build the path, not only where a value is parsed, so a value that reached a
//! `Digest` or a `&str` by any route is refused before a request is made. No environment variable or option relaxes them.

use crate::digest::Digest;
use crate::error::Error;
use crate::spec::Tag;

/// `sha256:[0-9a-f]{64}` exactly (a `Digest` is already lowercased, so an uppercase spelling of a valid digest passes).
pub(crate) fn digest(digest: &Digest) -> Result<(), Error> {
    let hex = digest.hex();
    if digest.algorithm() == "sha256"
        && hex.len() == 64
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Ok(());
    }
    Err(Error::InvalidDigest {
        digest: digest.to_string(),
        reason: "only sha256:<64 lowercase hex> is used in a request path".into(),
    })
}

/// A manifest reference: a `sha256:<64 hex>` digest (checked as above) or a tag.
pub(crate) fn reference(reference: &str) -> Result<(), Error> {
    if reference.contains(':') {
        let parsed: Digest = reference.parse()?;
        return digest(&parsed);
    }
    Tag::new(reference).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn a_sha256_digest_and_a_plain_tag_pass() {
        digest(&format!("sha256:{HEX}").parse().unwrap()).unwrap();
        reference(&format!("sha256:{HEX}")).unwrap();
        reference("3.20-r1").unwrap();
        // an uppercase spelling is normalised to lowercase by `Digest`, so it is the same value
        digest(&format!("sha256:{}", HEX.to_uppercase()).parse().unwrap()).unwrap();
    }

    #[test]
    fn hostile_digests_and_references_are_refused_before_any_request() {
        for bad in [
            format!("sha512:{}", HEX.repeat(2)),
            "foo:abcdef".to_owned(),
            format!("../x:{HEX}"),
            format!("sha256/..:{HEX}"),
            format!("sha256:{HEX}/../../x"),
        ] {
            let ok_digest = bad.parse::<Digest>().ok().map(|d| digest(&d).is_ok());
            assert_ne!(ok_digest, Some(true), "digest {bad:?} must not pass");
            assert!(reference(&bad).is_err(), "reference {bad:?} must be refused");
        }
        for bad in ["", "..", ".hidden", "a/b", "a b", "a%2fb", "-x", &"t".repeat(129)] {
            assert!(reference(bad).is_err(), "reference {bad:?} must be refused");
        }
    }
}
