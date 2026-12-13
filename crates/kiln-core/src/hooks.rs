//! Webhook handling for the Kiln daemon: signatures and freshness (pure).

#[path = "hooks_map.rs"]
mod map;

pub use map::{Expect, branch_issue, map_github, map_linear};
pub use signature::{Reject, Source, verify_github, verify_linear};

mod signature {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    /// Where a webhook came from.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Source {
        Github,
        Linear,
    }

    impl Source {
        pub fn name(self) -> &'static str {
            match self {
                Source::Github => "github",
                Source::Linear => "linear",
            }
        }
    }

    /// Why a delivery was refused (never carries secret material).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Reject {
        MissingSignature,
        BadSignature,
        Stale,
        BadBody,
    }

    /// How far a Linear timestamp may be from now, in either direction.
    const FRESHNESS_MS: u64 = 60_000;

    fn hex_digit(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }

    fn decode_hex(s: &str) -> Option<Vec<u8>> {
        let b = s.as_bytes();
        if b.is_empty() || !b.len().is_multiple_of(2) {
            return None;
        }
        b.chunks(2)
            .map(|p| Some(hex_digit(p[0])? << 4 | hex_digit(p[1])?))
            .collect()
    }

    /// Constant-time check of a hex HMAC-SHA256 of `body`.
    fn check(secret: &[u8], body: &[u8], hex: &str) -> Result<(), Reject> {
        if secret.is_empty() {
            return Err(Reject::BadSignature);
        }
        let want = decode_hex(hex).ok_or(Reject::BadSignature)?;
        let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| Reject::BadSignature)?;
        mac.update(body);
        mac.verify_slice(&want).map_err(|_| Reject::BadSignature)
    }

    /// GitHub: `X-Hub-Signature-256: sha256=<hex>` over the raw body.
    pub fn verify_github(secret: &[u8], body: &[u8], header: Option<&str>) -> Result<(), Reject> {
        let header = header.ok_or(Reject::MissingSignature)?;
        let hex = header.strip_prefix("sha256=").ok_or(Reject::BadSignature)?;
        check(secret, body, hex)
    }

    /// Linear: `Linear-Signature: <hex>` over the raw body, then the body's
    /// `webhookTimestamp` (integer ms) must be within 60 s of `now_ms`.
    pub fn verify_linear(
        secret: &[u8],
        body: &[u8],
        header: Option<&str>,
        now_ms: i64,
    ) -> Result<(), Reject> {
        check(secret, body, header.ok_or(Reject::MissingSignature)?)?;
        let ts = serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("webhookTimestamp").and_then(|t| t.as_i64()))
            .ok_or(Reject::BadBody)?;
        match now_ms.checked_sub(ts) {
            Some(d) if d.unsigned_abs() <= FRESHNESS_MS => Ok(()),
            _ => Err(Reject::Stale),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const GH_SECRET: &[u8] = b"It's a Secret to Everybody";
        const GH_BODY: &[u8] = b"Hello, World!";
        const GH_SIG: &str =
            "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";

        fn sign_hex(secret: &[u8], body: &[u8]) -> String {
            let mut mac = HmacSha256::new_from_slice(secret).unwrap();
            mac.update(body);
            mac.finalize()
                .into_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }

        #[test]
        fn rfc4231_case2_vector_matches_our_signer() {
            assert_eq!(
                sign_hex(b"Jefe", b"what do ya want for nothing?"),
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
            );
        }

        #[test]
        fn source_names() {
            assert_eq!(Source::Github.name(), "github");
            assert_eq!(Source::Linear.name(), "linear");
        }

        #[test]
        fn github_documented_example_passes() {
            assert_eq!(verify_github(GH_SECRET, GH_BODY, Some(GH_SIG)), Ok(()));
        }

        #[test]
        fn github_good_signature_passes() {
            let h = format!("sha256={}", sign_hex(b"s3cret", b"{\"a\":1}"));
            assert_eq!(verify_github(b"s3cret", b"{\"a\":1}", Some(&h)), Ok(()));
        }

        #[test]
        fn github_one_byte_changed_body_fails() {
            let h = format!("sha256={}", sign_hex(b"s3cret", b"{\"a\":1}"));
            assert_eq!(
                verify_github(b"s3cret", b"{\"a\":2}", Some(&h)),
                Err(Reject::BadSignature)
            );
        }

        #[test]
        fn github_other_secret_fails() {
            let h = format!("sha256={}", sign_hex(b"s3cret", b"x"));
            assert_eq!(
                verify_github(b"other", b"x", Some(&h)),
                Err(Reject::BadSignature)
            );
        }

        #[test]
        fn github_missing_or_malformed_header_fails() {
            let good = sign_hex(b"k", b"x");
            assert_eq!(
                verify_github(b"k", b"x", None),
                Err(Reject::MissingSignature)
            );
            assert_eq!(
                verify_github(b"k", b"x", Some("")),
                Err(Reject::BadSignature)
            );
            assert_eq!(
                verify_github(b"k", b"x", Some("sha256=")),
                Err(Reject::BadSignature)
            );
            // no prefix
            assert_eq!(
                verify_github(b"k", b"x", Some(&good)),
                Err(Reject::BadSignature)
            );
            // odd-length hex
            let odd = format!("sha256={}", &good[..good.len() - 1]);
            assert_eq!(
                verify_github(b"k", b"x", Some(&odd)),
                Err(Reject::BadSignature)
            );
            // non-hex
            let nonhex = format!("sha256={}", "zz".repeat(32));
            assert_eq!(
                verify_github(b"k", b"x", Some(&nonhex)),
                Err(Reject::BadSignature)
            );
        }

        fn linear_check(ts: i64, now: i64) -> Result<(), Reject> {
            let body = format!("{{\"webhookTimestamp\":{ts}}}");
            let sig = sign_hex(b"lin", body.as_bytes());
            verify_linear(b"lin", body.as_bytes(), Some(&sig), now)
        }

        #[test]
        fn linear_timestamp_boundary_60s_ok_61s_stale_in_past_and_future() {
            let now = 1_700_000_000_000;
            assert_eq!(linear_check(now, now), Ok(()));
            assert_eq!(linear_check(now - 60_000, now), Ok(()));
            assert_eq!(linear_check(now + 60_000, now), Ok(()));
            assert_eq!(linear_check(now - 60_001, now), Err(Reject::Stale));
            assert_eq!(linear_check(now + 60_001, now), Err(Reject::Stale));
        }

        #[test]
        fn linear_missing_timestamp_is_bad_body() {
            for body in [
                &b"{}"[..],
                b"{\"webhookTimestamp\":\"1\"}",
                b"{\"webhookTimestamp\":1.5}",
                b"not json",
            ] {
                let sig = sign_hex(b"lin", body);
                assert_eq!(
                    verify_linear(b"lin", body, Some(&sig), 1),
                    Err(Reject::BadBody),
                    "{}",
                    String::from_utf8_lossy(body)
                );
            }
        }

        #[test]
        fn linear_missing_header_is_missing_signature() {
            assert_eq!(
                verify_linear(b"lin", b"{}", None, 0),
                Err(Reject::MissingSignature)
            );
        }

        #[test]
        fn signature_is_checked_before_the_timestamp_is_parsed() {
            assert_eq!(
                verify_linear(b"lin", b"not json", Some(&"00".repeat(32)), 0),
                Err(Reject::BadSignature)
            );
        }

        #[test]
        fn extreme_timestamps_are_stale_not_overflow() {
            assert_eq!(linear_check(i64::MAX, -1), Err(Reject::Stale));
            assert_eq!(linear_check(i64::MIN, 1), Err(Reject::Stale));
            assert_eq!(linear_check(i64::MIN, i64::MAX), Err(Reject::Stale));
            assert_eq!(linear_check(i64::MAX, i64::MIN), Err(Reject::Stale));
        }

        #[test]
        fn empty_secret_is_rejected_even_with_a_matching_mac() {
            let h = format!("sha256={}", sign_hex(b"", b"x"));
            assert_eq!(
                verify_github(b"", b"x", Some(&h)),
                Err(Reject::BadSignature)
            );
            let body = b"{\"webhookTimestamp\":5}";
            let sig = sign_hex(b"", body);
            assert_eq!(
                verify_linear(b"", body, Some(&sig), 5),
                Err(Reject::BadSignature)
            );
        }

        #[test]
        fn linear_wrong_secret_or_tampered_body_is_bad_signature() {
            let body = b"{\"webhookTimestamp\":5}";
            let sig = sign_hex(b"lin", body);
            assert_eq!(
                verify_linear(b"other", body, Some(&sig), 5),
                Err(Reject::BadSignature)
            );
            assert_eq!(
                verify_linear(b"lin", b"{\"webhookTimestamp\":6}", Some(&sig), 5),
                Err(Reject::BadSignature)
            );
        }

        #[test]
        fn malformed_headers_are_bad_signature() {
            let good = sign_hex(b"k", b"x");
            let truncated = &good[..good.len() - 2];
            assert_eq!(
                verify_github(b"k", b"x", Some(&format!("sha256={truncated}"))),
                Err(Reject::BadSignature)
            );
            assert_eq!(
                verify_github(b"k", b"x", Some(&format!("sha1={good}"))),
                Err(Reject::BadSignature)
            );
            for h in [
                format!(" sha256={good}"),
                format!("sha256={good} "),
                format!("sha256= {good}"),
            ] {
                assert_eq!(
                    verify_github(b"k", b"x", Some(&h)),
                    Err(Reject::BadSignature)
                );
            }
            assert_eq!(
                verify_linear(b"k", b"{}", Some(""), 0),
                Err(Reject::BadSignature)
            );
            assert_eq!(
                verify_linear(b"k", b"{}", Some(&format!(" {good}")), 0),
                Err(Reject::BadSignature)
            );
        }

        /// Pinned: hex is case-insensitive, so an uppercase MAC is accepted
        /// (the comparison is on decoded bytes, still constant time).
        #[test]
        fn uppercase_hex_is_accepted() {
            let h = format!("sha256={}", sign_hex(b"k", b"x").to_uppercase());
            assert_eq!(verify_github(b"k", b"x", Some(&h)), Ok(()));
        }
    }
}
