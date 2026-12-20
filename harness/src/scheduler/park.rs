use crate::windows::{WindowError, WindowSet};
use jiff::Timestamp;

/// Instant a task should be parked until so that it runs inside the named
/// availability window, or `None` when the window is open at `now`.
///
/// Feed the result into [`super::QueuedTask::with_not_before`]; the
/// dispatcher then skips the entry, without charging a slot, until the
/// window opens.
///
/// ```
/// use jiff::Timestamp;
/// use nanna::scheduler::parked_until;
/// use nanna::windows::WindowSet;
///
/// let set = WindowSet::parse(
///     "[[window]]\nname = \"oncall\"\ntimezone = \"Europe/Paris\"\ndays = [\"mon\"]\nstart = \"10:00\"\nend = \"12:00\"\napplies_to = [\"production\"]\n",
/// )
/// .unwrap();
/// let sunday = "2026-09-27T12:00:00Z".parse::<Timestamp>().unwrap();
/// let monday_1000_paris = "2026-09-28T08:00:00Z".parse::<Timestamp>().unwrap();
/// assert_eq!(parked_until(&set, "oncall", sunday).unwrap(), Some(monday_1000_paris));
/// assert_eq!(parked_until(&set, "oncall", monday_1000_paris).unwrap(), None);
/// assert!(parked_until(&set, "missing", sunday).is_err());
/// ```
pub fn parked_until(
    windows: &WindowSet,
    window_name: &str,
    now: Timestamp,
) -> Result<Option<Timestamp>, WindowError> {
    let opens_at = windows.next_open(window_name, now)?;
    Ok((opens_at > now).then_some(opens_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "[[window]]\nname = \"oncall\"\ntimezone = \"UTC\"\ndays = [\"mon\"]\nstart = \"10:00\"\nend = \"12:00\"\napplies_to = [\"production\"]\n";

    #[test]
    fn parks_until_next_opening() {
        let set = WindowSet::parse(CONFIG).unwrap();
        let sunday = "2026-09-27T12:00:00Z".parse::<Timestamp>().unwrap();
        let monday = "2026-09-28T10:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(parked_until(&set, "oncall", sunday).unwrap(), Some(monday));
    }

    #[test]
    fn open_window_needs_no_parking() {
        let set = WindowSet::parse(CONFIG).unwrap();
        let monday = "2026-09-28T11:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(parked_until(&set, "oncall", monday).unwrap(), None);
    }

    #[test]
    fn unknown_window_is_an_error() {
        let set = WindowSet::parse(CONFIG).unwrap();
        let now = "2026-09-28T11:00:00Z".parse::<Timestamp>().unwrap();
        assert!(matches!(
            parked_until(&set, "missing", now),
            Err(WindowError::UnknownWindow(_))
        ));
    }
}
