use jiff::civil::Date;
use jiff::tz::Offset;
use jiff::Timestamp;

pub(crate) fn rfc3339(at: Timestamp) -> String {
    at.display_with_offset(Offset::UTC).to_string()
}

pub(crate) fn utc_date(at: Timestamp) -> Date {
    Offset::UTC.to_datetime(at).date()
}

pub(crate) mod seconds_nanos {
    use jiff::SignedDuration;
    use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

    const NANOS_PER_SECOND: i128 = 1_000_000_000;

    pub(crate) fn serialize<S: Serializer>(
        duration: &SignedDuration,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let nanos = duration.as_nanos();
        (
            nanos.div_euclid(NANOS_PER_SECOND) as i64,
            nanos.rem_euclid(NANOS_PER_SECOND) as i32,
        )
            .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SignedDuration, D::Error> {
        let (seconds, nanos) = <(i64, i32)>::deserialize(deserializer)?;
        if !(0..NANOS_PER_SECOND).contains(&i128::from(nanos)) {
            return Err(D::Error::custom("nanoseconds out of range"));
        }
        Ok(SignedDuration::new(seconds, nanos))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Deserialize, Serialize)]
    struct Stored(#[serde(with = "seconds_nanos")] SignedDuration);

    #[test]
    fn durations_keep_the_seconds_and_nanoseconds_pair() {
        for (duration, stored) in [
            (SignedDuration::from_mins(10), "[600,0]"),
            (SignedDuration::from_millis(1_500), "[1,500000000]"),
            (SignedDuration::from_millis(-500), "[-1,500000000]"),
            (SignedDuration::ZERO, "[0,0]"),
        ] {
            assert_eq!(serde_json::to_string(&Stored(duration)).unwrap(), stored);
            assert_eq!(serde_json::from_str::<Stored>(stored).unwrap().0, duration);
        }
    }

    #[test]
    fn malformed_durations_are_refused() {
        for stored in ["[0,-1]", "[0,1000000000]", "[0,0,0]", "\"PT10M\""] {
            assert!(serde_json::from_str::<Stored>(stored).is_err(), "{stored}");
        }
    }

    #[test]
    fn rfc3339_spells_the_utc_offset_as_digits() {
        let at: Timestamp = "2026-09-24T23:59:59.5Z".parse().unwrap();
        assert_eq!(rfc3339(at), "2026-09-24T23:59:59.5+00:00");
    }

    #[test]
    fn utc_date_is_the_calendar_day_in_utc() {
        let at: Timestamp = "2026-09-25T01:30:00+02:00".parse().unwrap();
        assert_eq!(utc_date(at).to_string(), "2026-09-24");
    }
}
