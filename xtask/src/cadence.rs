use chrono::{DateTime, Duration, Utc};

use crate::version::ReleaseKind;

pub const MIN_DAYS_BETWEEN_RELEASES: i64 = 28;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the last release was on {last}; the next non-patch release is allowed from {allowed} ({days} days have passed, {MIN_DAYS_BETWEEN_RELEASES} are required)"
)]
pub struct TooSoon {
    pub last: DateTime<Utc>,
    pub allowed: DateTime<Utc>,
    pub days: i64,
}

pub fn check(
    last_release: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    kind: ReleaseKind,
) -> Result<(), TooSoon> {
    let Some(last) = last_release else {
        return Ok(());
    };
    if kind == ReleaseKind::Patch {
        return Ok(());
    }
    let allowed = last + Duration::days(MIN_DAYS_BETWEEN_RELEASES);
    if now >= allowed {
        return Ok(());
    }
    Err(TooSoon {
        last,
        allowed,
        days: (now - last).num_days(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn day(n: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap() + Duration::days(n)
    }

    #[test]
    fn the_first_release_is_always_allowed() {
        assert_eq!(check(None, day(0), ReleaseKind::Minor), Ok(()));
    }

    #[test]
    fn a_minor_release_is_refused_inside_the_window_and_names_the_date_it_opens() {
        let error = check(Some(day(0)), day(27), ReleaseKind::Minor).unwrap_err();
        assert_eq!(error.allowed, day(28));
        assert_eq!(error.days, 27);
        assert!(error.to_string().contains("27 days have passed"));
        assert!(error.to_string().contains("28 are required"));
    }

    #[test]
    fn a_minor_release_is_allowed_exactly_at_the_boundary_and_after() {
        assert_eq!(check(Some(day(0)), day(28), ReleaseKind::Minor), Ok(()));
        assert_eq!(check(Some(day(0)), day(90), ReleaseKind::Minor), Ok(()));
    }

    #[test]
    fn a_patch_release_ignores_the_window() {
        assert_eq!(check(Some(day(0)), day(1), ReleaseKind::Patch), Ok(()));
    }

    #[test]
    fn a_last_release_in_the_future_blocks_a_minor_release() {
        assert!(check(Some(day(10)), day(0), ReleaseKind::Minor).is_err());
    }

    proptest! {
        #[test]
        fn minor_releases_are_allowed_exactly_from_day_28(elapsed in -400i64..400) {
            let allowed = check(Some(day(0)), day(elapsed), ReleaseKind::Minor).is_ok();
            prop_assert_eq!(allowed, elapsed >= MIN_DAYS_BETWEEN_RELEASES);
        }
    }
}
