#![cfg(feature = "openai-compat")]

use model::prelude::*;
use proptest::prelude::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Seen {
    line: String,
    head: String,
    body: Value,
}

async fn serve(status: u16, body: impl Into<String>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let body = body.into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head, sent) = loop {
                let n = socket.read(&mut chunk).await.unwrap();
                data.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&data).into_owned();
                if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, v)| v.trim().parse::<usize>().unwrap());
                    if rest.len() >= length {
                        break (head.to_string(), rest.to_string());
                    }
                }
                assert!(n > 0, "client closed early");
            };
            record.lock().unwrap().push(Seen {
                line: head.lines().next().unwrap().to_string(),
                head: head.to_ascii_lowercase(),
                body: serde_json::from_str(&sent).unwrap_or(Value::Null),
            });
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nlocation: http://example.invalid/\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (url, seen)
}

fn provider(url: &str) -> OpenAiCompatProvider {
    OpenAiCompatProvider::new(OpenAiCompatConfig::new(url)).unwrap()
}

fn reply(message: Value, finish: &str) -> String {
    json!({
        "choices": [{"message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    })
    .to_string()
}

fn ask() -> ChatRequest {
    ChatRequest::new("nano", vec![ChatMessage::user("hi")])
}

async fn answer(body: String) -> ChatResponse {
    let (url, _) = serve(200, body).await;
    provider(&url).chat(ask()).await.unwrap()
}

#[tokio::test]
async fn sends_a_minimal_request_to_chat_completions() {
    let (url, seen) = serve(200, reply(json!({"content": "yo"}), "stop")).await;
    let response = provider(&url).chat(ask()).await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(
        seen[0].body,
        json!({"model": "nano", "messages": [{"role": "user", "content": "hi"}], "stream": false})
    );
    assert!(!seen[0].head.contains("authorization:"));
    assert_eq!(response.choices[0].message.content.as_deref(), Some("yo"));
    assert_eq!(response.choices[0].finish_reason, Some(FinishReason::Stop));
    assert_eq!(response.usage.unwrap().total_tokens, 10);
}

#[tokio::test]
async fn a_base_url_ending_in_v1_is_not_doubled() {
    let (url, seen) = serve(200, reply(json!({"content": "yo"}), "stop")).await;
    provider(&format!("{url}/v1/")).chat(ask()).await.unwrap();
    assert_eq!(
        seen.lock().unwrap()[0].line,
        "POST /v1/chat/completions HTTP/1.1"
    );
}

#[tokio::test]
async fn sends_configured_sampling_reasoning_and_key() {
    let (url, seen) = serve(200, reply(json!({"content": "yo"}), "stop")).await;
    let config = OpenAiCompatConfig::new(&url)
        .with_api_key("secret")
        .with_reasoning_effort(ReasoningEffort::Low)
        .with_min_p(0.005)
        .with_temperature(0.5)
        .with_max_tokens(9);
    let provider = OpenAiCompatProvider::new(config).unwrap();
    provider.chat(ask()).await.unwrap();
    provider
        .chat(ask().with_temperature(1.0).with_max_tokens(4))
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert!(seen[0].head.contains("authorization: bearer secret"));
    assert_eq!(
        seen[0].body["chat_template_kwargs"],
        json!({"reasoning_effort": "low"})
    );
    assert_eq!(seen[0].body["min_p"], json!(0.005_f32));
    assert_eq!(seen[0].body["temperature"], json!(0.5));
    assert_eq!(seen[0].body["max_tokens"], json!(9));
    assert_eq!(seen[1].body["temperature"], json!(1.0));
    assert_eq!(seen[1].body["max_tokens"], json!(4));
}

#[tokio::test]
async fn sends_every_role_and_reasoning_effort() {
    for (effort, name) in [
        (ReasoningEffort::High, "high"),
        (ReasoningEffort::Max, "max"),
    ] {
        let (url, seen) = serve(200, reply(json!({"content": "yo"}), "stop")).await;
        let config = OpenAiCompatConfig::new(&url).with_reasoning_effort(effort);
        let request = ChatRequest::new(
            "nano",
            vec![
                ChatMessage::system("s"),
                ChatMessage::user("u"),
                ChatMessage::assistant("a"),
            ],
        );
        OpenAiCompatProvider::new(config)
            .unwrap()
            .chat(request)
            .await
            .unwrap();
        let body = &seen.lock().unwrap()[0].body;
        assert_eq!(body["chat_template_kwargs"]["reasoning_effort"], name);
        let roles: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "user", "assistant"]);
    }
}

#[tokio::test]
async fn sends_tools_without_null_fields() {
    let (url, seen) = serve(200, reply(json!({"content": "yo"}), "stop")).await;
    let tool = ToolDefinition {
        function: FunctionDefinition {
            name: "read_file".into(),
            description: "Read".into(),
            parameters: JsonSchema {
                schema_type: SchemaType::Object,
                properties: Some(HashMap::from([(
                    "path".to_string(),
                    PropertySchema {
                        schema_type: SchemaType::String,
                        description: None,
                        items: None,
                    },
                )])),
                required: None,
            },
        },
    };
    provider(&url)
        .chat(ask().with_tools(vec![tool]))
        .await
        .unwrap();
    let body = &seen.lock().unwrap()[0].body;
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(
        body["tools"],
        json!([{"type": "function", "function": {"name": "read_file", "description": "Read",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}])
    );
}

#[tokio::test]
async fn maps_every_tool_choice() {
    for (choice, expected) in [
        (ToolChoice::None, json!("none")),
        (ToolChoice::Required, json!("required")),
        (
            ToolChoice::Specific("f".into()),
            json!({"type": "function", "function": {"name": "f"}}),
        ),
    ] {
        let (url, seen) = serve(200, reply(json!({"content": "yo"}), "stop")).await;
        let mut request = ask();
        request.tool_choice = Some(choice);
        request.tools = Some(vec![ToolDefinition {
            function: FunctionDefinition {
                name: "f".into(),
                description: String::new(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: None,
                    required: None,
                },
            },
        }]);
        provider(&url).chat(request).await.unwrap();
        assert_eq!(seen.lock().unwrap()[0].body["tool_choice"], expected);
    }
}

#[tokio::test]
async fn sends_parallel_calls_and_their_results() {
    let (url, seen) = serve(200, reply(json!({"content": "done"}), "stop")).await;
    let call = |id: &str, path: &str| ToolCall {
        id: id.into(),
        function: FunctionCall {
            name: "read_file".into(),
            arguments: json!({"path": path}),
        },
    };
    let request = ChatRequest::new(
        "nano",
        vec![
            ChatMessage::assistant_with_tools(None, vec![call("a", "x"), call("b", "y")]),
            ChatMessage::tool_response("a", "1"),
            ChatMessage::tool_response("b", "2"),
        ],
    );
    provider(&url).chat(request).await.unwrap();
    let messages = seen.lock().unwrap()[0].body["messages"].clone();
    assert_eq!(messages[0]["content"], Value::Null);
    assert_eq!(messages[0]["tool_calls"][1]["type"], "function");
    assert_eq!(
        messages[0]["tool_calls"][1]["function"]["arguments"],
        r#"{"path":"y"}"#
    );
    assert_eq!(
        messages[1],
        json!({"role": "tool", "content": "1", "tool_call_id": "a"})
    );
    assert_eq!(messages[2]["tool_call_id"], "b");
}

#[tokio::test]
async fn parses_parallel_tool_calls_and_keeps_unparsable_arguments() {
    let message = json!({"content": null, "reasoning_content": "hmm", "tool_calls": [
        {"id": "a", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"x\"}"}},
        {"type": "function", "function": {"name": "run_command", "arguments": "not json"}}
    ]});
    let response = answer(reply(message, "tool_calls")).await;
    let message = &response.choices[0].message;
    let calls = message.tool_calls.as_ref().unwrap();
    assert_eq!(calls[0].function.arguments, json!({"path": "x"}));
    assert_eq!(calls[1].function.arguments, json!("not json"));
    assert!(!calls[1].id.is_empty() && calls[1].id != calls[0].id);
    assert_eq!(message.content, None);
    assert_eq!(
        response.choices[0].finish_reason,
        Some(FinishReason::ToolCalls)
    );
}

#[tokio::test]
async fn strips_inline_reasoning_from_content() {
    for (raw, expected) in [
        ("[THINK]a[/THINK]yes", Some("yes")),
        ("[THINK]a[/THINK]x[THINK]b[/THINK]y", Some("xy")),
        ("[THINK]never closed", None),
        ("plain", Some("plain")),
    ] {
        let response = answer(reply(json!({"content": raw}), "stop")).await;
        assert_eq!(
            response.choices[0].message.content.as_deref(),
            expected,
            "{raw}"
        );
    }
}

#[tokio::test]
async fn maps_finish_reasons() {
    for (raw, expected) in [
        ("length", FinishReason::Length),
        ("content_filter", FinishReason::ContentFilter),
        ("odd", FinishReason::Stop),
    ] {
        let response = answer(reply(json!({"content": "x"}), raw)).await;
        assert_eq!(response.choices[0].finish_reason, Some(expected));
    }
}

#[tokio::test]
async fn tool_calls_are_dispatched_whatever_the_reason_says() {
    let call = json!({"id": "a", "function": {"name": "f", "arguments": "{}"}});
    for (raw, expected) in [
        (json!("stop"), FinishReason::ToolCalls),
        (Value::Null, FinishReason::ToolCalls),
        (json!("odd"), FinishReason::ToolCalls),
        (json!("length"), FinishReason::Length),
        (json!("content_filter"), FinishReason::ContentFilter),
    ] {
        let body = json!({"choices": [{"message": {"tool_calls": [call]}, "finish_reason": raw}]});
        let response = answer(body.to_string()).await;
        assert_eq!(response.choices[0].finish_reason, Some(expected), "{raw}");
    }
}

#[tokio::test]
async fn a_silent_server_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let held = tokio::spawn(async move {
        let _socket = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let config = OpenAiCompatConfig::new(url).with_timeout(Duration::from_millis(200));
    let provider = OpenAiCompatProvider::new(config).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(30), provider.chat(ask()))
        .await
        .expect("the configured timeout was not applied");
    assert!(matches!(outcome, Err(ModelError::Network(e)) if e.is_timeout()));
    held.abort();
}

#[tokio::test]
async fn maps_http_failures_to_model_errors() {
    async fn failure(status: u16, body: &str) -> ModelError {
        let (url, _) = serve(status, body).await;
        provider(&url).chat(ask()).await.unwrap_err()
    }
    assert!(matches!(failure(401, "").await, ModelError::Authentication));
    assert!(matches!(failure(403, "").await, ModelError::Authentication));
    assert!(matches!(failure(429, "").await, ModelError::RateLimit));
    assert!(matches!(
        failure(404, "").await,
        ModelError::ModelNotFound { model } if model == "nano"
    ));
    assert!(matches!(
        failure(503, "loading").await,
        ModelError::ServiceUnavailable { .. }
    ));
    let over = r#"{"error":{"message":"request (9 tokens) exceeds the available context size (4 tokens)"}}"#;
    assert!(matches!(
        failure(400, over).await,
        ModelError::InvalidConfig { message } if message.contains("context size")
    ));
    assert!(matches!(
        failure(500, "boom").await,
        ModelError::Unknown { message } if message.contains("boom")
    ));
    assert!(matches!(failure(302, "").await, ModelError::Unknown { .. }));
    assert!(matches!(
        failure(200, "{").await,
        ModelError::Unknown { .. }
    ));
    assert!(matches!(
        failure(200, r#"{"choices":[]}"#).await,
        ModelError::Unknown { .. }
    ));
}

#[tokio::test]
async fn an_unreachable_server_is_a_network_error() {
    let config = OpenAiCompatConfig::new("http://127.0.0.1:1").with_timeout(Duration::from_secs(2));
    let provider = OpenAiCompatProvider::new(config).unwrap();
    assert!(matches!(
        provider.chat(ask()).await,
        Err(ModelError::Network(_))
    ));
    assert!(provider.health_check().await.is_err());
    assert!(provider.list_models().await.is_err());
}

#[tokio::test]
async fn lists_models_and_checks_health() {
    let (url, seen) = serve(200, r#"{"data":[{"id":"nano"}]}"#).await;
    let provider = provider(&url);
    assert_eq!(provider.list_models().await.unwrap()[0].name, "nano");
    provider.health_check().await.unwrap();
    assert_eq!(provider.provider_name(), "openai-compat");
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].line, "GET /v1/models HTTP/1.1");
    assert_eq!(seen[1].line, "GET /health HTTP/1.1");
}

#[test]
fn rejects_unusable_base_urls() {
    for url in ["", "localhost:8080", "ftp://x", "http://"] {
        assert!(
            OpenAiCompatProvider::new(OpenAiCompatConfig::new(url)).is_err(),
            "{url}"
        );
    }
}

#[test]
fn debug_output_hides_the_api_key() {
    let config = OpenAiCompatConfig::new("http://x").with_api_key("secret");
    assert!(!format!("{config:?}").contains("secret"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn tool_arguments_survive_a_round_trip(key in "[a-z]{1,8}", value in ".{0,40}") {
        let arguments = json!({key: value});
        let message = json!({"tool_calls": [{"id": "a", "function": {"name": "f", "arguments": arguments.to_string()}}]});
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let response = runtime.block_on(answer(reply(message, "tool_calls")));
        prop_assert_eq!(&response.choices[0].message.tool_calls.as_ref().unwrap()[0].function.arguments, &arguments);
    }
}

#[tokio::test]
#[ignore = "needs a running server: set NANNA_OPENAI_COMPAT_URL"]
async fn completes_a_tool_round_trip_against_a_live_server() {
    let Ok(url) = std::env::var("NANNA_OPENAI_COMPAT_URL") else {
        eprintln!("skipped: NANNA_OPENAI_COMPAT_URL is not set");
        return;
    };
    let config = OpenAiCompatConfig::new(url).with_reasoning_effort(ReasoningEffort::Low);
    let provider = OpenAiCompatProvider::new(config).unwrap();
    provider.health_check().await.unwrap();
    let model = provider.list_models().await.unwrap().remove(0).name;
    let tool = ToolDefinition {
        function: FunctionDefinition {
            name: "read_file".into(),
            description: "Read the contents of a file.".into(),
            parameters: JsonSchema {
                schema_type: SchemaType::Object,
                properties: Some(HashMap::from([(
                    "path".to_string(),
                    PropertySchema {
                        schema_type: SchemaType::String,
                        description: Some("Path to the file".into()),
                        items: None,
                    },
                )])),
                required: Some(vec!["path".into()]),
            },
        },
    };
    let mut messages = vec![ChatMessage::user(
        "Read answer.txt with read_file and tell me the number in it.",
    )];
    let request = ChatRequest::new(&model, messages.clone()).with_tools(vec![tool.clone()]);
    let first = provider
        .chat(request)
        .await
        .unwrap()
        .choices
        .remove(0)
        .message;
    let calls = first.tool_calls.clone().expect("a tool call");
    assert_eq!(calls[0].function.name, "read_file");
    messages.push(first);
    messages.push(ChatMessage::tool_response(&calls[0].id, "4117"));
    let request = ChatRequest::new(&model, messages).with_tools(vec![tool]);
    let second = provider
        .chat(request)
        .await
        .unwrap()
        .choices
        .remove(0)
        .message;
    assert!(second.content.unwrap().contains("4117"));
}
