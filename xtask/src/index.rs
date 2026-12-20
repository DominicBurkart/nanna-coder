use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::gates::Runner;

pub const POLL_TIMEOUT: Duration = Duration::from_secs(600);
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

pub trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Present,
    Absent,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum IndexError {
    #[error("cannot read the crates.io index for {name}: {reason}")]
    Unreadable { name: String, reason: String },
    #[error("{name} {version} is on crates.io but yanked")]
    Yanked { name: String, version: String },
    #[error("{name} {version} did not appear in the index in time (last: {last}); run publish again to resume")]
    Timeout {
        name: String,
        version: String,
        last: String,
    },
}

#[derive(Deserialize)]
struct Entry {
    vers: String,
    yanked: bool,
}

pub fn index_url(name: &str) -> String {
    let name = name.to_ascii_lowercase();
    let prefix = match name.len() {
        0..=2 => name.len().to_string(),
        3 => format!("3/{}", &name[..1]),
        _ => format!("{}/{}", &name[..2], &name[2..4]),
    };
    format!("https://index.crates.io/{prefix}/{name}")
}

pub fn lookup(
    runner: &dyn Runner,
    dir: &Path,
    name: &str,
    version: &str,
) -> Result<Presence, IndexError> {
    let args = [
        "--silent",
        "--show-error",
        "--max-time",
        "30",
        "--user-agent",
        "nanna-release-tool",
        "--write-out",
        "\n%{http_code}",
        &index_url(name),
    ]
    .map(String::from);
    let outcome = runner.run(dir, "curl", &args);
    let unreadable = |reason: String| IndexError::Unreadable {
        name: name.to_string(),
        reason,
    };
    if !outcome.success {
        return Err(unreadable(outcome.output.trim().to_string()));
    }
    let (body, status) = outcome
        .stdout
        .rsplit_once('\n')
        .unwrap_or(("", &outcome.stdout));
    match status {
        "404" => return Ok(Presence::Absent),
        "200" => {}
        other => return Err(unreadable(format!("HTTP status {other}"))),
    }
    for line in body.lines().filter(|line| !line.is_empty()) {
        let entry: Entry = serde_json::from_str(line).map_err(|e| unreadable(e.to_string()))?;
        if entry.vers != version {
            continue;
        }
        if entry.yanked {
            return Err(IndexError::Yanked {
                name: name.to_string(),
                version: version.to_string(),
            });
        }
        return Ok(Presence::Present);
    }
    Ok(Presence::Absent)
}

pub fn wait_until_present(
    runner: &dyn Runner,
    clock: &dyn Clock,
    dir: &Path,
    name: &str,
    version: &str,
) -> Result<(), IndexError> {
    let deadline = clock.now() + POLL_TIMEOUT;
    loop {
        let last = match lookup(runner, dir, name, version) {
            Ok(Presence::Present) => return Ok(()),
            Ok(Presence::Absent) => "not listed yet".to_string(),
            Err(error @ IndexError::Yanked { .. }) => return Err(error),
            Err(error) => error.to_string(),
        };
        if clock.now() >= deadline {
            return Err(IndexError::Timeout {
                name: name.to_string(),
                version: version.to_string(),
                last,
            });
        }
        clock.sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gates::Outcome;
    use proptest::prelude::*;
    use std::cell::{Cell, RefCell};

    struct Replies {
        queue: RefCell<Vec<(bool, &'static str)>>,
        calls: Cell<usize>,
    }

    impl Replies {
        fn new(replies: &[(bool, &'static str)]) -> Self {
            Replies {
                queue: RefCell::new(replies.to_vec()),
                calls: Cell::new(0),
            }
        }
    }

    impl Runner for Replies {
        fn run(&self, _dir: &Path, _program: &str, _args: &[String]) -> Outcome {
            self.calls.set(self.calls.get() + 1);
            let mut queue = self.queue.borrow_mut();
            let (success, text) = if queue.len() > 1 {
                queue.remove(0)
            } else {
                queue[0]
            };
            Outcome {
                success,
                stdout: text.to_string(),
                output: text.to_string(),
            }
        }
    }

    struct FakeClock {
        start: Instant,
        slept: Cell<Duration>,
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.start + self.slept.get()
        }

        fn sleep(&self, duration: Duration) {
            self.slept.set(self.slept.get() + duration);
        }
    }

    fn clock() -> FakeClock {
        FakeClock {
            start: Instant::now(),
            slept: Cell::new(Duration::ZERO),
        }
    }

    const LISTED: &str =
        "{\"vers\":\"0.1.0-rc.1\",\"yanked\":false}\n{\"vers\":\"0.1.0\",\"yanked\":false}\n\n200";

    fn look(reply: (bool, &'static str), version: &str) -> Result<Presence, IndexError> {
        lookup(&Replies::new(&[reply]), Path::new("."), "nanna", version)
    }

    fn wait(replies: &Replies, clock: &FakeClock) -> Result<(), IndexError> {
        wait_until_present(replies, clock, Path::new("."), "nanna", "0.1.0")
    }

    #[test]
    fn index_paths_follow_the_registry_layout() {
        let url = |name| index_url(name).replace("https://index.crates.io/", "");
        assert_eq!(url("a"), "1/a");
        assert_eq!(url("ab"), "2/ab");
        assert_eq!(url("abc"), "3/a/abc");
        assert_eq!(url("Nanna-Model"), "na/nn/nanna-model");
    }

    #[test]
    fn only_the_exact_version_counts_as_present() {
        assert_eq!(look((true, LISTED), "0.1.0"), Ok(Presence::Present));
        assert_eq!(look((true, LISTED), "0.1"), Ok(Presence::Absent));
        assert_eq!(look((true, "\n404"), "0.1.0"), Ok(Presence::Absent));
    }

    #[test]
    fn anything_but_a_clear_answer_is_an_error() {
        for reply in [
            (false, "no route"),
            (true, "oops\n500"),
            (true, "junk\n200"),
        ] {
            let error = look(reply, "0.1.0").unwrap_err();
            assert!(matches!(error, IndexError::Unreadable { .. }));
        }
        assert!(look((true, "000"), "0.1.0").is_err());
        let yanked = "{\"vers\":\"0.1.0\",\"yanked\":true}\n\n200";
        let error = look((true, yanked), "0.1.0").unwrap_err();
        assert_eq!(error.to_string(), "nanna 0.1.0 is on crates.io but yanked");
    }

    #[test]
    fn waiting_retries_through_absence_and_errors_until_listed() {
        let replies = Replies::new(&[(true, "\n404"), (false, "reset"), (true, LISTED)]);
        let clock = clock();
        wait(&replies, &clock).unwrap();
        assert_eq!(replies.calls.get(), 3);
        assert_eq!(clock.slept.get(), POLL_INTERVAL * 2);
    }

    #[test]
    fn waiting_gives_up_at_the_timeout() {
        let replies = Replies::new(&[(true, "\n404")]);
        let clock = clock();
        let error = wait(&replies, &clock).unwrap_err();
        assert!(error.to_string().contains("run publish again"));
        assert_eq!(clock.slept.get(), POLL_TIMEOUT);
    }

    #[test]
    fn waiting_stops_at_once_on_a_yanked_version() {
        let replies = Replies::new(&[(true, "{\"vers\":\"0.1.0\",\"yanked\":true}\n\n200")]);
        let error = wait(&replies, &clock()).unwrap_err();
        assert!(matches!(error, IndexError::Yanked { .. }));
        assert_eq!(replies.calls.get(), 1);
    }

    #[test]
    fn the_system_clock_moves_forward() {
        let before = SystemClock.now();
        SystemClock.sleep(Duration::ZERO);
        assert!(SystemClock.now() >= before);
    }

    proptest! {
        #[test]
        fn an_index_url_ends_in_the_lowercased_name(name in "[A-Za-z][A-Za-z0-9_-]{0,20}") {
            let url = index_url(&name);
            let suffix = format!("/{}", name.to_ascii_lowercase());
            prop_assert!(url.starts_with("https://index.crates.io/") && url.ends_with(&suffix));
        }
    }
}
