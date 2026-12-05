//! Declared server compatibility.
//!
//! The vendored contract is generated against one server release (see
//! `[package.metadata.arcadedb]` in Cargo.toml); the engine's versioning
//! policy is calendar `YY.M.S`, one feature release per month, wire
//! protocols kept within the deprecation window. [`MIN_SERVER_VERSION`] is
//! the floor this crate is tested against, and
//! [`ClientOptions::min_server_version`](crate::ClientOptions::min_server_version)
//! checks a live server against it at connect time.

/// Lowest ArcadeDB server release the vendored contract targets and the
/// test suite runs against (`26.11.1`, contract v0.4.0).
pub const MIN_SERVER_VERSION: &str = "26.11.1";

/// A calendar server version (`YY.M.S`, e.g. `26.11.1`).
///
/// Component order is the natural sort order, so a `26.11` server sorts
/// after a `26.9` one — text comparison of the raw string does not
/// (`"26.11.1" < "26.9.1"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ServerVersion {
    year: u32,
    month: u32,
    patch: u32,
}

impl ServerVersion {
    /// Parse `YY.M.S` from the server's version string. Accepts a
    /// `-SNAPSHOT` suffix and a missing patch (defaults to 0). `None` when
    /// year or month are missing or not numeric.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let take = |part: &str| -> Option<u32> {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                None
            } else {
                digits.parse().ok()
            }
        };
        let mut parts = s.split('.');
        let year = take(parts.next()?)?;
        let month = take(parts.next()?)?;
        let patch = parts.next().and_then(take).unwrap_or(0);
        Some(Self { year, month, patch })
    }

    /// The year+month line is the floor; the patch digit is informational,
    /// so any release of the same line passes (`26.11.0` and `26.11.9` both
    /// meet a `26.11.1` floor, `26.10.9` fails it). This mirrors the
    /// engine's own compatibility policy: releases of the same year+month
    /// line stay mutually compatible.
    pub(crate) fn meets_floor(self, floor: Self) -> bool {
        (self.year, self.month) >= (floor.year, floor.month)
    }
}

/// Check a server-reported version string against a floor string. An
/// unparseable server version fails open (the check is a guardrail, not a
/// capability negotiation), an unparseable floor is caller error.
pub(crate) fn meets_floor(server: &str, floor: &str) -> Result<bool, crate::ArcadeDbError> {
    let Some(floor_v) = ServerVersion::parse(floor) else {
        return Err(crate::ArcadeDbError::InvalidInput {
            message: format!("min_server_version: cannot parse floor `{floor}` as YY.M.S"),
        });
    };
    Ok(ServerVersion::parse(server)
        .map(|v| v.meets_floor(floor_v))
        .unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_calendar_versions() {
        assert_eq!(
            ServerVersion::parse("26.11.1"),
            Some(ServerVersion {
                year: 26,
                month: 11,
                patch: 1
            })
        );
        assert_eq!(
            ServerVersion::parse("25.8.1-SNAPSHOT"),
            Some(ServerVersion {
                year: 25,
                month: 8,
                patch: 1
            })
        );
        assert_eq!(
            ServerVersion::parse("26.12"),
            Some(ServerVersion {
                year: 26,
                month: 12,
                patch: 0
            })
        );
    }

    #[test]
    fn rejects_non_versions() {
        assert_eq!(ServerVersion::parse(""), None);
        assert_eq!(ServerVersion::parse("dev"), None);
        assert_eq!(ServerVersion::parse("26"), None);
    }

    #[test]
    fn floor_is_the_year_month_line() {
        let floor = ServerVersion::parse("26.11.1").unwrap();
        assert!(ServerVersion::parse("26.11.0").unwrap().meets_floor(floor));
        assert!(ServerVersion::parse("26.11.9").unwrap().meets_floor(floor));
        assert!(ServerVersion::parse("26.12.1").unwrap().meets_floor(floor));
        assert!(!ServerVersion::parse("26.10.9").unwrap().meets_floor(floor));
        assert!(!ServerVersion::parse("25.8.1").unwrap().meets_floor(floor));
    }

    #[test]
    fn unparseable_server_version_fails_open() {
        assert!(meets_floor("dev", MIN_SERVER_VERSION).unwrap());
        assert!(!meets_floor("26.10.2", MIN_SERVER_VERSION).unwrap());
        assert!(meets_floor("26.11.1", MIN_SERVER_VERSION).unwrap());
        // An unparseable floor is caller error, not a pass.
        assert!(meets_floor("26.11.1", "nov").is_err());
    }

    #[test]
    fn min_constant_is_parseable() {
        assert!(ServerVersion::parse(MIN_SERVER_VERSION).is_some());
    }
}
