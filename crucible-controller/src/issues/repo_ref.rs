//! [`RepoRef`]: a format-validated `org/name` GitHub repo reference (Lane O3, `POST /api/repos`).
//!
//! Validation is split into three independent steps, run in this order (the API handler stops at
//! the first failure and 422s with which one):
//!
//!   1. **format** — [`RepoRef::from_str`], pure and sync: exactly one `/`, both segments
//!      non-empty, no whitespace, no `..`, ASCII alnum/`-`/`_`/`.` only. This alone rejects every
//!      unicode-lookalike and path-traversal-shaped input; it needs no DB or network.
//!   2. **org whitelist** — [`RepoWhitelist::check`], sync but needs the deploy-pinned allowed-org
//!      list (and the env-seeded exemption), so it's a separate step from parsing.
//!   3. **GitHub existence** — async (an API call), so it's the caller's job entirely; this module
//!      only carries the format + whitelist checks.

use std::fmt;
use std::str::FromStr;

/// A parsed, format-valid `org/name` repo reference. Parsing alone does NOT mean the repo is
/// allowed or exists — see the module doc for the other two checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub(crate) org: String,
    name: String,
}

impl RepoRef {}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.org, self.name)
    }
}

/// Why [`RepoRef::from_str`] rejected an input — carries enough detail for the `POST /api/repos`
/// 422 body to say exactly which check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoRefParseError {
    /// Not exactly one `/` (zero, or more than one — including a leading/trailing slash).
    NotOneSlash,
    /// The org or the repo-name segment was empty.
    EmptySegment,
    /// A segment contained `..` (path-traversal-shaped input).
    DotDot,
    /// A segment held a character outside ASCII alnum/`-`/`_`/`.` — this also rejects whitespace
    /// and any unicode lookalike (a non-ASCII byte is never in the allowed set).
    InvalidChar,
}

impl fmt::Display for RepoRefParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            RepoRefParseError::NotOneSlash => {
                "must be exactly one `org/name` pair (exactly one `/`, no leading/trailing slash)"
            }
            RepoRefParseError::EmptySegment => {
                "the org and repo-name segments must both be non-empty"
            }
            RepoRefParseError::DotDot => "segments may not contain `..`",
            RepoRefParseError::InvalidChar => {
                "segments may only contain ASCII letters, digits, `-`, `_`, or `.`"
            }
        };
        f.write_str(msg)
    }
}

impl std::error::Error for RepoRefParseError {}

impl FromStr for RepoRef {
    type Err = RepoRefParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.matches('/').count() != 1 {
            return Err(RepoRefParseError::NotOneSlash);
        }
        let (org, name) = s.split_once('/').ok_or(RepoRefParseError::NotOneSlash)?;
        if org.is_empty() || name.is_empty() {
            return Err(RepoRefParseError::EmptySegment);
        }
        if org.contains("..") || name.contains("..") {
            return Err(RepoRefParseError::DotDot);
        }
        let valid = |seg: &str| {
            seg.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        if !valid(org) || !valid(name) {
            return Err(RepoRefParseError::InvalidChar);
        }
        Ok(RepoRef {
            org: org.to_string(),
            name: name.to_string(),
        })
    }
}

/// Why [`RepoWhitelist::check`] rejected a format-valid [`RepoRef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhitelistError {
    /// The org isn't in the allowed-org list (and the repo wasn't env-seeded).
    OrgNotAllowed,
}

impl fmt::Display for WhitelistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("org is not in the allowed-org whitelist")
    }
}

impl std::error::Error for WhitelistError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_wrong_slash_count() {
        for bad in [
            "ownerrepo",
            "owner/repo/extra",
            "/owner/repo",
            "owner/repo/",
            "a/b/c",
        ] {
            assert_eq!(
                bad.parse::<RepoRef>().unwrap_err(),
                RepoRefParseError::NotOneSlash,
                "input: {bad}"
            );
        }
    }

    #[test]
    fn rejects_empty_segments() {
        for bad in ["/repo", "owner/", "/"] {
            let err = bad.parse::<RepoRef>().unwrap_err();
            assert!(
                matches!(
                    err,
                    RepoRefParseError::EmptySegment | RepoRefParseError::NotOneSlash
                ),
                "input {bad}: {err:?}"
            );
        }
    }

    #[test]
    fn rejects_dot_dot_path_traversal_shapes() {
        for bad in ["../etc", "owner/..", "..%2f/repo", "owner/../repo"] {
            let err = bad.parse::<RepoRef>();
            // Some of these also fail the slash-count or char-class check first; either way they
            // must be rejected, never parsed as a valid RepoRef.
            assert!(err.is_err(), "input {bad} must be rejected");
        }
        assert_eq!(
            "own..er/repo".parse::<RepoRef>().unwrap_err(),
            RepoRefParseError::DotDot
        );
    }

    #[test]
    fn rejects_whitespace() {
        for bad in ["owner /repo", "owner/ repo", "owner/repo\n", "own er/repo"] {
            assert_eq!(
                bad.parse::<RepoRef>().unwrap_err(),
                RepoRefParseError::InvalidChar,
                "input: {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_non_ascii_unicode_lookalikes() {
        // A Cyrillic 'а' (U+0430) that looks identical to ASCII 'a'.
        for bad in ["\u{0430}wner/repo", "owner/rep\u{0430}", "owner/rеpo"] {
            assert_eq!(
                bad.parse::<RepoRef>().unwrap_err(),
                RepoRefParseError::InvalidChar,
                "input: {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_other_invalid_characters() {
        for bad in ["owner/repo!", "own@er/repo", "owner/re po", "owner/re$po"] {
            assert_eq!(
                bad.parse::<RepoRef>().unwrap_err(),
                RepoRefParseError::InvalidChar,
                "input: {bad}"
            );
        }
    }

    #[test]
    fn accepts_dash_underscore_dot_in_segments() {
        let r: RepoRef = "my-org_1/repo.name_v2".parse().expect("parses");
        assert_eq!(r.org, "my-org_1");
        assert_eq!(r.name, "repo.name_v2");
    }
}
