use jiff::civil::Date;
use jiff::tz::Offset;
use jiff::Timestamp;

pub(crate) fn rfc3339(at: Timestamp) -> String {
    at.display_with_offset(Offset::UTC).to_string()
}

pub(crate) fn utc_date(at: Timestamp) -> Date {
    Offset::UTC.to_datetime(at).date()
}

#[cfg(test)]
mod tests {
    use super::*;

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
