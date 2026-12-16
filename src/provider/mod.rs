//! LLM providers.
//!
//! A provider turns a [`Request`] into a streamed [`AssistantMessage`]. Providers mutate the
//! message in place as server events arrive and report each change through a [`StreamDelta`]
//! callback, so the agent can forward deltas to the UI without re-sending the whole message.

mod anthropic;
mod openai;
mod sse;

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{Api, AuthHeader, CacheRetention, Model, ThinkingLevel};
use crate::message::{AssistantMessage, ContentBlock, Message, StopReason, Usage, now_ms};
use crate::tools::truncate::format_size;

/// A tool declaration sent to the model.
#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub model: &'a Model,
    pub system_prompt: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub thinking: ThinkingLevel,
    /// Overrides the model's default output token limit.
    pub max_tokens: Option<u64>,
    /// The largest request body, in bytes, the provider accepts. A request over it omits images,
    /// oldest first, until it fits (see `fit_to_limit`).
    pub max_request_bytes: Option<usize>,
    /// Lifetime of the cache breakpoints, for models with `cache_control`. `None` marks none, for
    /// requests whose prefix no later request shares, which would pay to write an entry that is
    /// never read.
    pub cache_retention: Option<CacheRetention>,
}

impl Request<'_> {
    /// The retention of the request's cache breakpoints, if it has any.
    pub fn cache_breakpoints(&self) -> Option<CacheRetention> {
        self.cache_retention.filter(|_| self.model.cache_control)
    }
}

/// Incremental change to the streamed assistant message. `index` is the content block index.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum StreamDelta {
    TextStart { content_index: usize },
    TextDelta { content_index: usize, delta: String },
    TextEnd { content_index: usize },
    ThinkingStart { content_index: usize },
    ThinkingDelta { content_index: usize, delta: String },
    ThinkingEnd { content_index: usize },
    ToolcallStart { content_index: usize, id: String, tool_name: String },
    ToolcallDelta { content_index: usize, delta: String },
    ToolcallEnd { content_index: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The request exceeded the model's context window.
    ContextOverflow,
    /// The request body exceeded a size limit of the server or a proxy in front of it (HTTP 413).
    RequestTooLarge,
    /// Transient failure (rate limit, overload, server error, connection drop).
    Retryable,
    /// Authentication, validation, or other permanent failure.
    Fatal,
}

#[derive(Debug, Clone)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after: Option<Duration>,
    /// The size of the request a `RequestTooLarge` error rejected.
    pub rejected: Option<RequestSize>,
}

/// The size of a request body as sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestSize {
    pub bytes: usize,
    /// Images the request carried.
    pub images: usize,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

impl ProviderError {
    pub fn fatal(message: impl Into<String>) -> Self {
        Self { kind: ErrorKind::Fatal, message: message.into(), retry_after: None, rejected: None }
    }

    pub fn retryable(message: impl Into<String>) -> Self {
        Self { kind: ErrorKind::Retryable, message: message.into(), retry_after: None, rejected: None }
    }

    /// Classify an HTTP error response.
    fn from_status(status: reqwest::StatusCode, body: &str, retry_after: Option<Duration>) -> Self {
        let detail = extract_error_message(body);
        // Proxy error pages repeat the status, as in "413 Request Entity Too Large".
        let code = status.as_u16().to_string();
        let detail = detail.strip_prefix(&code).and_then(|rest| rest.strip_prefix(' ')).unwrap_or(&detail);
        let message = format!("HTTP {code}: {detail}");
        let kind = if is_context_overflow(&message) {
            ErrorKind::ContextOverflow
        } else if status == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
            // Some providers answer a request over a token rate limit with 413 as well; fewer
            // tokens, not fewer bytes, is what such a request needs.
            if message.to_lowercase().contains("token") {
                ErrorKind::ContextOverflow
            } else {
                ErrorKind::RequestTooLarge
            }
        } else if status.as_u16() == 429 || status.as_u16() == 408 || status.as_u16() == 409 || status.is_server_error()
        {
            ErrorKind::Retryable
        } else {
            ErrorKind::Fatal
        };
        Self { kind, message, retry_after, rejected: None }
    }

    /// Classify an error reported inside the event stream.
    fn from_stream_error(message: String) -> Self {
        let lower = message.to_lowercase();
        let kind = if is_context_overflow(&message) {
            ErrorKind::ContextOverflow
        } else if lower.contains("overloaded")
            || lower.contains("rate limit")
            || lower.contains("rate_limit")
            || lower.contains("internal server error")
            || lower.contains("api_error")
            || lower.contains("timeout")
        {
            ErrorKind::Retryable
        } else {
            ErrorKind::Fatal
        };
        Self { kind, message, retry_after: None, rejected: None }
    }
}

/// Pull a human-readable message out of a JSON error body, falling back to the raw text.
fn extract_error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        let error = value.get("error").unwrap_or(&value);
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            let kind = error.get("type").and_then(Value::as_str);
            return match kind {
                Some(kind) => format!("{kind}: {message}"),
                None => message.to_string(),
            };
        }
        if let Some(message) = error.as_str() {
            return message.to_string();
        }
    }
    // Proxies such as nginx answer with an HTML page whose title names the error.
    if let Some(title) = html_title(body) {
        return title;
    }
    let trimmed = body.trim();
    if trimmed.is_empty() { "(empty response body)".to_string() } else { trimmed.chars().take(2000).collect() }
}

/// The text of the `<title>` element of an HTML page.
fn html_title(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = start + lower[start..].find("</title>")?;
    let title = body[start..end].trim();
    (!title.is_empty()).then(|| title.to_string())
}

/// `path` under the API's `/v1` prefix, which `base_url` may already end with.
pub(crate) fn v1_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    format!("{base}/v1/{path}")
}

/// Recognize context-window overflow errors across Anthropic, OpenAI, and LiteLLM.
fn is_context_overflow(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "prompt is too long",
        "context window",
        "context_length_exceeded",
        "maximum context length",
        "input is too long",
        "too many tokens",
        "exceeds the context",
        "model_context_window_exceeded",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Build an empty assistant message for `model`.
pub fn new_assistant_message(model: &Model, thinking: ThinkingLevel) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        thinking_level: (!model.thinking_levels.is_empty()).then_some(thinking),
        timestamp: now_ms(),
        duration_ms: None,
    }
}

pub type DeltaSink<'a> = dyn FnMut(&AssistantMessage, StreamDelta) + Send + 'a;

/// The HTTP client for model servers.
pub fn http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .user_agent(concat!("viper/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Stream one model response into `out`.
///
/// On success `out.stop_reason` is set from the provider. On failure `out` holds whatever was
/// received before the error; the caller decides whether to retry.
pub async fn stream(
    client: &reqwest::Client,
    request: &Request<'_>,
    out: &mut AssistantMessage,
    on_delta: &mut DeltaSink<'_>,
    cancel: &CancellationToken,
) -> Result<(), ProviderError> {
    let api_key = match &request.model.api_key {
        Some(source) => source.resolve().map_err(|err| ProviderError::fatal(format!("{err:#}")))?,
        None => None,
    };
    let Some(api_key) = api_key else {
        let hint = request.model.api_key.as_ref().map(|s| s.describe()).unwrap_or_else(|| "an apiKey".into());
        return Err(ProviderError::fatal(format!(
            "no API key for provider '{}' (expected {hint})",
            request.model.provider
        )));
    };
    let (body, size) = encode_body(request);
    let model = request.model;
    let result = match model.api {
        Api::AnthropicMessages => anthropic::stream(client, model, body, &api_key, out, on_delta, cancel).await,
        Api::OpenAiCompletions => openai::stream(client, model, body, &api_key, out, on_delta, cancel).await,
    };
    let result = result.map_err(|mut err| {
        if err.kind == ErrorKind::RequestTooLarge {
            let images = match size.images {
                0 => String::new(),
                1 => " with 1 image".to_string(),
                n => format!(" with {n} images"),
            };
            err.message = format!("{} (the request was {}{images})", err.message, format_size(size.bytes));
            err.rejected = Some(size);
        }
        err
    });
    attribute_cache_writes(request, &mut out.usage);
    request.model.compute_cost(&mut out.usage);
    result
}

fn build_body(request: &Request<'_>) -> Value {
    match request.model.api {
        Api::AnthropicMessages => anthropic::build_body(request),
        Api::OpenAiCompletions => openai::build_body(request),
    }
}

fn serialize(body: &Value) -> Vec<u8> {
    serde_json::to_vec(body).expect("a JSON value always serializes")
}

/// The request body as sent, within `request.max_request_bytes` when omitting images can bring it
/// there, and its size.
fn encode_body(request: &Request<'_>) -> (Vec<u8>, RequestSize) {
    let sent_images = |messages: &[Message]| if request.model.images { count_images(messages) } else { 0 };
    let body = serialize(&build_body(request));
    let fitted = request
        .max_request_bytes
        // Models without image support are sent none (see `normalize_messages`).
        .filter(|limit| request.model.images && body.len() > *limit)
        .and_then(|limit| fit_to_limit(request.messages, body.len() - limit, limit));
    let Some(fitted) = fitted else {
        let size = RequestSize { bytes: body.len(), images: sent_images(request.messages) };
        return (body, size);
    };
    // The result can still be over the limit, when text alone is; the server has the last word.
    let body = serialize(&build_body(&Request { messages: &fitted, ..*request }));
    let size = RequestSize { bytes: body.len(), images: sent_images(&fitted) };
    (body, size)
}

pub(crate) fn count_images(messages: &[Message]) -> usize {
    messages.iter().filter_map(input_content).flatten().filter(|b| matches!(b, ContentBlock::Image { .. })).count()
}

/// The content of the messages that can carry images.
fn input_content(message: &Message) -> Option<&Vec<ContentBlock>> {
    match message {
        Message::User(m) => Some(&m.content),
        Message::ToolResult(m) => Some(&m.content),
        _ => None,
    }
}

/// `messages` with images replaced by a note, oldest first, until at least `excess` bytes are
/// saved or no images are left, so a request goes under a server's size limit of `limit` bytes.
/// `None` when there are no images to omit.
fn fit_to_limit(messages: &[Message], excess: usize, limit: usize) -> Option<Vec<Message>> {
    if count_images(messages) == 0 {
        return None;
    }
    let limit = format_size(limit);
    let mut fitted = messages.to_vec();
    let mut saved = 0;
    'messages: for message in &mut fitted {
        let (content, from_tool) = match message {
            Message::User(m) => (&mut m.content, false),
            Message::ToolResult(m) => (&mut m.content, true),
            _ => continue,
        };
        for block in content.iter_mut() {
            if saved >= excess {
                break 'messages;
            }
            let ContentBlock::Image { data, mime_type } = block else { continue };
            let note = if from_tool {
                format!(
                    "[Image omitted to keep the request within the provider's size limit ({limit}). Read the file \
                     again to see it scaled to fit.]"
                )
            } else {
                format!("[Image omitted to keep the request within the provider's size limit ({limit}).]")
            };
            saved += (data.len() + mime_type.len()).saturating_sub(note.len());
            *block = ContentBlock::text(note);
        }
    }
    Some(fitted)
}

/// Without a breakdown of cache writes by retention from the provider, every write used the
/// retention the request asked for.
fn attribute_cache_writes(request: &Request<'_>, usage: &mut Usage) {
    if request.cache_breakpoints() == Some(CacheRetention::Long) && usage.cache_write_1h.is_none() {
        usage.cache_write_1h = Some(usage.cache_write);
    }
}

/// Apply authentication and custom headers. Headers whose environment variable is unset are omitted.
pub(crate) fn apply_auth(
    builder: reqwest::RequestBuilder,
    model: &Model,
    api_key: &str,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    let mut builder = match model.auth_header {
        AuthHeader::XApiKey => builder.header("x-api-key", api_key),
        AuthHeader::Bearer => builder.bearer_auth(api_key),
    };
    if model.api == Api::AnthropicMessages {
        builder = builder.header("anthropic-version", anthropic::API_VERSION);
    }
    for (name, value) in &model.headers {
        let value = value.resolve().map_err(|e| ProviderError::fatal(format!("header '{name}': {e:#}")))?;
        if let Some(value) = value {
            builder = builder.header(name, value);
        }
    }
    Ok(builder)
}

/// Outcome of checking an API key with `check_credentials`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialCheck {
    /// The server accepted the key and reported this many models.
    Accepted(usize),
    /// The server rejected the key (HTTP 401 or 403).
    Rejected(String),
    /// The key could not be checked: the server was unreachable or does not list models.
    Unverified(String),
}

/// Check `api_key` against the model's server by listing its models (`GET /v1/models`, which
/// Anthropic, OpenAI-compatible servers, and LiteLLM provide).
pub async fn check_credentials(client: &reqwest::Client, model: &Model, api_key: &str) -> CredentialCheck {
    let builder = client.get(v1_url(&model.base_url, "models")).timeout(Duration::from_secs(20));
    let builder = match apply_auth(builder, model, api_key) {
        Ok(builder) => builder,
        Err(err) => return CredentialCheck::Unverified(err.message),
    };
    let response = match builder.send().await {
        Ok(response) => response,
        Err(err) => return CredentialCheck::Unverified(format!("request failed: {}", error_chain(&err))),
    };
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        let body = response.text().await.unwrap_or_default();
        return CredentialCheck::Rejected(ProviderError::from_status(status, &body, None).message);
    }
    if !status.is_success() {
        return CredentialCheck::Unverified(format!("listing models returned HTTP {status}"));
    }
    match response.json::<Value>().await {
        Ok(body) => CredentialCheck::Accepted(body.get("data").and_then(Value::as_array).map_or(0, Vec::len)),
        Err(err) => CredentialCheck::Unverified(format!("unexpected model list: {err}")),
    }
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?;
    value.trim().parse::<f64>().ok().filter(|secs| *secs >= 0.0).map(Duration::from_secs_f64)
}

/// A POST of the JSON `body` to `url`, asking for a server-sent event stream.
fn post_stream(client: &reqwest::Client, url: String, body: Vec<u8>) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
}

/// Send the request and return the response if it succeeded.
pub(crate) async fn send(
    builder: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError> {
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::fatal("aborted")),
        response = builder.send() => response,
    };
    let response =
        response.map_err(|err| ProviderError::retryable(format!("request failed: {}", error_chain(&err))))?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = retry_after(response.headers());
    let body = response.text().await.unwrap_or_default();
    Err(ProviderError::from_status(status, &body, retry_after))
}

fn error_chain(err: &dyn std::error::Error) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// Merge model-level `extraBody` fields into a request body.
fn merge_extra_body(body: &mut Value, model: &Model) {
    if let (Some(Value::Object(extra)), Value::Object(target)) = (&model.extra_body, body) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
}

/// Parse accumulated tool-call JSON strictly. Empty input means no arguments.
fn parse_tool_arguments(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Err(raw.to_string()),
    }
}

/// Fill in the final arguments of the tool call at `index` from its raw JSON.
fn finish_tool_call(out: &mut AssistantMessage, index: usize, raw: &str) {
    if let Some(ContentBlock::ToolCall { arguments, invalid_arguments, .. }) = out.content.get_mut(index) {
        match parse_tool_arguments(raw) {
            Ok(value) => *arguments = value,
            Err(raw) => {
                *arguments = Value::Object(Default::default());
                *invalid_arguments = Some(raw);
            }
        }
    }
}

/// Messages ready for a provider: errored/aborted assistant turns dropped, orphaned tool calls
/// answered with synthetic error results, and images removed for text-only models.
pub(crate) fn normalize_messages(messages: &[Message], model: &Model) -> Vec<Message> {
    use crate::message::ToolResultMessage;

    let mut result: Vec<Message> = Vec::with_capacity(messages.len());
    let mut pending: Vec<(String, String)> = Vec::new();
    let mut answered: std::collections::HashSet<String> = Default::default();

    let close = |result: &mut Vec<Message>,
                 pending: &mut Vec<(String, String)>,
                 answered: &mut std::collections::HashSet<String>| {
        for (id, name) in pending.drain(..) {
            if !answered.contains(&id) {
                result.push(Message::ToolResult(ToolResultMessage {
                    tool_call_id: id,
                    tool_name: name,
                    content: vec![ContentBlock::text("No result provided")],
                    is_error: true,
                    details: None,
                    timestamp: now_ms(),
                    duration_ms: None,
                }));
            }
        }
        answered.clear();
    };

    for message in messages {
        match message {
            Message::Assistant(assistant) => {
                close(&mut result, &mut pending, &mut answered);
                if matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted) {
                    continue;
                }
                pending = assistant.tool_calls().map(|call| (call.id.to_string(), call.name.to_string())).collect();
                result.push(message.clone());
            }
            Message::ToolResult(tool_result) => {
                answered.insert(tool_result.tool_call_id.clone());
                result.push(message.clone());
            }
            Message::BashExecution(bash) if bash.exclude_from_context => {}
            _ => {
                close(&mut result, &mut pending, &mut answered);
                result.push(message.clone());
            }
        }
    }
    close(&mut result, &mut pending, &mut answered);

    if !model.images {
        for message in &mut result {
            let content = match message {
                Message::User(m) => &mut m.content,
                Message::ToolResult(m) => &mut m.content,
                _ => continue,
            };
            for block in content.iter_mut() {
                if matches!(block, ContentBlock::Image { .. }) {
                    *block = ContentBlock::text("(image omitted: model does not support images)");
                }
            }
        }
    }
    result
}

/// Whether an assistant message was produced by `model`, so its thinking signatures are valid.
fn same_model(message: &AssistantMessage, model: &Model) -> bool {
    message.provider == model.provider && message.model == model.id && message.api == model.api
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreported_cache_writes_use_the_requested_retention() {
        let model = crate::config::builtin_anthropic_models().remove(0);
        let mut request = Request {
            model: &model,
            system_prompt: "",
            messages: &[],
            tools: &[],
            thinking: ThinkingLevel::Off,
            max_tokens: None,
            max_request_bytes: None,
            cache_retention: Some(CacheRetention::Long),
        };
        let mut usage = Usage { cache_write: 900, ..Default::default() };
        attribute_cache_writes(&request, &mut usage);
        assert_eq!(usage.cache_write_1h, Some(900));

        // A reported breakdown is kept, and five-minute requests write no one-hour entries.
        let mut reported = Usage { cache_write: 900, cache_write_1h: Some(0), ..Default::default() };
        attribute_cache_writes(&request, &mut reported);
        assert_eq!(reported.cache_write_1h, Some(0));
        request.cache_retention = Some(CacheRetention::Short);
        let mut short = Usage { cache_write: 900, ..Default::default() };
        attribute_cache_writes(&request, &mut short);
        assert_eq!(short.cache_write_1h, None);
    }

    fn image_message(tool: bool, base64_len: usize) -> Message {
        let content = vec![
            ContentBlock::text("Read image file [image/png]"),
            ContentBlock::Image { data: "A".repeat(base64_len), mime_type: "image/png".into() },
        ];
        if tool {
            Message::ToolResult(crate::message::ToolResultMessage {
                tool_call_id: "t1".into(),
                tool_name: "read".into(),
                content,
                is_error: false,
                details: None,
                timestamp: 0,
                duration_ms: None,
            })
        } else {
            Message::User(crate::message::UserMessage::new(content))
        }
    }

    #[test]
    fn requests_over_the_limit_omit_the_oldest_images() {
        let model = crate::config::builtin_anthropic_models().remove(0);
        let messages = vec![image_message(false, 300_000), image_message(true, 200_000), image_message(true, 100_000)];
        let mut request = Request {
            model: &model,
            system_prompt: "",
            messages: &messages,
            tools: &[],
            thinking: ThinkingLevel::Off,
            max_tokens: None,
            max_request_bytes: None,
            cache_retention: None,
        };
        let (_, size) = encode_body(&request);
        assert_eq!(size.images, 3);
        assert!(size.bytes > 600_000);

        // Omitting the oldest image is enough for this limit.
        request.max_request_bytes = Some(350_000);
        let (body, size) = encode_body(&request);
        assert_eq!(size, RequestSize { bytes: body.len(), images: 2 });
        assert!(size.bytes <= 350_000);

        // This one takes the two oldest; the newest stays.
        request.max_request_bytes = Some(250_000);
        let (body, size) = encode_body(&request);
        assert_eq!(size, RequestSize { bytes: body.len(), images: 1 });
        assert!(size.bytes <= 250_000);
        let body = String::from_utf8(body).unwrap();
        let user_note = "[Image omitted to keep the request within the provider's size limit (244.1KB).]";
        let tool_note = "(244.1KB). Read the file again to see it scaled to fit.]";
        assert!(body.contains(user_note) && body.contains(tool_note), "{body:.2000}");
        assert!(body.contains(&"A".repeat(100_000)) && !body.contains(&"A".repeat(200_000)));

        // A request that cannot fit is sent with every image omitted, for the server to judge.
        request.max_request_bytes = Some(1000);
        let (_, size) = encode_body(&request);
        assert_eq!(size.images, 0);
    }

    #[test]
    fn http_413_is_a_request_too_large() {
        let nginx = "<html><head><title>413 Request Entity Too Large</title></head>\n<body><center><h1>413 Request \
                     Entity Too Large</h1></center><hr><center>nginx</center></body></html>";
        let err = ProviderError::from_status(reqwest::StatusCode::PAYLOAD_TOO_LARGE, nginx, None);
        assert_eq!(err.kind, ErrorKind::RequestTooLarge);
        assert_eq!(err.message, "HTTP 413: Request Entity Too Large");
        let anthropic =
            r#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#;
        let err = ProviderError::from_status(reqwest::StatusCode::PAYLOAD_TOO_LARGE, anthropic, None);
        assert_eq!(err.kind, ErrorKind::RequestTooLarge);
        assert_eq!(err.message, "HTTP 413: request_too_large: Request exceeds the maximum size");
        let token_rate = r#"{"error":{"message":"Request too large for model `m` on tokens per minute (TPM): Limit 6000, Requested 9000","type":"tokens"}}"#;
        let err = ProviderError::from_status(reqwest::StatusCode::PAYLOAD_TOO_LARGE, token_rate, None);
        assert_eq!(err.kind, ErrorKind::ContextOverflow);
    }

    #[test]
    fn v1_urls_accept_bases_with_or_without_v1() {
        assert_eq!(v1_url("https://api.anthropic.com", "messages"), "https://api.anthropic.com/v1/messages");
        assert_eq!(v1_url("http://localhost:4000/v1/", "models"), "http://localhost:4000/v1/models");
    }

    #[test]
    fn overflow_detection() {
        assert!(is_context_overflow(
            "HTTP 400: invalid_request_error: prompt is too long: 250000 tokens > 200000 maximum"
        ));
        assert!(is_context_overflow("This model's maximum context length is 131072 tokens"));
        assert!(!is_context_overflow("HTTP 401: authentication_error: invalid x-api-key"));
    }

    #[test]
    fn error_message_extraction() {
        let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(extract_error_message(body), "overloaded_error: Overloaded");
        assert_eq!(extract_error_message("plain text"), "plain text");
    }

    #[test]
    fn tool_argument_parsing() {
        assert_eq!(parse_tool_arguments("").unwrap(), serde_json::json!({}));
        assert_eq!(parse_tool_arguments(r#"{"a":1}"#).unwrap(), serde_json::json!({"a": 1}));
        assert!(parse_tool_arguments(r#"{"a":"#).is_err());
        assert!(parse_tool_arguments("[1]").is_err());
    }
}
