//! The agent runtime: owns the conversation, runs the model/tool loop, and emits events.
//!
//! [`Agent`] is a cheap, cloneable handle. A run executes on a background task so the UI or RPC
//! client can keep reading state, queueing messages, and aborting while the model works. State
//! lives behind a mutex that is only held for short, non-async sections.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::compaction::{self, CompactionResult};
use crate::config::{CacheRetention, CacheWarming, Model, ModelRegistry, Settings, ThinkingLevel};
use crate::context::{ContextFile, Skill};
use crate::message::{
    AssistantMessage, BashExecutionMessage, ContentBlock, Message, StopReason, ToolCallRef, ToolResultMessage, Usage,
    UserMessage, now_ms,
};
use crate::prompt_cache;
use crate::provider::{self, ErrorKind, ProviderError, Request, StreamDelta, ToolSpec};
use crate::session::{Entry, SessionStore, UsageKind, iso_now, new_entry_id};
use crate::tools::{ShellConfig, Tool, ToolContext, ToolOutput, UpdateFn};

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
    /// The provider rejected a request with no images left to omit as too large.
    RequestTooLarge,
}

/// Events emitted while the agent works. Serialized as the JSON/RPC event stream.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum AgentEvent {
    AgentStart,
    AgentEnd {
        messages: Vec<Message>,
    },
    TurnStart,
    TurnEnd {
        message: Message,
        tool_results: Vec<Message>,
    },
    MessageStart {
        message: Message,
    },
    MessageUpdate {
        assistant_message_event: StreamDelta,
        usage: Usage,
    },
    MessageEnd {
        message: Message,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        partial_result: ToolOutput,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: ToolOutput,
        is_error: bool,
        duration_ms: u64,
    },
    CompactionStart {
        reason: CompactionReason,
    },
    CompactionEnd {
        reason: CompactionReason,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<CompactionResult>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    /// The provider rejected a request as too large (HTTP 413). Its requests are now kept under
    /// `limit_bytes` by omitting older images, and the request is retried.
    RequestSizeRetry {
        limit_bytes: usize,
        error_message: String,
    },
    /// A queued steering or follow-up message was consumed into the conversation.
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    /// The prompt cache was refreshed before it expired, at this cost (see `prompt_cache`).
    CacheWarm {
        usage: Usage,
    },
}

// ---------------------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Busy {
    Running,
    Compacting,
    Bash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueueMode {
    Steer,
    FollowUp,
}

/// Everything fixed for the lifetime of the agent.
pub struct AgentSetup {
    pub cwd: PathBuf,
    pub settings: Settings,
    pub tools: Vec<Arc<dyn Tool>>,
    pub system_prompt: String,
    pub context_files: Vec<ContextFile>,
    pub skills: Vec<Skill>,
    pub skill_warnings: Vec<String>,
}

struct State {
    /// Configured models; replaced when credentials change (`/login`, `/logout`).
    registry: Arc<ModelRegistry>,
    model: Model,
    thinking: ThinkingLevel,
    session: SessionStore,
    messages: Vec<Message>,
    busy: Option<Busy>,
    cancel: Option<CancellationToken>,
    steering: VecDeque<UserMessage>,
    follow_up: VecDeque<UserMessage>,
    auto_compaction: bool,
    /// Auto-compact windows set per model (`provider/model-id`), from settings and `/autocompact`.
    auto_compact_windows: BTreeMap<String, u64>,
    auto_retry: bool,
    /// Lifetime of the cache breakpoints in model requests, from settings and `/cache`.
    cache_retention: CacheRetention,
    /// Request size limits learned from providers that rejected a request as too large, by
    /// provider. Each is below the size of a request the provider rejected.
    request_limits: BTreeMap<String, usize>,
    /// Replaces the cache lifetime and refresh delay of the configured retention.
    #[cfg(test)]
    cache_timing: Option<prompt_cache::Timing>,
}

/// A model request as sent, so it can be repeated to refresh its cached prefix.
struct SentRequest {
    model: Model,
    thinking: ThinkingLevel,
    messages: Vec<Message>,
    retention: CacheRetention,
    max_request_bytes: Option<usize>,
    /// When the request was sent, so when its cache entry was written or last read.
    started: Instant,
}

struct Inner {
    setup: AgentSetup,
    client: reqwest::Client,
    shell: ShellConfig,
    tool_specs: Vec<ToolSpec>,
    state: Mutex<State>,
    events: mpsc::UnboundedSender<AgentEvent>,
    idle: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct Agent {
    inner: Arc<Inner>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSnapshot {
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub session_file: Option<PathBuf>,
    pub session_id: String,
    pub session_name: Option<String>,
    pub auto_compaction_enabled: bool,
    /// Configured context size at which auto-compaction triggers; `None` means the model default.
    pub auto_compact_window: Option<u64>,
    /// Context size at which auto-compaction actually triggers for the current model.
    pub compaction_threshold: u64,
    pub auto_retry_enabled: bool,
    pub cache_retention: CacheRetention,
    pub message_count: usize,
    pub pending_message_count: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    pub session_file: Option<PathBuf>,
    pub session_id: String,
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_calls: usize,
    pub tool_results: usize,
    pub total_messages: usize,
    pub tokens: Usage,
    pub cost: f64,
    /// Estimated tokens in the current context and the model's window.
    pub context_tokens: u64,
    pub context_window: u64,
    /// Configured auto-compact window for the current model, if any.
    pub auto_compact_window: Option<u64>,
    /// Context size at which auto-compaction triggers for the current model.
    pub compaction_threshold: u64,
}

impl Agent {
    pub fn new(
        setup: AgentSetup,
        registry: ModelRegistry,
        model: Model,
        thinking: ThinkingLevel,
        session: SessionStore,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<Agent> {
        let client = provider::http_client()?;
        let shell = ShellConfig::resolve(setup.settings.shell_path.as_deref());
        let tool_specs = setup.tools.iter().map(|t| t.spec()).collect();
        let messages = session.messages();
        let thinking = model.clamp_thinking(thinking);
        let state = State {
            auto_compaction: setup.settings.compaction.enabled,
            auto_compact_windows: setup
                .settings
                .model_settings
                .iter()
                .filter_map(|(key, settings)| Some((key.clone(), settings.auto_compact_window?)))
                .collect(),
            auto_retry: setup.settings.retry.enabled,
            cache_retention: setup.settings.cache_retention,
            request_limits: BTreeMap::new(),
            registry: Arc::new(registry),
            model,
            thinking,
            session,
            messages,
            busy: None,
            cancel: None,
            steering: VecDeque::new(),
            follow_up: VecDeque::new(),
            #[cfg(test)]
            cache_timing: None,
        };
        let (idle, _) = watch::channel(true);
        let agent = Agent {
            inner: Arc::new(Inner { setup, client, shell, tool_specs, state: Mutex::new(state), events, idle }),
        };
        agent.record_model_if_changed()?;
        Ok(agent)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().expect("agent state poisoned")
    }

    fn emit(&self, event: AgentEvent) {
        // The receiver going away (UI shutting down) is not an error for the agent.
        let _ = self.inner.events.send(event);
    }

    pub fn setup(&self) -> &AgentSetup {
        &self.inner.setup
    }

    pub fn cwd(&self) -> &Path {
        &self.inner.setup.cwd
    }

    /// Persist the current model and thinking level if they differ from the session's record.
    fn record_model_if_changed(&self) -> Result<()> {
        let mut state = self.state();
        let model_key = (state.model.provider.clone(), state.model.local_id().to_string());
        if state.session.last_model().as_ref() != Some(&model_key) {
            state.session.append(Entry::ModelChange {
                id: new_entry_id(),
                timestamp: iso_now(),
                provider: model_key.0,
                model_id: model_key.1,
            })?;
        }
        let thinking = state.thinking;
        if state.session.last_thinking_level() != Some(thinking) {
            state.session.append(Entry::ThinkingLevelChange {
                id: new_entry_id(),
                timestamp: iso_now(),
                thinking_level: thinking,
            })?;
        }
        Ok(())
    }

    // --- Accessors ----------------------------------------------------------------------------

    pub fn model(&self) -> Model {
        self.state().model.clone()
    }

    pub fn thinking(&self) -> ThinkingLevel {
        self.state().thinking
    }

    pub fn busy(&self) -> Option<Busy> {
        self.state().busy
    }

    pub fn messages(&self) -> Vec<Message> {
        self.state().messages.clone()
    }

    /// Every message recorded in the session, including compacted history.
    pub fn session_messages(&self) -> Vec<Message> {
        self.state().session.all_messages().cloned().collect()
    }

    pub fn session_path(&self) -> Option<PathBuf> {
        self.state().session.path().map(Path::to_path_buf)
    }

    pub fn session_name(&self) -> Option<String> {
        self.state().session.name()
    }

    /// The messages waiting to steer the current run and to follow it.
    pub fn queued(&self) -> (Vec<UserMessage>, Vec<UserMessage>) {
        let state = self.state();
        (state.steering.iter().cloned().collect(), state.follow_up.iter().cloned().collect())
    }

    pub fn snapshot(&self) -> AgentSnapshot {
        let state = self.state();
        AgentSnapshot {
            model: state.model.clone(),
            thinking_level: state.thinking,
            is_streaming: state.busy == Some(Busy::Running),
            is_compacting: state.busy == Some(Busy::Compacting),
            session_file: state.session.path().map(Path::to_path_buf),
            session_id: state.session.id().to_string(),
            session_name: state.session.name(),
            auto_compaction_enabled: state.auto_compaction,
            auto_compact_window: self.configured_window(&state),
            compaction_threshold: self.threshold(&state),
            auto_retry_enabled: state.auto_retry,
            cache_retention: state.cache_retention,
            message_count: state.messages.len(),
            pending_message_count: state.steering.len() + state.follow_up.len(),
        }
    }

    pub fn stats(&self) -> SessionStats {
        let state = self.state();
        let mut stats = SessionStats {
            session_file: state.session.path().map(Path::to_path_buf),
            session_id: state.session.id().to_string(),
            user_messages: 0,
            assistant_messages: 0,
            tool_calls: 0,
            tool_results: 0,
            total_messages: 0,
            tokens: state.session.total_usage(),
            cost: 0.0,
            context_tokens: compaction::estimate_context_tokens(&state.messages),
            context_window: state.model.context_window,
            auto_compact_window: self.configured_window(&state),
            compaction_threshold: self.threshold(&state),
        };
        stats.cost = stats.tokens.cost.total;
        for message in state.session.all_messages() {
            stats.total_messages += 1;
            match message {
                Message::User(_) => stats.user_messages += 1,
                Message::Assistant(a) => {
                    stats.assistant_messages += 1;
                    stats.tool_calls += a.tool_calls().count();
                }
                Message::ToolResult(_) => stats.tool_results += 1,
                _ => {}
            }
        }
        stats
    }

    /// The current model's expired prompt cache, when the next message would pay notably more to
    /// write it again than to read it (see `prompt_cache::stale_cache`).
    pub fn stale_cache(&self) -> Option<prompt_cache::StaleCache> {
        let state = self.state();
        let last = state.messages.iter().rev().find_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })?;
        let model = &state.model;
        // Another model has no cache entry for this context anyway.
        if last.provider != model.provider || last.model != model.id {
            return None;
        }
        // A compaction since `last` replaced the history its request cached: the next message
        // writes the compacted context however soon it is sent, so waiting has cost nothing.
        // `last` may be a kept message that survived the compaction, so the session's entry
        // order decides, not timestamps.
        let compacted_since_last = state.session.entries().iter().rev().find_map(|entry| match entry {
            Entry::Compaction { .. } => Some(true),
            Entry::Message { message: Message::Assistant(_), .. } => Some(false),
            _ => None,
        });
        if compacted_since_last == Some(true) {
            return None;
        }
        // The request that produced `last` used the cache when it started, at its timestamp.
        let idle = Duration::from_millis(u64::try_from(now_ms() - last.timestamp).unwrap_or(0));
        let retention = prompt_cache::applied_retention(state.cache_retention, &last.usage);
        prompt_cache::stale_cache(model, retention, last.usage.context_tokens(), idle)
    }

    pub fn last_assistant_text(&self) -> Option<String> {
        self.state().messages.iter().rev().find_map(|m| match m {
            Message::Assistant(a) if !a.text().is_empty() => Some(a.text()),
            _ => None,
        })
    }

    // --- Settings -----------------------------------------------------------------------------

    pub fn registry(&self) -> Arc<ModelRegistry> {
        self.state().registry.clone()
    }

    /// Replace the configured models (after `/login` or `/logout`). The current model is refreshed
    /// from the new registry so it uses the new base URL and key. If it is no longer configured,
    /// it still follows its provider's connection, so a deleted key is never kept in use and a new
    /// one is never sent to the old server. Without its provider it has no key.
    pub fn set_registry(&self, registry: ModelRegistry) {
        let mut state = self.state();
        let key = state.model.key();
        match registry.all().iter().find(|m| m.key() == key) {
            Some(model) => state.model = model.clone(),
            None => match registry.provider_model(&state.model.provider) {
                Some(provider) => {
                    state.model.base_url.clone_from(&provider.base_url);
                    state.model.auth_header = provider.auth_header;
                    state.model.api_key.clone_from(&provider.api_key);
                }
                None => state.model.api_key = None,
            },
        }
        state.registry = Arc::new(registry);
    }

    /// The HTTP client used for model requests.
    pub fn http_client(&self) -> &reqwest::Client {
        &self.inner.client
    }

    /// Switch models. Fails without changing anything when the model has no API key.
    pub fn set_model(&self, model: Model) -> Result<()> {
        crate::config::ensure_credentials(&model)?;
        {
            let mut state = self.state();
            state.thinking = model.clamp_thinking(state.thinking);
            state.model = model;
        }
        self.record_model_if_changed()
    }

    /// Set the thinking level, clamped to what the model supports. Returns the applied level.
    pub fn set_thinking(&self, level: ThinkingLevel) -> Result<ThinkingLevel> {
        let applied = {
            let mut state = self.state();
            state.thinking = state.model.clamp_thinking(level);
            state.thinking
        };
        self.record_model_if_changed()?;
        Ok(applied)
    }

    /// Advance to the next supported thinking level, wrapping around.
    pub fn cycle_thinking(&self) -> Result<Option<ThinkingLevel>> {
        let next = {
            let state = self.state();
            let levels = &state.model.thinking_levels;
            if levels.len() < 2 {
                return Ok(None);
            }
            let index = levels.iter().position(|l| *l == state.thinking).unwrap_or(0);
            levels[(index + 1) % levels.len()]
        };
        self.set_thinking(next).map(Some)
    }

    pub fn set_auto_compaction(&self, enabled: bool) {
        self.state().auto_compaction = enabled;
    }

    /// Set the current model's auto-compact window for this agent; `None` returns to the
    /// default. Persisting it is the caller's choice.
    pub fn set_auto_compact_window(&self, window: Option<u64>) {
        let mut state = self.state();
        let key = state.model.key();
        match window {
            Some(window) => state.auto_compact_windows.insert(key, window),
            None => state.auto_compact_windows.remove(&key),
        };
    }

    fn configured_window(&self, state: &State) -> Option<u64> {
        state.auto_compact_windows.get(&state.model.key()).copied().or(self
            .inner
            .setup
            .settings
            .compaction
            .auto_compact_window)
    }

    fn threshold(&self, state: &State) -> u64 {
        compaction::compaction_threshold(
            state.model.context_window,
            self.inner.setup.settings.compaction.reserve_tokens,
            self.configured_window(state),
        )
    }

    pub fn set_auto_retry(&self, enabled: bool) {
        self.state().auto_retry = enabled;
    }

    /// Set the lifetime of cache entries written by later requests. Persisting it is the
    /// caller's choice.
    pub fn set_cache_retention(&self, retention: CacheRetention) {
        self.state().cache_retention = retention;
    }

    pub fn set_session_name(&self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            bail!("session name must not be empty");
        }
        self.state().session.append(Entry::SessionInfo {
            id: new_entry_id(),
            timestamp: iso_now(),
            name: name.to_string(),
        })
    }

    // --- Sessions -----------------------------------------------------------------------------

    fn require_idle(state: &State) -> Result<()> {
        match state.busy {
            None => Ok(()),
            Some(Busy::Running) => bail!("the agent is busy; abort or wait for it to finish"),
            Some(Busy::Compacting) => bail!("compaction is in progress"),
            Some(Busy::Bash) => bail!("a command is running"),
        }
    }

    /// Fail when a run, a compaction, or a command is in progress.
    pub fn ensure_idle(&self) -> Result<()> {
        Self::require_idle(&self.state())
    }

    /// Start a new session, saved to disk only if the current one is.
    pub fn new_session(&self) -> Result<()> {
        {
            let mut state = self.state();
            Self::require_idle(&state)?;
            let persist = state.session.path().is_some();
            state.session = SessionStore::create(&self.inner.setup.cwd, persist);
            state.messages.clear();
            state.steering.clear();
            state.follow_up.clear();
        }
        self.record_model_if_changed()
    }

    /// Load a saved session, restoring its model and thinking level when available.
    pub fn switch_session(&self, path: &Path) -> Result<Vec<String>> {
        let (session, warnings) = SessionStore::open(path)?;
        {
            let mut state = self.state();
            Self::require_idle(&state)?;
            if let Some((provider, id)) = session.last_model()
                && let Ok(model) = state.registry.find(&format!("{provider}/{id}"))
            {
                state.model = model;
            }
            if let Some(level) = session.last_thinking_level() {
                state.thinking = state.model.clamp_thinking(level);
            }
            state.messages = session.messages();
            state.session = session;
            state.steering.clear();
            state.follow_up.clear();
        }
        self.record_model_if_changed()?;
        Ok(warnings)
    }

    // --- Prompting ----------------------------------------------------------------------------

    /// Send a user message. When the agent is running, `queue` decides whether the message
    /// steers the current run or waits as a follow-up; without it, a busy agent is an error.
    pub fn prompt(&self, content: Vec<ContentBlock>, queue: Option<QueueMode>) -> Result<PromptDisposition> {
        self.prompt_message(UserMessage::new(content), queue)
    }

    /// [`Agent::prompt`] with a prepared message.
    pub fn prompt_message(&self, message: UserMessage, queue: Option<QueueMode>) -> Result<PromptDisposition> {
        let mut state = self.state();
        match state.busy {
            None => {
                self.spawn_run(&mut state, vec![Message::User(message)]);
                Ok(PromptDisposition::Started)
            }
            Some(Busy::Running) => {
                let Some(mode) = queue else {
                    bail!("the agent is busy; send the message as a steer or follow-up");
                };
                match mode {
                    QueueMode::Steer => state.steering.push_back(message),
                    QueueMode::FollowUp => state.follow_up.push_back(message),
                }
                drop(state);
                self.emit_queue();
                Ok(PromptDisposition::Queued(mode))
            }
            Some(_) => {
                // Compaction or a user command: queue as a follow-up so nothing is lost.
                state.follow_up.push_back(message);
                drop(state);
                self.emit_queue();
                Ok(PromptDisposition::Queued(QueueMode::FollowUp))
            }
        }
    }

    fn emit_queue(&self) {
        let (steering, follow_up) = self.queued();
        let text = |messages: Vec<UserMessage>| messages.iter().map(UserMessage::text).collect();
        self.emit(AgentEvent::QueueUpdate { steering: text(steering), follow_up: text(follow_up) });
    }

    /// Remove all queued messages, returning them.
    pub fn clear_queue(&self) -> (Vec<UserMessage>, Vec<UserMessage>) {
        let queued = {
            let mut state = self.state();
            (state.steering.drain(..).collect(), state.follow_up.drain(..).collect())
        };
        self.emit_queue();
        queued
    }

    /// Abort the current run or command. Queued messages are removed and returned.
    pub fn abort(&self) -> Vec<UserMessage> {
        if let Some(cancel) = self.state().cancel.clone() {
            cancel.cancel();
        }
        let (mut steering, follow_up) = self.clear_queue();
        steering.extend(follow_up);
        steering
    }

    /// Wait until no run, compaction, or command is in progress.
    pub async fn wait_idle(&self) {
        let mut idle = self.inner.idle.subscribe();
        // An error means the sender was dropped, which cannot happen while `self` is alive.
        let _ = idle.wait_for(|idle| *idle).await;
    }

    /// Mark the agent busy and return the token that cancels the work. The idle signal changes
    /// while the state lock is held, so it always agrees with `busy`.
    fn begin(&self, state: &mut State, busy: Busy) -> CancellationToken {
        let cancel = CancellationToken::new();
        state.busy = Some(busy);
        state.cancel = Some(cancel.clone());
        self.inner.idle.send_replace(false);
        cancel
    }

    fn finish_busy(&self) {
        let mut state = self.state();
        state.busy = None;
        state.cancel = None;
        self.inner.idle.send_replace(true);
    }

    /// Start a run with `messages` on a background task.
    fn spawn_run(&self, state: &mut State, messages: Vec<Message>) {
        let cancel = self.begin(state, Busy::Running);
        let agent = self.clone();
        tokio::spawn(async move { agent.run(messages, cancel).await });
    }

    /// Start the queued follow-ups if the agent is idle (used after compaction or commands).
    fn start_queued_if_idle(&self) {
        let mut state = self.state();
        if state.busy.is_some() || state.follow_up.is_empty() {
            return;
        }
        let pending: Vec<Message> = state.follow_up.drain(..).map(Message::User).collect();
        self.spawn_run(&mut state, pending);
        drop(state);
        self.emit_queue();
    }

    fn append_message(&self, message: Message) {
        let mut state = self.state();
        if let Err(err) = state.session.append_message(message.clone()) {
            eprintln!("warning: failed to save session: {err:#}");
        }
        state.messages.push(message);
    }

    // --- The run loop -------------------------------------------------------------------------

    async fn run(self, initial: Vec<Message>, cancel: CancellationToken) {
        self.emit(AgentEvent::AgentStart);
        let mut new_messages = Vec::new();
        let mut pending = initial;
        let mut compacted_to_retry = false;

        loop {
            for message in pending.drain(..) {
                self.emit(AgentEvent::MessageStart { message: message.clone() });
                self.append_message(message.clone());
                self.emit(AgentEvent::MessageEnd { message: message.clone() });
                new_messages.push(message);
            }
            if cancel.is_cancelled() {
                break;
            }

            self.compact_if_needed(&cancel).await;

            self.emit(AgentEvent::TurnStart);
            let (assistant, error, sent) = self.stream_response(&cancel).await;
            // Why the conversation must be compacted before the request can succeed, if it must.
            let mut compact_for =
                error.as_ref().filter(|err| err.kind == ErrorKind::ContextOverflow).map(|_| CompactionReason::Overflow);
            // A request too large for the provider is retried under a lower limit while it
            // carries images to omit, and otherwise handled like a context overflow. The retries
            // end: each limit is below the size just rejected, so each retry omits more images.
            let mut size_retry = None;
            if let Some(err) = error.as_ref().filter(|err| err.kind == ErrorKind::RequestTooLarge) {
                let limit = err.rejected.map(|rejected| self.learn_request_limit(&sent.model, rejected.bytes));
                let has_images = err.rejected.is_some_and(|rejected| rejected.images > 0);
                match limit {
                    Some(limit_bytes) if has_images => {
                        size_retry =
                            Some(AgentEvent::RequestSizeRetry { limit_bytes, error_message: err.message.clone() });
                    }
                    _ => compact_for = Some(CompactionReason::RequestTooLarge),
                }
            }
            let message = Message::Assistant(assistant.clone());
            self.append_message(message.clone());
            self.emit(AgentEvent::MessageEnd { message: message.clone() });
            new_messages.push(message.clone());

            if let Some(event) = size_retry {
                self.emit(AgentEvent::TurnEnd { message, tool_results: Vec::new() });
                self.emit(event);
                continue;
            }

            if let Some(reason) = compact_for.filter(|_| !compacted_to_retry && self.state().auto_compaction) {
                // Compact and retry the request once.
                compacted_to_retry = true;
                self.emit(AgentEvent::TurnEnd { message, tool_results: Vec::new() });
                if self.compact_inner(reason, None, &cancel).await.is_ok() {
                    continue;
                }
                break;
            }
            if matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted) {
                self.emit(AgentEvent::TurnEnd { message, tool_results: Vec::new() });
                break;
            }

            let has_tool_calls = assistant.tool_calls().next().is_some();
            let tool_results = if has_tool_calls {
                let tools = self.execute_tools(&assistant, &cancel);
                tokio::select! {
                    biased;
                    results = tools => results,
                    never = self.keep_cache_warm(&sent, &assistant.usage, &cancel) => match never {},
                }
            } else {
                Vec::new()
            };
            for result in &tool_results {
                self.append_message(result.clone());
                new_messages.push(result.clone());
            }
            self.emit(AgentEvent::TurnEnd { message, tool_results });

            if cancel.is_cancelled() {
                break;
            }
            let steering: Vec<Message> = self.state().steering.drain(..).map(Message::User).collect();
            if !steering.is_empty() {
                self.emit_queue();
            }
            if has_tool_calls || !steering.is_empty() {
                pending = steering;
                continue;
            }
            let follow_up: Vec<Message> = self.state().follow_up.drain(..).map(Message::User).collect();
            if !follow_up.is_empty() {
                self.emit_queue();
                pending = follow_up;
                continue;
            }
            break;
        }

        self.emit(AgentEvent::AgentEnd { messages: new_messages });
        self.finish_busy();
    }

    /// The conversation's request for `messages`. Compaction repeats it for the messages it
    /// summarizes, so it reads the same cache and keeps thinking blocks valid.
    fn request<'a>(
        &'a self,
        model: &'a Model,
        thinking: ThinkingLevel,
        messages: &'a [Message],
        retention: CacheRetention,
        max_request_bytes: Option<usize>,
    ) -> Request<'a> {
        Request {
            model,
            system_prompt: &self.inner.setup.system_prompt,
            messages,
            tools: &self.inner.tool_specs,
            thinking,
            max_tokens: None,
            max_request_bytes,
            cache_retention: Some(retention),
        }
    }

    /// The largest request `model`'s provider accepts, as configured or learned from a rejection.
    fn request_limit(state: &State, model: &Model) -> Option<usize> {
        let configured = model.max_request_bytes.map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX));
        let learned = state.request_limits.get(&model.provider).copied();
        configured.into_iter().chain(learned).min()
    }

    /// Record that `model`'s provider rejected a request of `rejected_bytes` as too large, and
    /// return the limit its requests are now kept under.
    fn learn_request_limit(&self, model: &Model, rejected_bytes: usize) -> usize {
        // The real limit is unknown; a quarter less approaches it in a few retries without
        // giving up much more of the conversation's images than it must.
        let limit = rejected_bytes / 4 * 3;
        let mut state = self.state();
        let learned = state.request_limits.entry(model.provider.clone()).or_insert(limit);
        *learned = (*learned).min(limit);
        *learned
    }

    /// The largest encoded image to attach for the current model, so that one image leaves room in
    /// a request for the rest of the conversation.
    pub fn max_image_bytes(&self) -> usize {
        let state = self.state();
        crate::images::max_encoded_bytes(Self::request_limit(&state, &state.model))
    }

    /// Stream one assistant response, retrying transient failures that happen before any
    /// content arrives. Failures are encoded in the returned message, with their kind beside it,
    /// and the request is returned as sent.
    async fn stream_response(
        &self,
        cancel: &CancellationToken,
    ) -> (AssistantMessage, Option<ProviderError>, SentRequest) {
        let (model, thinking, messages, auto_retry, retention, max_request_bytes) = {
            let state = self.state();
            let limit = Self::request_limit(&state, &state.model);
            (
                state.model.clone(),
                state.thinking,
                state.messages.clone(),
                state.auto_retry,
                state.cache_retention,
                limit,
            )
        };
        let retry = &self.inner.setup.settings.retry;
        let max_retries = if auto_retry { retry.max_retries } else { 0 };
        let request = self.request(&model, thinking, &messages, retention, max_request_bytes);

        let mut message = provider::new_assistant_message(&model, thinking);
        self.emit(AgentEvent::MessageStart { message: Message::Assistant(message.clone()) });
        let started = Instant::now();
        let mut attempt = 0;
        let error = loop {
            message = provider::new_assistant_message(&model, thinking);
            let events = self.inner.events.clone();
            let mut on_delta = |partial: &AssistantMessage, delta: StreamDelta| {
                let _ = events.send(AgentEvent::MessageUpdate { assistant_message_event: delta, usage: partial.usage });
            };
            let result = provider::stream(&self.inner.client, &request, &mut message, &mut on_delta, cancel).await;
            match result {
                Ok(()) => break None,
                Err(_) if cancel.is_cancelled() => {
                    message.stop_reason = StopReason::Aborted;
                    message.error_message = Some("Request aborted".into());
                    break None;
                }
                Err(err) if err.kind == ErrorKind::Retryable && message.content.is_empty() && attempt < max_retries => {
                    attempt += 1;
                    let backoff = Duration::from_millis(retry.base_delay_ms.saturating_mul(1 << (attempt - 1).min(16)));
                    let delay = err.retry_after.unwrap_or(backoff).min(Duration::from_secs(120));
                    self.emit(AgentEvent::AutoRetryStart {
                        attempt,
                        max_attempts: max_retries,
                        delay_ms: delay.as_millis() as u64,
                        error_message: err.message.clone(),
                    });
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            message.stop_reason = StopReason::Aborted;
                            message.error_message = Some("Request aborted".into());
                            break None;
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                Err(err) => {
                    message.stop_reason = StopReason::Error;
                    message.error_message = Some(err.message.clone());
                    break Some(err);
                }
            }
        };
        message.timestamp = now_ms() - started.elapsed().as_millis() as i64;
        message.duration_ms = Some(started.elapsed().as_millis() as u64);
        let sent = SentRequest { model, thinking, messages, retention, max_request_bytes, started };
        (message, error, sent)
    }

    /// While tools run, refresh the cached prefix of `sent` shortly before it expires whenever
    /// that is cheaper than rewriting it (see `prompt_cache`). Never returns; the caller drops it
    /// when the tools finish.
    async fn keep_cache_warm(
        &self,
        sent: &SentRequest,
        usage: &Usage,
        cancel: &CancellationToken,
    ) -> std::convert::Infallible {
        let enabled = self.inner.setup.settings.cache_warming == CacheWarming::Streaming;
        let retention = prompt_cache::applied_retention(sent.retention, usage);
        let prompt_tokens = usage.input + usage.cache_read + usage.cache_write;
        let timing = self.cache_timing(retention);
        if let Some(timing) =
            timing.filter(|_| enabled && prompt_cache::worthwhile(&sent.model, sent.thinking, retention, prompt_tokens))
        {
            let mut last_used = sent.started;
            loop {
                let due = last_used + timing.delay;
                if due > sent.started + prompt_cache::MAX_WARMING_AGE {
                    break;
                }
                tokio::time::sleep_until(due.into()).await;
                let model_changed = self.state().model.key() != sent.model.key();
                if Instant::now() > timing.deadline(due) || model_changed {
                    break;
                }
                let refreshed = Instant::now();
                if !self.refresh_cache(sent, cancel).await {
                    break;
                }
                last_used = refreshed;
            }
        }
        std::future::pending().await
    }

    fn cache_timing(&self, retention: CacheRetention) -> Option<prompt_cache::Timing> {
        #[cfg(test)]
        if let Some(timing) = self.state().cache_timing {
            return Some(timing);
        }
        prompt_cache::Timing::for_ttl(retention.ttl())
    }

    /// Repeat `sent` with a one-token output limit, which reads its cached prefix and so renews
    /// the cache. Records the cost in the session; returns whether the request succeeded.
    async fn refresh_cache(&self, sent: &SentRequest, cancel: &CancellationToken) -> bool {
        let request = Request {
            max_tokens: Some(1),
            ..self.request(&sent.model, sent.thinking, &sent.messages, sent.retention, sent.max_request_bytes)
        };
        let mut response = provider::new_assistant_message(&sent.model, sent.thinking);
        let result = provider::stream(&self.inner.client, &request, &mut response, &mut |_, _| {}, cancel).await;
        if result.is_err() || matches!(response.stop_reason, StopReason::Error | StopReason::Aborted) {
            return false;
        }
        let usage = response.usage;
        let model = &sent.model;
        if let Err(err) =
            self.state().session.append_usage(UsageKind::CacheWarm, &model.provider, model.local_id(), usage)
        {
            eprintln!("warning: failed to save session: {err:#}");
        }
        self.emit(AgentEvent::CacheWarm { usage });
        true
    }

    /// Execute the tool calls of `assistant` in order. Consecutive read-only calls run
    /// concurrently; every other call runs alone, so a command that depends on an earlier write or
    /// edit in the same response sees its result. Results are returned in call order.
    async fn execute_tools(&self, assistant: &AssistantMessage, cancel: &CancellationToken) -> Vec<Message> {
        let calls: Vec<PendingCall> = assistant
            .tool_calls()
            .map(|call| PendingCall {
                tool: self.inner.setup.tools.iter().find(|t| t.name() == call.name).cloned(),
                call,
            })
            .collect();
        let ctx = Arc::new(ToolContext {
            cwd: self.inner.setup.cwd.clone(),
            cancel: cancel.clone(),
            shell: self.inner.shell.clone(),
            max_image_bytes: self.max_image_bytes(),
        });
        let truncated = assistant.stop_reason == StopReason::Length;

        let mut results = Vec::with_capacity(calls.len());
        let mut start = 0;
        while start < calls.len() {
            let end = if calls[start].concurrent() {
                start + calls[start..].iter().take_while(|call| call.concurrent()).count()
            } else {
                start + 1
            };
            let batch = &calls[start..end];
            for call in batch {
                self.emit(AgentEvent::ToolExecutionStart {
                    tool_call_id: call.call.id.to_string(),
                    tool_name: call.call.name.to_string(),
                    args: call.call.arguments.clone(),
                });
            }
            let mut running: FuturesUnordered<_> = batch
                .iter()
                .enumerate()
                .map(|(index, call)| {
                    let ctx = ctx.clone();
                    let events = self.inner.events.clone();
                    async move {
                        let started = Instant::now();
                        let output = call.execute(&ctx, events, truncated).await;
                        (index, output, started.elapsed())
                    }
                })
                .collect();
            let mut batch_results: Vec<Option<Message>> = vec![None; batch.len()];
            while let Some((index, output, elapsed)) = running.next().await {
                let call = &batch[index];
                self.emit(AgentEvent::ToolExecutionEnd {
                    tool_call_id: call.call.id.to_string(),
                    tool_name: call.call.name.to_string(),
                    result: output.clone(),
                    is_error: output.is_error,
                    duration_ms: elapsed.as_millis() as u64,
                });
                batch_results[index] = Some(Message::ToolResult(ToolResultMessage {
                    tool_call_id: call.call.id.to_string(),
                    tool_name: call.call.name.to_string(),
                    content: output.content,
                    is_error: output.is_error,
                    details: output.details,
                    timestamp: now_ms(),
                    duration_ms: Some(elapsed.as_millis() as u64),
                }));
            }
            results.extend(batch_results.into_iter().flatten());
            start = end;
        }
        results
    }

    // --- Compaction ---------------------------------------------------------------------------

    async fn compact_if_needed(&self, cancel: &CancellationToken) {
        let (enabled, tokens, threshold) = {
            let state = self.state();
            (state.auto_compaction, compaction::estimate_context_tokens(&state.messages), self.threshold(&state))
        };
        if enabled && tokens > threshold {
            // Failures are reported through events; the run continues with the full context.
            let _ = self.compact_inner(CompactionReason::Threshold, None, cancel).await;
        }
    }

    /// Manually compact the conversation (`/compact`) on a background task. Fails at once when
    /// the agent is busy; once started, progress and failures are also reported through
    /// compaction events.
    pub fn compact(&self, instructions: Option<String>) -> Result<JoinHandle<Result<CompactionResult>>> {
        let cancel = {
            let mut state = self.state();
            Self::require_idle(&state)?;
            self.begin(&mut state, Busy::Compacting)
        };
        let agent = self.clone();
        Ok(tokio::spawn(async move {
            let result = agent.compact_inner(CompactionReason::Manual, instructions.as_deref(), &cancel).await;
            agent.finish_busy();
            agent.start_queued_if_idle();
            result
        }))
    }

    async fn compact_inner(
        &self,
        reason: CompactionReason,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<CompactionResult> {
        self.emit(AgentEvent::CompactionStart { reason });
        let result = self.do_compact(instructions, cancel).await;
        match &result {
            Ok(result) => self.emit(AgentEvent::CompactionEnd { reason, result: Some(result.clone()), error: None }),
            Err(err) => self.emit(AgentEvent::CompactionEnd { reason, result: None, error: Some(format!("{err:#}")) }),
        }
        result
    }

    async fn do_compact(&self, instructions: Option<&str>, cancel: &CancellationToken) -> Result<CompactionResult> {
        let settings = &self.inner.setup.settings.compaction;
        let (model, thinking, retention, max_request_bytes, plan) = {
            let state = self.state();
            let items = state.session.context();
            let previous_details = state.session.entries().iter().rev().find_map(|e| match e {
                Entry::Compaction { details, .. } => Some(details.clone()),
                _ => None,
            });
            let plan = compaction::plan(&items, settings.keep_recent_tokens, previous_details.flatten().as_ref());
            let limit = Self::request_limit(&state, &state.model);
            (state.model.clone(), state.thinking, state.cache_retention, limit, plan)
        };
        let plan = plan.ok_or_else(|| {
            anyhow!(
                "nothing to compact: the conversation fits within the {} most recent tokens that compaction keeps \
                 (compaction.keepRecentTokens)",
                settings.keep_recent_tokens
            )
        })?;
        let conversation = self.request(&model, thinking, &plan.messages, retention, max_request_bytes);
        let result = compaction::summarize(&self.inner.client, conversation, &plan, instructions, cancel)
            .await
            .map_err(|err| anyhow!(err.message))?;

        let mut state = self.state();
        let id = new_entry_id();
        state.session.append(Entry::Compaction {
            first_kept_entry_id: result.first_kept_entry_id.clone().unwrap_or_else(|| id.clone()),
            id,
            timestamp: iso_now(),
            summary: result.summary.clone(),
            tokens_before: result.tokens_before,
            details: Some(result.details.clone()),
            usage: Some(result.usage),
        })?;
        state.messages = state.session.messages();
        Ok(result)
    }

    // --- User shell commands ------------------------------------------------------------------

    /// Run a `!command` (or `!!command` with `exclude_from_context`) and record its output.
    pub async fn run_bash(
        &self,
        command: &str,
        exclude_from_context: bool,
        on_update: impl Fn(&str),
    ) -> Result<BashExecutionMessage> {
        let cancel = {
            let mut state = self.state();
            Self::require_idle(&state)?;
            self.begin(&mut state, Busy::Bash)
        };
        let result = crate::tools::run_shell_command(
            &self.inner.shell,
            command,
            &self.inner.setup.cwd,
            None,
            &cancel,
            |snapshot| on_update(&snapshot.content),
        )
        .await;
        let message = result.map(|result| BashExecutionMessage {
            command: command.to_string(),
            output: result.output,
            exit_code: result.exit_code,
            cancelled: result.cancelled,
            truncated: result.truncation.truncated,
            full_output_path: result.full_output_path.map(|p| p.display().to_string()),
            exclude_from_context,
            timestamp: now_ms(),
        });
        // Record the output before going idle so a prompt sent right after it sees the output.
        if let Ok(message) = &message {
            self.append_message(Message::BashExecution(message.clone()));
        }
        self.finish_busy();
        self.start_queued_if_idle();
        message
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "status", content = "mode")]
pub enum PromptDisposition {
    Started,
    Queued(QueueMode),
}

/// A tool call from an assistant message, resolved to its tool.
struct PendingCall<'a> {
    call: ToolCallRef<'a>,
    tool: Option<Arc<dyn Tool>>,
}

impl PendingCall<'_> {
    /// Whether this call may run alongside others. Calls that cannot run (invalid arguments,
    /// unknown tool) have no side effects.
    fn concurrent(&self) -> bool {
        self.call.invalid_arguments.is_some() || self.tool.as_ref().is_none_or(|tool| tool.read_only())
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        events: mpsc::UnboundedSender<AgentEvent>,
        truncated: bool,
    ) -> ToolOutput {
        if let Some(raw) = self.call.invalid_arguments {
            let note =
                if truncated { " The response hit the output token limit before the call was complete." } else { "" };
            return ToolOutput::error(format!(
                "{{\"INVALID_JSON\": {}}}\nThe tool arguments were not valid JSON, so the tool did not run.{note}",
                Value::String(raw.to_string())
            ));
        }
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error("Operation aborted");
        }
        let Some(tool) = &self.tool else {
            return ToolOutput::error(format!("Tool {} not found", self.call.name));
        };
        let update: UpdateFn = {
            let (id, name) = (self.call.id.to_string(), self.call.name.to_string());
            Arc::new(move |partial: ToolOutput| {
                let _ = events.send(AgentEvent::ToolExecutionUpdate {
                    tool_call_id: id.clone(),
                    tool_name: name.clone(),
                    partial_result: partial,
                });
            })
        };
        match tool.execute(ctx, self.call.arguments.clone(), update).await {
            Ok(output) => output,
            Err(err) => ToolOutput::error(format!("{err:#}")),
        }
    }
}

/// Build user message content from text and images.
pub fn user_content(text: &str, images: Vec<ContentBlock>) -> Vec<ContentBlock> {
    let mut content = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() {
        content.push(ContentBlock::text(text));
    }
    content.extend(images);
    content
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Api, AuthHeader, ConfigValue, Reasoning, builtin_anthropic_models};
    use crate::testing::{MockResponse, MockServer};
    use serde_json::json;

    fn model(url: &str, api: Api) -> Model {
        let mut model = builtin_anthropic_models().into_iter().find(|m| m.id == "claude-opus-5-5").unwrap();
        model.base_url = url.to_string();
        model.api_key = Some(ConfigValue::Literal("test-key".into()));
        if api == Api::OpenAiCompletions {
            model.provider = "litellm".into();
            model.api = api;
            model.reasoning = Reasoning::Effort;
            model.thinking_levels = vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High];
        }
        model
    }

    fn agent(model: Model, cwd: &Path) -> (Agent, mpsc::UnboundedReceiver<AgentEvent>) {
        let tools = crate::tools::select_tools(&["bash".into(), "read".into()]).unwrap();
        agent_with_tools(model, cwd, tools)
    }

    fn agent_with_tools(
        model: Model,
        cwd: &Path,
        tools: Vec<Arc<dyn Tool>>,
    ) -> (Agent, mpsc::UnboundedReceiver<AgentEvent>) {
        let mut settings = Settings::default();
        settings.retry.base_delay_ms = 10;
        let setup = AgentSetup {
            cwd: cwd.to_path_buf(),
            settings,
            tools,
            system_prompt: "test system prompt".into(),
            context_files: Vec::new(),
            skills: Vec::new(),
            skill_warnings: Vec::new(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let session = SessionStore::create(cwd, false);
        let registry = ModelRegistry::from_models(vec![model.clone()]);
        (Agent::new(setup, registry, model, ThinkingLevel::High, session, tx).unwrap(), rx)
    }

    fn anthropic_tool_call(id: &str, command: &str) -> MockResponse {
        anthropic_tool_calls(&[(id, "bash", json!({"command": command}))])
    }

    /// One assistant response containing several tool calls of `(id, tool, arguments)`.
    fn anthropic_tool_calls(calls: &[(&str, &str, Value)]) -> MockResponse {
        let mut events =
            vec![json!({"type": "message_start", "message": {"usage": {"input_tokens": 100, "output_tokens": 1}}})];
        for (index, (id, name, args)) in calls.iter().enumerate() {
            events.extend([
                json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
                json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": args.to_string()}}),
                json!({"type": "content_block_stop", "index": index}),
            ]);
        }
        events.extend([
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
            json!({"type": "message_stop"}),
        ]);
        MockResponse::anthropic(&events)
    }

    fn anthropic_text(text: &str) -> MockResponse {
        MockResponse::anthropic(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 150, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ])
    }

    fn roles(messages: &[Message]) -> Vec<&'static str> {
        messages
            .iter()
            .map(|m| match m {
                Message::User(_) => "user",
                Message::Assistant(_) => "assistant",
                Message::ToolResult(_) => "toolResult",
                Message::BashExecution(_) => "bash",
                Message::CompactionSummary(_) => "summary",
            })
            .collect()
    }

    /// Stands in for a long-running command: finishes once `done` holds.
    struct WaitTool {
        done: Box<dyn Fn() -> bool + Send + Sync>,
    }

    #[async_trait::async_trait]
    impl Tool for WaitTool {
        fn name(&self) -> &'static str {
            "wait"
        }
        fn description(&self) -> String {
            "Wait".into()
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn snippet(&self) -> &'static str {
            "Wait"
        }
        async fn execute(&self, _: &ToolContext, _: Value, _: UpdateFn) -> anyhow::Result<ToolOutput> {
            while !(self.done)() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(ToolOutput::text("waited"))
        }
    }

    #[test]
    fn replacing_the_registry_updates_the_current_models_connection() {
        let dir = tempfile::tempdir().unwrap();
        let current = model("http://unused", Api::AnthropicMessages);
        let (agent, _rx) = agent(current.clone(), dir.path());
        assert!(agent.model().api_key.is_some());

        let logged_out = Model { api_key: None, ..current.clone() };
        agent.set_registry(ModelRegistry::from_models(vec![logged_out]));
        assert_eq!(agent.model().api_key, None);

        // The current model is no longer configured, but its provider is, at a new server.
        let key = Some(ConfigValue::Literal("new-key".into()));
        let sibling = Model {
            id: "sibling".into(),
            base_url: "http://new".into(),
            auth_header: AuthHeader::Bearer,
            api_key: key.clone(),
            ..current.clone()
        };
        assert_ne!(current.auth_header, sibling.auth_header);
        agent.set_registry(ModelRegistry::from_models(vec![sibling]));
        let model = agent.model();
        assert_eq!((model.id, model.api_key), (current.id, key));
        assert_eq!((model.base_url.as_str(), model.auth_header), ("http://new", AuthHeader::Bearer));

        // Neither is configured.
        agent.set_registry(ModelRegistry::from_models(Vec::new()));
        assert_eq!(agent.model().api_key, None);
    }

    #[test]
    fn notices_an_expired_cache_of_the_current_model() {
        let dir = tempfile::tempdir().unwrap();
        let model = model("http://unused", Api::AnthropicMessages);
        let (agent, _events) = agent(model.clone(), dir.path());
        let reply = |minutes_ago: i64, model_id: &str| {
            let mut reply = provider::new_assistant_message(&model, ThinkingLevel::High);
            reply.model = model_id.to_string();
            reply.usage = Usage { cache_read: 400_000, output: 1_000, ..Default::default() };
            reply.timestamp = now_ms() - minutes_ago * 60_000;
            Message::Assistant(reply)
        };
        assert_eq!(agent.stale_cache(), None);

        agent.state().messages.push(reply(30, &model.id));
        assert_eq!(agent.stale_cache(), None);
        agent.state().messages.push(reply(70, &model.id));
        let stale = agent.stale_cache().unwrap();
        assert_eq!(stale.tokens, 401_000);
        assert_eq!(stale.idle.as_secs() / 60, 70);
        // A context last sent to another model has no cache entry for this one to lose.
        agent.state().messages.push(reply(70, "claude-sonnet-5-5"));
        assert_eq!(agent.stale_cache(), None);
        // Five-minute entries expire sooner.
        agent.set_cache_retention(CacheRetention::Short);
        agent.state().messages.push(reply(12, &model.id));
        assert_eq!(agent.stale_cache().unwrap().idle.as_secs() / 60, 12);
    }

    #[tokio::test]
    async fn requests_use_the_current_cache_retention() {
        let server = MockServer::start(vec![anthropic_text("one"), anthropic_text("two")]).await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("first")], None).unwrap();
        agent.wait_idle().await;
        agent.set_cache_retention(CacheRetention::Short);
        agent.prompt(vec![ContentBlock::text("second")], None).unwrap();
        agent.wait_idle().await;

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[0]["system"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
        assert_eq!(requests[1]["system"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(requests[1]["messages"][2]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    }

    #[test]
    fn compaction_clears_the_stale_cache_warning() {
        let dir = tempfile::tempdir().unwrap();
        let model = model("http://unused", Api::AnthropicMessages);
        let (agent, _events) = agent(model.clone(), dir.path());
        let hour = 60 * 60 * 1000;
        let now = now_ms();
        let user = |timestamp| {
            Message::User(UserMessage {
                content: vec![ContentBlock::Text { text: "hi".into() }],
                pastes: Vec::new(),
                timestamp,
            })
        };
        let assistant = |timestamp, cache_read| {
            Message::Assistant(AssistantMessage {
                content: vec![ContentBlock::Text { text: "hello".into() }],
                api: model.api,
                provider: model.provider.clone(),
                model: model.id.clone(),
                usage: Usage { cache_read, ..Default::default() },
                stop_reason: StopReason::Stop,
                error_message: None,
                thinking_level: None,
                timestamp,
                duration_ms: None,
            })
        };
        let record = |message: Message| {
            let mut state = agent.state();
            let id = state.session.append_message(message).unwrap();
            state.messages = state.session.messages();
            id
        };

        let first_kept = record(user(now - 5 * hour));
        record(assistant(now - 4 * hour, 400_000));
        assert!(agent.stale_cache().is_some());

        // The compaction keeps the last exchange, whose usage describes the history before it.
        {
            let mut state = agent.state();
            let id = new_entry_id();
            state
                .session
                .append(Entry::Compaction {
                    id,
                    timestamp: crate::time::rfc3339_ms(now - 3 * hour),
                    summary: "S".into(),
                    first_kept_entry_id: first_kept,
                    tokens_before: 400_000,
                    details: None,
                    usage: None,
                })
                .unwrap();
            state.messages = state.session.messages();
            assert_eq!(roles(&state.messages), ["summary", "user", "assistant"]);
        }
        assert_eq!(agent.stale_cache(), None);

        // A request after the compaction cached the compacted context again, even one sent in the
        // same millisecond as the compaction was recorded (auto-compaction before a request).
        record(user(now - 3 * hour));
        record(assistant(now - 3 * hour, 300_000));
        assert!(agent.stale_cache().is_some_and(|stale| stale.tokens == 300_000));
    }

    #[tokio::test]
    async fn keeps_the_prompt_cache_warm_while_a_tool_runs() {
        // The request before the tool call wrote a 100k-token cache entry: worth keeping.
        let tool_call = MockResponse::anthropic(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "cache_creation_input_tokens": 100_000, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "wait", "input": {}}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ]);
        let refresh = MockResponse::anthropic(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 0, "cache_read_input_tokens": 100_010, "output_tokens": 1}}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 1}}),
            json!({"type": "message_stop"}),
        ]);
        let server = MockServer::start(vec![tool_call, refresh, anthropic_text("done")]).await;
        let dir = tempfile::tempdir().unwrap();
        let agent_slot: Arc<std::sync::OnceLock<Agent>> = Arc::default();
        let slot = agent_slot.clone();
        // The tool runs until the refresh has been recorded.
        let tool =
            WaitTool { done: Box::new(move || slot.get().is_some_and(|agent| agent.stats().tokens.cache_read > 0)) };
        let (agent, mut events) =
            agent_with_tools(model(&server.url, Api::AnthropicMessages), dir.path(), vec![Arc::new(tool)]);
        agent.state().cache_timing =
            Some(prompt_cache::Timing { ttl: Duration::from_secs(5), delay: Duration::from_millis(200) });
        agent_slot.set(agent.clone()).ok();

        agent.prompt(vec![ContentBlock::text("wait")], None).unwrap();
        // Without a refresh, the tool would wait forever.
        tokio::time::timeout(Duration::from_secs(10), agent.wait_idle()).await.expect("the cache was not refreshed");

        assert_eq!(agent.last_assistant_text().as_deref(), Some("done"));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        // The refresh repeats the request before the tool call, asking for a single token.
        assert_eq!(requests[1]["max_tokens"], json!(1));
        assert_eq!(requests[1]["messages"], requests[0]["messages"]);
        assert_eq!(requests[1]["system"], requests[0]["system"]);
        assert_eq!(requests[2]["messages"][2]["content"][0]["tool_use_id"], json!("toolu_1"));
        // Its cost counts toward the session.
        assert_eq!(agent.stats().tokens.cache_read, 100_010);
        let mut kinds = Vec::new();
        while let Ok(event) = events.try_recv() {
            kinds.push(serde_json::to_value(&event).unwrap()["type"].as_str().unwrap().to_string());
        }
        assert_eq!(kinds.iter().filter(|kind| *kind == "cache_warm").count(), 1);
    }

    #[tokio::test]
    async fn runs_tool_loop_against_anthropic_api() {
        let server = MockServer::start(vec![anthropic_tool_call("toolu_1", "echo hi"), anthropic_text("done")]).await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, mut events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("say hi")], None).unwrap();
        agent.wait_idle().await;

        let messages = agent.messages();
        assert_eq!(roles(&messages), ["user", "assistant", "toolResult", "assistant"]);
        let Message::ToolResult(result) = &messages[2] else { unreachable!() };
        assert_eq!(crate::message::content_text(&result.content), "hi");
        assert_eq!(agent.last_assistant_text().as_deref(), Some("done"));

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[0]["system"][0]["text"], json!("test system prompt"));
        assert_eq!(requests[0]["tools"][1]["name"], json!("bash"));
        assert_eq!(requests[1]["messages"][2]["content"][0]["tool_use_id"], json!("toolu_1"));
        assert_eq!(requests[1]["messages"][2]["content"][0]["content"][0]["text"], json!("hi"));

        let mut kinds = Vec::new();
        while let Ok(event) = events.try_recv() {
            kinds.push(serde_json::to_value(&event).unwrap()["type"].as_str().unwrap().to_string());
        }
        assert_eq!(kinds.first().map(String::as_str), Some("agent_start"));
        assert_eq!(kinds.last().map(String::as_str), Some("agent_end"));
        assert!(kinds.iter().any(|k| k == "tool_execution_end"));
    }

    #[tokio::test]
    async fn runs_tool_loop_against_openai_completions() {
        let chunk =
            |delta: Value, finish: Option<&str>| json!({"choices": [{"delta": delta, "finish_reason": finish}]});
        let server = MockServer::start(vec![
            MockResponse::sse(&[
                chunk(json!({"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "bash", "arguments": "{\"command\":"}}]}), None),
                chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"echo hi\"}"}}]}), Some("tool_calls")),
                json!({"choices": [], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}),
                json!("[DONE]"),
            ]),
            MockResponse::sse(&[chunk(json!({"content": "all good"}), Some("stop"))]),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::OpenAiCompletions), dir.path());
        agent.prompt(vec![ContentBlock::text("go")], None).unwrap();
        agent.wait_idle().await;

        assert_eq!(roles(&agent.messages()), ["user", "assistant", "toolResult", "assistant"]);
        assert_eq!(agent.last_assistant_text().as_deref(), Some("all good"));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[0]["reasoning_effort"], json!("high"));
        let messages = &requests[1]["messages"];
        assert_eq!(messages[3]["role"], json!("tool"));
        assert_eq!(messages[3]["content"][0]["text"], json!("hi"));
        // The tool result ends the conversation so far, and the prompt ended the previous request.
        let marker = json!({"type": "ephemeral", "ttl": "1h"});
        assert_eq!(messages[3]["content"][0]["cache_control"], marker);
        assert_eq!(messages[1]["content"][0]["cache_control"], marker);
    }

    #[tokio::test]
    async fn mutating_tool_calls_run_in_order() {
        // The read must observe the file the slower bash call writes before it.
        let server = MockServer::start(vec![
            anthropic_tool_calls(&[
                ("t1", "bash", json!({"command": "sleep 0.3 && printf written > out.txt"})),
                ("t2", "read", json!({"path": "out.txt"})),
                ("t3", "ls", json!({})),
            ]),
            anthropic_text("done"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, mut events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("go")], None).unwrap();
        agent.wait_idle().await;

        let messages = agent.messages();
        let Message::ToolResult(read) = &messages[3] else { panic!("expected the read result") };
        assert_eq!(crate::message::content_text(&read.content), "written");

        let mut order = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => order.push(format!("start {tool_call_id}")),
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => order.push(format!("end {tool_call_id}")),
                _ => {}
            }
        }
        assert_eq!(&order[..3], ["start t1", "end t1", "start t2"]);
        assert_eq!(order[3], "start t3", "read-only calls start together");
    }

    #[test]
    fn auto_compact_window_is_per_model_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let mut small = model("http://unused", Api::AnthropicMessages);
        small.context_window = 200_000;
        let (agent, _events) = agent(small.clone(), dir.path());
        let reserve = agent.setup().settings.compaction.reserve_tokens;
        assert_eq!(agent.snapshot().compaction_threshold, 200_000 - reserve);

        agent.set_auto_compact_window(Some(150_000));
        assert_eq!(agent.snapshot().compaction_threshold, 150_000);
        agent.set_auto_compact_window(Some(500_000));
        assert_eq!(agent.snapshot().auto_compact_window, Some(500_000));
        assert_eq!(agent.snapshot().compaction_threshold, 200_000 - reserve);

        // The window belongs to the model it was set for.
        let other = Model { id: "other".into(), ..small };
        agent.set_model(other).unwrap();
        assert_eq!(agent.snapshot().auto_compact_window, None);
        agent.set_auto_compact_window(None);
        assert_eq!(agent.snapshot().compaction_threshold, 200_000 - reserve);
    }

    #[tokio::test]
    async fn retries_transient_errors() {
        let overloaded = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let server = MockServer::start(vec![MockResponse::error(529, overloaded), anthropic_text("recovered")]).await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, mut events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("hello")], None).unwrap();
        agent.wait_idle().await;
        assert_eq!(agent.last_assistant_text().as_deref(), Some("recovered"));
        let mut retried = false;
        while let Ok(event) = events.try_recv() {
            retried |= matches!(event, AgentEvent::AutoRetryStart { attempt: 1, .. });
        }
        assert!(retried);
    }

    #[tokio::test]
    async fn requests_too_large_for_the_provider_omit_older_images() {
        // About 1.4MB of PNG, sent as about 1.9MB of base64.
        let dir = tempfile::tempdir().unwrap();
        save_noise(&dir.path().join("noise.png"), 700, 7);
        let server = MockServer::start(vec![
            anthropic_tool_calls(&[("t1", "read", json!({"path": "noise.png"}))]),
            MockResponse::error(413, crate::testing::NGINX_413),
            anthropic_text("it was omitted"),
            anthropic_tool_calls(&[("t2", "read", json!({"path": "noise.png"}))]),
            anthropic_text("saw it"),
        ])
        .await;
        let (agent, mut events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("look")], None).unwrap();
        agent.wait_idle().await;
        assert_eq!(agent.last_assistant_text().as_deref(), Some("it was omitted"));
        agent.prompt(vec![ContentBlock::text("look again")], None).unwrap();
        agent.wait_idle().await;
        assert_eq!(agent.last_assistant_text().as_deref(), Some("saw it"));

        let requests = server.requests.lock().unwrap();
        let size = |index: usize| requests[index].to_string().len();
        let images = |index: usize| requests[index].to_string().matches(r#""type":"image""#).count();
        assert_eq!(images(1), 1);
        let limit = size(1) / 4 * 3;
        let mut retry = None;
        while let Ok(event) = events.try_recv() {
            if let AgentEvent::RequestSizeRetry { limit_bytes, error_message } = event {
                retry = Some((limit_bytes, error_message));
            }
        }
        let (limit_bytes, error_message) = retry.expect("no request_size_retry event");
        assert!(limit_bytes.abs_diff(limit) < 100, "{limit_bytes} vs {limit}");
        assert!(error_message.starts_with("HTTP 413: Request Entity Too Large (the request was "), "{error_message}");
        assert!(error_message.ends_with(" with 1 image)"), "{error_message}");
        // The retry leaves the image out and says how to see it again.
        assert_eq!(images(2), 0);
        assert!(requests[2].to_string().contains("Read the file again to see it scaled to fit."));
        // The image read again is sized to fit beside the rest, and the old one stays out.
        assert_eq!(images(4), 1);
        assert!(size(4) < limit_bytes, "{} >= {limit_bytes}", size(4));
        assert!(requests[4].to_string().contains("to fit the provider's request size limit"));
        // The session keeps the image as read.
        let Message::ToolResult(first_read) = &agent.messages()[2] else { panic!("expected the first read") };
        assert!(matches!(first_read.content[1], ContentBlock::Image { .. }));
    }

    /// Save a `size`-pixel square PNG of noise, which does not compress.
    fn save_noise(path: &Path, size: u32, mut seed: u32) {
        let noise = image::RgbImage::from_fn(size, size, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8])
        });
        noise.save(path).unwrap();
    }

    #[tokio::test]
    async fn sessions_settle_under_a_proxy_size_limit() {
        // Twelve images of about 210KB of base64 each, read at once behind a 300KB limit: eight
        // times over, which takes several retries to learn.
        const LIMIT: usize = 300_000;
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..12).map(|index| format!("{index}.png")).collect();
        for (seed, name) in names.iter().enumerate() {
            save_noise(&dir.path().join(name), 230, seed as u32 + 1);
        }
        let reads: Vec<(&str, &str, Value)> =
            names.iter().map(|name| (name.as_str(), "read", json!({"path": name}))).collect();
        let server = MockServer::start_with_limit(
            vec![
                anthropic_tool_calls(&reads),
                anthropic_text("described"),
                anthropic_tool_calls(&[("again", "read", json!({"path": "11.png"}))]),
                anthropic_text("saw it"),
            ],
            Some(LIMIT),
        )
        .await;
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("look")], None).unwrap();
        agent.wait_idle().await;
        assert_eq!(agent.last_assistant_text().as_deref(), Some("described"));
        agent.prompt(vec![ContentBlock::text("look at the last one again")], None).unwrap();
        agent.wait_idle().await;
        assert_eq!(agent.last_assistant_text().as_deref(), Some("saw it"));

        let requests = server.requests.lock().unwrap();
        let rejected = requests.iter().filter(|request| request.to_string().len() > LIMIT).count();
        assert!((5..=12).contains(&rejected), "{rejected} requests rejected");
        // The image read again made it into the last request.
        let last = requests.last().unwrap().to_string();
        assert!(last.len() <= LIMIT);
        assert_eq!(last.matches(r#""type":"image""#).count(), 1);
    }

    #[tokio::test]
    async fn requests_too_large_without_images_compact() {
        let too_large = r#"{"type":"error","error":{"type":"request_too_large","message":"Request too large"}}"#;
        let big = "head -c 46000 /dev/zero | tr '\\0' x";
        let server = MockServer::start(vec![
            anthropic_tool_call("t1", big),
            anthropic_text("first"),
            MockResponse::error(413, too_large),
            anthropic_text("## Goal\nCompacted"),
            anthropic_text("second"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        for text in ["one".to_string(), "b".repeat(100_000)] {
            agent.prompt(vec![ContentBlock::text(text)], None).unwrap();
            agent.wait_idle().await;
        }
        assert_eq!(agent.last_assistant_text().as_deref(), Some("second"));
        assert_eq!(roles(&agent.messages()), ["summary", "user", "assistant", "assistant"]);
    }

    #[tokio::test]
    async fn fatal_errors_end_the_run() {
        let server = MockServer::start(vec![MockResponse::error(
            401,
            r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("hello")], None).unwrap();
        agent.wait_idle().await;
        let Some(Message::Assistant(last)) = agent.messages().pop() else { panic!("expected assistant message") };
        assert_eq!(last.stop_reason, StopReason::Error);
        assert!(last.error_message.unwrap().contains("authentication_error"));
    }

    #[tokio::test]
    async fn follow_ups_run_after_the_current_task() {
        let server = MockServer::start(vec![
            anthropic_tool_call("t1", "sleep 0.3"),
            anthropic_text("first"),
            anthropic_text("second"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        agent.prompt(vec![ContentBlock::text("one")], None).unwrap();
        let disposition = agent.prompt(vec![ContentBlock::text("two")], Some(QueueMode::FollowUp)).unwrap();
        assert_eq!(disposition, PromptDisposition::Queued(QueueMode::FollowUp));
        agent.wait_idle().await;
        assert_eq!(roles(&agent.messages()), ["user", "assistant", "toolResult", "assistant", "user", "assistant"]);
        assert_eq!(agent.last_assistant_text().as_deref(), Some("second"));
    }

    #[tokio::test]
    async fn compaction_repeats_the_conversation_request_cut_short() {
        // Each command prints ~11k tokens, so the 20k tokens kept start inside the second turn.
        let big = "head -c 46000 /dev/zero | tr '\\0' x";
        let server = MockServer::start(vec![
            anthropic_text("earlier answer"),
            anthropic_thinking_tool_call("t1", big),
            anthropic_thinking_tool_call("t2", big),
            anthropic_text("built"),
            anthropic_text("## Goal\nBuild it"),
            anthropic_text("next answer"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        for text in ["earlier question", "build it"] {
            agent.prompt(vec![ContentBlock::text(text)], None).unwrap();
            agent.wait_idle().await;
        }
        let result = agent.compact(None).unwrap().await.unwrap().unwrap();
        assert!(result.summary.starts_with("## Goal\nBuild it"));
        // The kept region starts at the second tool call, inside the "build it" turn.
        assert_eq!(roles(&agent.messages()), ["summary", "assistant", "toolResult", "assistant"]);
        agent.prompt(vec![ContentBlock::text("next")], None).unwrap();
        agent.wait_idle().await;

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        // The summary request is the request that returned the second tool call, with the
        // summary prompt after the tool result: same settings, same messages, same thinking.
        let (summary, cut) = (without_cache_control(&requests[4]), without_cache_control(&requests[2]));
        for key in ["system", "tools", "thinking", "output_config"] {
            assert_eq!(summary[key], cut[key], "{key}");
        }
        let mut expected = cut["messages"].clone();
        let last = expected.as_array_mut().unwrap().last_mut().unwrap();
        last["content"].as_array_mut().unwrap().push(json!({"type": "text", "text": final_prompt(&requests[4])}));
        assert_eq!(summary["messages"], expected);
        assert_eq!(summary["messages"][3]["content"][0]["type"], "thinking");
        assert!(final_prompt(&requests[4]).contains("## Current Turn"));
        assert!(final_prompt(&requests[4]).contains("respond with text only"));
        // Afterwards the kept tool call goes out without the thinking produced before the summary.
        assert!(!requests[5]["messages"].to_string().contains(r#""type":"thinking""#));
    }

    #[tokio::test]
    async fn compaction_condenses_tool_output_when_the_summary_request_overflows() {
        let big = "head -c 46000 /dev/zero | tr '\\0' x";
        let too_long = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#;
        let server = MockServer::start(vec![
            anthropic_thinking_tool_call("t1", big),
            anthropic_text("done"),
            anthropic_text("second answer"),
            MockResponse::error(400, too_long),
            anthropic_text("## Goal\nCondensed"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        for text in ["run it".to_string(), "b".repeat(100_000)] {
            agent.prompt(vec![ContentBlock::text(text)], None).unwrap();
            agent.wait_idle().await;
        }
        let result = agent.compact(None).unwrap().await.unwrap().unwrap();
        assert!(result.summary.starts_with("## Goal\nCondensed"));

        let requests = server.requests.lock().unwrap();
        let (full, condensed) = (requests[3]["messages"].to_string(), requests[4]["messages"].to_string());
        assert!(full.contains(r#""type":"thinking""#) && full.len() > 46_000);
        assert!(!condensed.contains(r#""type":"thinking""#) && condensed.len() < 10_000);
        assert!(condensed.contains("more characters truncated"));
    }

    /// An assistant response with a signed thinking block and a bash tool call.
    fn anthropic_thinking_tool_call(id: &str, command: &str) -> MockResponse {
        MockResponse::anthropic(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 100, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "plan"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": id, "name": "bash", "input": {}}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": json!({"command": command}).to_string()}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
            json!({"type": "message_stop"}),
        ])
    }

    /// `request` without its cache breakpoints, which move between requests.
    fn without_cache_control(request: &Value) -> Value {
        match request {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(k, _)| *k != "cache_control")
                    .map(|(k, v)| (k.clone(), without_cache_control(v)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(without_cache_control).collect()),
            other => other.clone(),
        }
    }

    #[tokio::test]
    async fn compaction_fails_when_the_summarizer_calls_a_tool() {
        let server = MockServer::start(vec![
            anthropic_text("first answer"),
            anthropic_text("second answer"),
            anthropic_tool_call("t1", "ls"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        for text in ["a", "b"] {
            agent.prompt(vec![ContentBlock::text(text.repeat(100_000))], None).unwrap();
            agent.wait_idle().await;
        }
        let error = agent.compact(None).unwrap().await.unwrap().unwrap_err();
        assert!(error.to_string().contains("called a tool"), "{error}");
        assert_eq!(roles(&agent.messages()), ["user", "assistant", "user", "assistant"]);
    }

    /// The text of the last block of a request's last message.
    fn final_prompt(request: &Value) -> &str {
        let content = request["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap();
        content.last().unwrap()["text"].as_str().unwrap()
    }

    #[tokio::test]
    async fn prompts_sent_during_a_command_run_after_it() {
        let server = MockServer::start(vec![anthropic_text("done")]).await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        let command = {
            let agent = agent.clone();
            tokio::spawn(async move { agent.run_bash("sleep 0.3", false, |_| {}).await })
        };
        while agent.busy() != Some(Busy::Bash) {
            tokio::task::yield_now().await;
        }
        // Compaction is refused at once rather than reported later.
        assert!(agent.compact(None).is_err());
        let disposition = agent.prompt(vec![ContentBlock::text("next")], None).unwrap();
        assert_eq!(disposition, PromptDisposition::Queued(QueueMode::FollowUp));
        command.await.unwrap().unwrap();
        agent.wait_idle().await;
        assert_eq!(roles(&agent.messages()), ["bash", "user", "assistant"]);
    }

    #[tokio::test]
    async fn new_sessions_stay_in_memory_when_the_current_one_does() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model("http://127.0.0.1:9", Api::AnthropicMessages), dir.path());
        assert_eq!(agent.session_path(), None);
        agent.new_session().unwrap();
        assert_eq!(agent.session_path(), None);
    }

    #[tokio::test]
    async fn manual_compaction_summarizes_history() {
        let summary = "## Goal\nTest compaction";
        let server = MockServer::start(vec![
            anthropic_text("first answer"),
            anthropic_text("second answer"),
            anthropic_text(summary),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) = agent(model(&server.url, Api::AnthropicMessages), dir.path());
        for text in ["a", "b"] {
            agent.prompt(vec![ContentBlock::text(text.repeat(100_000))], None).unwrap();
            agent.wait_idle().await;
        }
        let result = agent.compact(Some("focus on tests".into())).unwrap().await.unwrap().unwrap();
        assert!(result.summary.starts_with(summary));
        // The summary replaces the first exchange; the second is kept verbatim.
        assert_eq!(roles(&agent.messages()), ["summary", "user", "assistant"]);
        let requests = server.requests.lock().unwrap();
        let messages = requests[2]["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["content"][0]["text"], "first answer");
        assert!(!requests[2]["messages"].to_string().contains("second answer"));
        assert!(final_prompt(&requests[2]).contains("## Goal"));
        assert!(final_prompt(&requests[2]).contains("focus on tests"));
        // The summary reads the conversation's cache: the first exchange carries a breakpoint.
        assert!(messages[0]["content"][0]["cache_control"].is_object());
    }
}
