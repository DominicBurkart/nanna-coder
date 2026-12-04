use crate::agent::swe_loop::TranscriptSink;
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct JsonlTranscript {
    state: Mutex<(File, u64)>,
}

impl JsonlTranscript {
    pub fn append_to(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            state: Mutex::new((file, 0)),
        })
    }
}

impl TranscriptSink for JsonlTranscript {
    fn record(&self, event: &str, data: Value) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let mut line = Map::new();
        if let Value::Object(fields) = data {
            line.extend(fields);
        }
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        line.insert("seq".to_string(), state.1.into());
        line.insert("ts_ms".to_string(), ts_ms.into());
        line.insert("event".to_string(), event.into());
        let mut text = Value::Object(line).to_string();
        text.push('\n');
        if let Err(error) = state.0.write_all(text.as_bytes()) {
            tracing::warn!(%error, "transcript line was not written");
            return;
        }
        state.1 += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_event_is_one_numbered_line_readable_before_the_run_ends() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("t.jsonl");
        let transcript = JsonlTranscript::append_to(&path).unwrap();

        transcript.record("run_start", json!({"prompt": "a\nb"}));
        transcript.record("nudge", json!({"iteration": 1}));

        let lines: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["seq"], 0);
        assert_eq!(lines[0]["event"], "run_start");
        assert_eq!(lines[0]["prompt"], "a\nb");
        assert!(lines[0]["ts_ms"].as_u64().unwrap() > 0);
        assert_eq!(lines[1]["seq"], 1);
        assert_eq!(lines[1]["iteration"], 1);
    }

    #[test]
    fn an_existing_transcript_is_appended_to() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "{\"event\":\"earlier\"}\n").unwrap();

        JsonlTranscript::append_to(&path)
            .unwrap()
            .record("run_end", json!({}));

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.starts_with("{\"event\":\"earlier\"}\n"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_that_cannot_be_written_is_dropped_without_failing_the_run() {
        let transcript = JsonlTranscript::append_to(Path::new("/dev/full")).unwrap();
        transcript.record("run_start", json!({}));
        transcript.record("run_end", json!({}));
    }
}
