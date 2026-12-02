use crate::artifacts::ArtifactState;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List {
        #[serde(default)]
        state: Option<ArtifactState>,
    },
    Show {
        task_id: String,
    },
    #[serde(rename = "release")]
    Approve {
        task_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    #[serde(rename = "reject")]
    Deny {
        task_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub error: Option<String>,
}

impl Response {
    pub fn success(data: Value) -> Self {
        Self {
            ok: true,
            data,
            error: None,
        }
    }

    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: Value::Null,
            error: Some(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_round_trip_and_unknown_fields_or_ops_are_refused() {
        for request in [
            Request::List { state: None },
            Request::List {
                state: Some(ArtifactState::Escalated),
            },
            Request::Show {
                task_id: "t".into(),
            },
            Request::Approve {
                task_id: "t".into(),
                reason: Some("ok".into()),
            },
            Request::Deny {
                task_id: "t".into(),
                reason: None,
            },
        ] {
            let text = serde_json::to_string(&request).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        }
        assert!(
            serde_json::from_value::<Request>(json!({"op": "delete", "task_id": "t"})).is_err()
        );
        assert!(
            serde_json::from_value::<Request>(json!({"op": "show", "task_id": "t", "x": 1}))
                .is_err()
        );
        assert!(serde_json::from_value::<Request>(json!({"op": "release"})).is_err());
    }

    #[test]
    fn responses_carry_data_or_an_error() {
        let ok = Response::success(json!({"a": 1}));
        assert!(ok.ok && ok.error.is_none());
        let failed = Response::failure("nope");
        assert!(!failed.ok);
        assert_eq!(failed.error.as_deref(), Some("nope"));
        let parsed: Response = serde_json::from_str("{\"ok\":true}").unwrap();
        assert_eq!(parsed.data, Value::Null);
    }
}
