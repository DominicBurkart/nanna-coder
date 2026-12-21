use crate::provider::{ModelError, ModelProvider, ModelResult};
use crate::types::{
    ChatMessage, ChatRequest, ChatResponse, Choice, FinishReason, FunctionCall, MessageRole,
    ModelInfo, ToolCall, ToolChoice, Usage,
};
use async_trait::async_trait;
use reqwest::{RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

const MAX_ERROR_CHARS: usize = 600;

/// How much a reasoning model should think before answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffort {
    Low,
    High,
    Max,
}

impl ReasoningEffort {
    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

/// Settings for [`OpenAiCompatProvider`].
///
/// ```
/// use model::openai_compat::{OpenAiCompatConfig, ReasoningEffort};
///
/// let config = OpenAiCompatConfig::new("http://localhost:8080/v1")
///     .with_reasoning_effort(ReasoningEffort::Low);
/// assert_eq!(config.reasoning_effort, Some(ReasoningEffort::Low));
/// ```
#[derive(Clone)]
pub struct OpenAiCompatConfig {
    pub base_url: String,
    pub timeout: Duration,
    pub api_key: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub min_p: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl std::fmt::Debug for OpenAiCompatConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatConfig")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("min_p", &self.min_p)
            .field("reasoning_effort", &self.reasoning_effort)
            .finish()
    }
}

impl OpenAiCompatConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            timeout: Duration::from_secs(3600),
            api_key: None,
            temperature: None,
            max_tokens: None,
            min_p: None,
            reasoning_effort: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub fn with_min_p(mut self, min_p: f32) -> Self {
        self.min_p = Some(min_p);
        self
    }

    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }
}

/// A [`ModelProvider`] for servers that implement `/v1/chat/completions`.
///
/// ```
/// use model::openai_compat::{OpenAiCompatConfig, OpenAiCompatProvider};
/// use model::ModelProvider;
///
/// let config = OpenAiCompatConfig::new("http://localhost:8080");
/// let provider = OpenAiCompatProvider::new(config).unwrap();
/// assert_eq!(provider.provider_name(), "openai-compat");
/// ```
pub struct OpenAiCompatProvider {
    config: OpenAiCompatConfig,
    root: String,
    client: reqwest::Client,
}

impl OpenAiCompatProvider {
    pub fn new(config: OpenAiCompatConfig) -> ModelResult<Self> {
        let trimmed = config.base_url.trim_end_matches('/');
        let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string();
        let usable = Url::parse(&root)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
        if !usable {
            return Err(ModelError::InvalidConfig {
                message: "base URL must be an http:// or https:// URL with a host".to_string(),
            });
        }
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            config,
            root,
            client,
        })
    }

    fn payload(&self, request: &ChatRequest) -> ModelResult<Value> {
        let mut payload = json!({
            "model": request.model,
            "messages": request.messages.iter().map(message_json).collect::<Vec<_>>(),
            "stream": false,
        });
        if let Some(tools) = request.tools.as_ref().filter(|t| !t.is_empty()) {
            let mut list = Vec::new();
            for tool in tools {
                let mut function = serde_json::to_value(&tool.function)?;
                drop_nulls(&mut function);
                list.push(json!({"type": "function", "function": function}));
            }
            payload["tools"] = Value::Array(list);
            if let Some(choice) = &request.tool_choice {
                payload["tool_choice"] = match choice {
                    ToolChoice::Auto => json!("auto"),
                    ToolChoice::None => json!("none"),
                    ToolChoice::Required => json!("required"),
                    ToolChoice::Specific(name) => {
                        json!({"type": "function", "function": {"name": name}})
                    }
                };
            }
        }
        if let Some(temperature) = request.temperature.or(self.config.temperature) {
            payload["temperature"] = json!(temperature);
        }
        if let Some(max_tokens) = request.max_tokens.or(self.config.max_tokens) {
            payload["max_tokens"] = json!(max_tokens);
        }
        if let Some(min_p) = self.config.min_p {
            payload["min_p"] = json!(min_p);
        }
        if let Some(effort) = self.config.reasoning_effort {
            payload["chat_template_kwargs"] = json!({"reasoning_effort": effort.as_str()});
        }
        Ok(payload)
    }

    async fn send(&self, request: RequestBuilder, model: &str) -> ModelResult<Response> {
        let request = match &self.config.api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        };
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body: String = response
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(MAX_ERROR_CHARS)
            .collect();
        Err(match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ModelError::Authentication,
            StatusCode::TOO_MANY_REQUESTS => ModelError::RateLimit,
            StatusCode::NOT_FOUND => ModelError::ModelNotFound {
                model: model.to_string(),
            },
            StatusCode::SERVICE_UNAVAILABLE => ModelError::ServiceUnavailable { message: body },
            StatusCode::BAD_REQUEST if body.contains("context size") => ModelError::InvalidConfig {
                message: format!("the request does not fit the server's context: {body}"),
            },
            _ => ModelError::Unknown {
                message: format!("model server answered {status}: {body}"),
            },
        })
    }
}

fn message_json(message: &ChatMessage) -> Value {
    let role = match message.role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    };
    let mut out = json!({"role": role, "content": message.content});
    if let Some(calls) = message.tool_calls.as_ref().filter(|c| !c.is_empty()) {
        out["tool_calls"] = calls
            .iter()
            .map(|call| {
                let arguments = match &call.function.arguments {
                    Value::String(raw) => raw.clone(),
                    other => other.to_string(),
                };
                json!({"id": call.id, "type": "function",
                    "function": {"name": call.function.name, "arguments": arguments}})
            })
            .collect();
    }
    if let Some(id) = &message.tool_call_id {
        out["tool_call_id"] = json!(id);
    }
    out
}

fn drop_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(drop_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_nulls),
        _ => {}
    }
}

fn strip_reasoning(content: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = content;
    while let Some((before, after)) = rest.split_once("[THINK]") {
        out.push_str(before);
        rest = after.split_once("[/THINK]").map_or("", |(_, tail)| tail);
    }
    out.push_str(rest);
    (!out.is_empty()).then_some(out)
}

#[derive(Deserialize)]
struct RawResponse {
    choices: Vec<RawChoice>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct RawChoice {
    message: RawMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct RawMessage {
    content: Option<String>,
    tool_calls: Option<Vec<RawCall>>,
}

#[derive(Deserialize)]
struct RawCall {
    id: Option<String>,
    function: RawFunction,
}

#[derive(Deserialize)]
struct RawFunction {
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct RawModels {
    data: Vec<RawModel>,
}

#[derive(Deserialize)]
struct RawModel {
    id: String,
}

fn parse_choice(choice: RawChoice) -> Choice {
    let tool_calls = choice
        .message
        .tool_calls
        .filter(|c| !c.is_empty())
        .map(|calls| {
            calls
                .into_iter()
                .enumerate()
                .map(|(index, call)| ToolCall {
                    id: call.id.unwrap_or_else(|| format!("call_{index}")),
                    function: FunctionCall {
                        name: call.function.name,
                        arguments: serde_json::from_str(&call.function.arguments)
                            .unwrap_or(Value::String(call.function.arguments)),
                    },
                })
                .collect()
        });
    let finish_reason = match choice.finish_reason.as_deref() {
        Some("length") => FinishReason::Length,
        Some("content_filter") => FinishReason::ContentFilter,
        Some("tool_calls") => FinishReason::ToolCalls,
        _ if tool_calls.is_some() => FinishReason::ToolCalls,
        _ => FinishReason::Stop,
    };
    Choice {
        message: ChatMessage {
            role: MessageRole::Assistant,
            content: choice.message.content.as_deref().and_then(strip_reasoning),
            tool_calls,
            tool_call_id: None,
        },
        finish_reason: Some(finish_reason),
    }
}

async fn parse<T: serde::de::DeserializeOwned>(response: Response) -> ModelResult<T> {
    response.json().await.map_err(|e| ModelError::Unknown {
        message: format!("cannot parse the model server's response: {e}"),
    })
}

#[async_trait]
impl ModelProvider for OpenAiCompatProvider {
    async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
        let post = self
            .client
            .post(format!("{}/v1/chat/completions", self.root))
            .json(&self.payload(&request)?);
        let raw: RawResponse = parse(self.send(post, &request.model).await?).await?;
        if raw.choices.is_empty() {
            return Err(ModelError::Unknown {
                message: "the model server returned no choices".to_string(),
            });
        }
        Ok(ChatResponse {
            choices: raw.choices.into_iter().map(parse_choice).collect(),
            usage: raw.usage,
        })
    }

    async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
        let get = self.client.get(format!("{}/v1/models", self.root));
        let raw: RawModels = parse(self.send(get, "").await?).await?;
        Ok(raw
            .data
            .into_iter()
            .map(|model| ModelInfo {
                name: model.id,
                size: None,
                digest: None,
                modified_at: None,
            })
            .collect())
    }

    async fn health_check(&self) -> ModelResult<()> {
        let get = self.client.get(format!("{}/health", self.root));
        self.send(get, "").await.map(|_| ())
    }

    fn provider_name(&self) -> &'static str {
        "openai-compat"
    }
}
