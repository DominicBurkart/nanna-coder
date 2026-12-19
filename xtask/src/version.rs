use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseKind {
    Minor,
    Patch,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a MAJOR.MINOR.PATCH version")]
pub struct VersionError(String);

impl Version {
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn next(self, kind: ReleaseKind) -> Self {
        match kind {
            ReleaseKind::Minor => Self::new(self.major, self.minor + 1, 0),
            ReleaseKind::Patch => Self::new(self.major, self.minor, self.patch + 1),
        }
    }

    pub fn tag(&self) -> String {
        format!("v{self}")
    }
}

fn component(text: &str) -> Option<u64> {
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let canonical = text == "0" || !text.starts_with('0');
    (digits && canonical).then(|| text.parse().ok()).flatten()
}

impl FromStr for Version {
    type Err = VersionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = text.split('.').collect();
        match parts.as_slice() {
            [major, minor, patch] => match (component(major), component(minor), component(patch)) {
                (Some(major), Some(minor), Some(patch)) => Ok(Self::new(major, minor, patch)),
                _ => Err(VersionError(text.to_string())),
            },
            _ => Err(VersionError(text.to_string())),
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl TryFrom<String> for Version {
    type Error = VersionError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<Version> for String {
    fn from(version: Version) -> Self {
        version.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_and_prints_a_plain_version() {
        let version: Version = "0.12.3".parse().unwrap();
        assert_eq!(version, Version::new(0, 12, 3));
        assert_eq!(version.to_string(), "0.12.3");
        assert_eq!(version.tag(), "v0.12.3");
    }

    #[test]
    fn rejects_everything_that_is_not_three_canonical_numbers() {
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "a.b.c",
            "1.2.x",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "+1.2.3",
            "1.2.-3",
            " 1.2.3",
            "1.2.3 ",
            "1..3",
            "1.2.3-rc.1",
            "99999999999999999999.0.0",
        ] {
            assert_eq!(
                bad.parse::<Version>(),
                Err(VersionError(bad.to_string())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn error_names_the_rejected_text() {
        let error = "1.2".parse::<Version>().unwrap_err();
        assert_eq!(
            error.to_string(),
            "`1.2` is not a MAJOR.MINOR.PATCH version"
        );
    }

    #[test]
    fn a_minor_release_resets_the_patch_and_a_patch_release_keeps_the_minor() {
        let version = Version::new(0, 1, 4);
        assert_eq!(version.next(ReleaseKind::Minor), Version::new(0, 2, 0));
        assert_eq!(version.next(ReleaseKind::Patch), Version::new(0, 1, 5));
    }

    #[test]
    fn orders_by_major_then_minor_then_patch() {
        assert!(Version::new(0, 9, 9) < Version::new(0, 10, 0));
        assert!(Version::new(0, 10, 0) < Version::new(1, 0, 0));
    }

    #[test]
    fn round_trips_through_a_string_via_the_serde_conversions() {
        let version = Version::try_from("2.3.4".to_string()).unwrap();
        assert_eq!(String::from(version), "2.3.4");
        assert!(Version::try_from("2.3".to_string()).is_err());
    }

    proptest! {
        #[test]
        fn display_then_parse_is_the_identity(a in 0u64..1_000_000, b in 0u64..1_000_000, c in 0u64..1_000_000) {
            let version = Version::new(a, b, c);
            prop_assert_eq!(version.to_string().parse::<Version>(), Ok(version));
        }

        #[test]
        fn the_next_release_is_always_greater(a in 0u64..1_000_000, b in 0u64..1_000_000, c in 0u64..1_000_000) {
            let version = Version::new(a, b, c);
            prop_assert!(version.next(ReleaseKind::Minor) > version);
            prop_assert!(version.next(ReleaseKind::Patch) > version);
        }
    }
}
