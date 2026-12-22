//! Interactive terminal UI.
//!
//! Output flows into the terminal's normal scrollback; only the bottom "live region" (streaming
//! text, running tools, status, editor, and footer) is redrawn. See [`terminal::Screen`].

mod editor;
mod file_index;
mod markdown;
mod prompt;
mod render;
mod select;
mod style;
mod table;
mod terminal;
mod text;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::agent::{Agent, AgentEvent, Busy, CompactionReason, QueueMode};
use crate::auth::auth_path;
use crate::config::{
    CacheRetention, Model, ModelRegistry, Settings, ThinkingLevel, has_credentials, models_path,
    parse_auto_compact_window,
};
use crate::message::{BashExecutionMessage, ContentBlock, Message, StopReason, UserMessage};
use crate::model_sync::SyncReport;
use crate::provider::{CredentialCheck, StreamDelta};
use editor::{Draft, Editor};
use markdown::MarkdownRenderer;
use prompt::{PromptAction, TextPrompt};
use render::{Line, ToolState};
use select::{Item, SelectAction, Selector};
use style::*;
use terminal::{Screen, TerminalGuard};
use text::{sanitize, truncate, visible_width, wrap_prefixed};

const COMMANDS: &[(&str, &str, bool)] = &[
    ("model", "Select a model (or /model <query>)", false),
    ("thinking", "Set the thinking level (or /thinking <level>)", false),
    ("new", "Start a new session", false),
    ("resume", "Resume a saved session", false),
    ("session", "Show session information", false),
    ("budget", "Show a provider's spend and remaining budget: /budget [provider]", false),
    ("name", "Name the session: /name <name>", true),
    ("compact", "Compact the context: /compact [focus]", false),
    ("autocompact", "Set when auto-compaction runs: /autocompact <size>|auto|off|on", false),
    ("cache", "Set how long the prompt cache lasts: /cache long|short", false),
    ("login", "Save a provider's base URL and API key: /login <provider>", true),
    ("logout", "Delete saved API keys: /logout [provider]", false),
    ("sync-models", "Add a provider's new server models to models.json: /sync-models <provider>", true),
    ("copy", "Copy the last response to the clipboard", false),
    ("hotkeys", "Show keyboard shortcuts", false),
    ("help", "Show commands", false),
    ("quit", "Exit viper", false),
];

const HOTKEYS: &[(&str, &str)] = &[
    ("Enter", "send (steers the agent while it works)"),
    ("Alt+Enter", "queue a follow-up while working, newline otherwise"),
    ("Shift+Enter, Ctrl+J, \\+Enter", "newline"),
    ("Esc", "interrupt the agent (queued messages return to the editor)"),
    ("Alt+Up", "move queued messages back into the editor"),
    ("Ctrl+C", "clear the editor; twice to exit"),
    ("Ctrl+D", "exit when the editor is empty"),
    ("Shift+Tab", "cycle thinking level"),
    ("Ctrl+L", "select model"),
    ("Ctrl+T", "show/hide thinking for new output"),
    ("Ctrl+O", "expand/collapse tool output for new output"),
    ("Ctrl+G", "edit the prompt in $VISUAL / $EDITOR"),
    ("Ctrl+V", "paste an image from the clipboard"),
    ("Ctrl+P", "expand a collapsed paste into editable text"),
    ("Tab", "complete commands and paths"),
    ("Up/Down", "move between lines; browse history at the edges"),
    ("!cmd / !!cmd", "run a shell command (!! keeps output out of context)"),
];

/// Messages from background tasks the app started.
enum AppMsg {
    BashUpdate(String),
    BashDone(Result<BashExecutionMessage>),
    LoginChecked(Box<CheckedLogin>),
    ModelsSynced { provider: String, trigger: SyncTrigger, result: Result<SyncReport> },
    Budget(String, Result<crate::budget::Budget>),
    FileIndex(Arc<file_index::FileIndex>),
    Update(crate::update::Outcome),
}

/// Why a model sync runs, which decides how much of its outcome is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncTrigger {
    /// `/sync-models` or a first `/login`: report progress and every outcome.
    Requested,
    /// Opening the model selector: report only added models, and failures only in passing.
    Background,
}

enum StreamKind {
    Text,
    Thinking,
}

struct StreamBlock {
    kind: StreamKind,
    partial: String,
    markdown: MarkdownRenderer,
    started: bool,
    had_content: bool,
}

struct RunningTool {
    id: String,
    name: String,
    args: Value,
    started: Instant,
    output: String,
}

/// What replaces the editor while open: a selector and the values its items stand for, in
/// display order, or the `/login` prompts.
enum Overlay {
    Model(Selector, Vec<Model>),
    Thinking(Selector, Vec<ThinkingLevel>),
    Session(Selector, Vec<PathBuf>),
    Login(Box<Login>),
}

/// `/login` in progress: the base URL step, then the API key step.
struct Login {
    provider: String,
    /// Connection settings to check the key with: an existing model of the provider, or a
    /// placeholder for a new provider.
    template: Model,
    /// The base URL before `/login`, so only a changed URL is written to models.json.
    previous_url: Option<String>,
    /// The entered base URL, once past the first step.
    base_url: Option<String>,
    prompt: TextPrompt,
}

/// A `/login` whose key has been checked, ready to save.
struct CheckedLogin {
    provider: String,
    base_url: String,
    /// The base URL to write to models.json, when it changed.
    save_url: Option<String>,
    key: String,
    check: CredentialCheck,
}

struct App {
    agent: Agent,
    guard: TerminalGuard,
    screen: Screen,
    editor: Editor,
    attachments: Vec<ContentBlock>,
    pending: Vec<String>,
    last_blank: bool,
    blocks: BTreeMap<usize, StreamBlock>,
    streaming_tool: Option<(String, usize)>,
    running_tools: Vec<RunningTool>,
    busy_since: Option<Instant>,
    /// Shown under the input while the prompt cache has expired and the next message would pay
    /// notably more to rewrite it (`refresh_stale_cache_hint`).
    stale_cache_hint: Option<String>,
    /// The project's files for `@` completion, and when building it last started.
    file_index: Option<Arc<file_index::FileIndex>>,
    file_index_started: Option<Instant>,
    /// Paths matching the `@` mention at the cursor, shown under the input.
    file_completion: Option<FileCompletion>,
    /// The mention (its offset and text) whose completions Esc hid.
    file_completion_dismissed: Option<(usize, String)>,
    status: Option<String>,
    bash_live: Option<(String, String)>,
    /// Previews of the queued steering and follow-up messages.
    queued: (Vec<String>, Vec<String>),
    overlay: Option<Overlay>,
    /// Logins whose key is being checked, each of which may still save it (`finish_login`).
    checking_logins: usize,
    /// Providers whose models were synced this session; opening the model selector syncs each
    /// of the others once.
    synced_providers: HashSet<String>,
    suggestion: usize,
    notice: Option<String>,
    spinner: usize,
    hide_thinking: bool,
    expanded: bool,
    tool_lines: usize,
    /// Footer text: the location on the left, the session's numbers on the right.
    footer: (String, String),
    git_branch: Option<String>,
    last_ctrl_c: Option<Instant>,
    app_tx: mpsc::UnboundedSender<AppMsg>,
    quit: bool,
}

fn history_path() -> PathBuf {
    crate::config::agent_dir().join("history.jsonl")
}

/// A prompt history line: plain text, or a draft with collapsed pastes.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum HistoryEntry {
    Text(String),
    Draft(Draft),
}

fn load_history() -> Vec<Draft> {
    let Ok(text) = std::fs::read_to_string(history_path()) else { return Vec::new() };
    let mut entries = parse_history(&text);
    let excess = entries.len().saturating_sub(1000);
    entries.drain(..excess);
    entries
}

/// Read history lines, skipping any that are malformed.
fn parse_history(text: &str) -> Vec<Draft> {
    text.lines()
        .filter_map(|line| match serde_json::from_str(line).ok()? {
            HistoryEntry::Text(text) => Some(Draft::plain(text)),
            HistoryEntry::Draft(draft) => draft.is_consistent().then_some(draft),
        })
        .collect()
}

/// A draft as a history line; plain text when it has no pastes.
fn history_line(draft: &Draft) -> serde_json::Result<String> {
    if draft.pastes.is_empty() { serde_json::to_string(&draft.text) } else { serde_json::to_string(draft) }
}

fn append_history(draft: &Draft) {
    use std::io::Write;
    let path = history_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path)
        && let Ok(line) = history_line(draft)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// A queued message as a draft: its typed text with pastes collapsed. Files attached by `@`
/// mentions are left out, since the mentions in the text attach them again when it is sent.
fn queued_draft(message: &UserMessage) -> Draft {
    match message.content.first() {
        Some(ContentBlock::Text { text }) if crate::mentions::attachment_name(text).is_none() => {
            Draft::collapse(text, &message.pastes)
        }
        _ => Draft::default(),
    }
}

/// The editor's top or bottom border, noting how many rows are scrolled out of view past it.
fn editor_border(color: &str, width: usize, hidden: usize, arrow: char) -> String {
    let note = match hidden {
        0 => String::new(),
        1 => format!(" {arrow} 1 more row "),
        n => format!(" {arrow} {n} more rows "),
    };
    let note_width = visible_width(&note);
    if note.is_empty() || note_width + 2 > width {
        return format!("{color}{}{RESET}", "─".repeat(width));
    }
    format!("{color}──{RESET}{GRAY}{note}{RESET}{color}{}{RESET}", "─".repeat(width - note_width - 2))
}

fn git_branch(cwd: &Path) -> Option<String> {
    let root = crate::context::find_git_root(cwd)?;
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let dir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        if dir.is_absolute() { dir } else { root.join(dir) }
    } else {
        dot_git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref: refs/heads/") {
        Some(branch) => Some(branch.to_string()),
        None => Some(head.chars().take(7).collect()),
    }
}

/// How long `@` completion uses a file index before building it again.
const FILE_INDEX_MAX_AGE: Duration = Duration::from_secs(30);

/// Paths matching an `@` mention being typed.
struct FileCompletion {
    /// Byte offset of the `@` in the editor's text.
    start: usize,
    query: String,
    /// Matching paths, best first, and whether each is a directory.
    matches: Vec<(String, bool)>,
}

fn format_tokens(n: u64) -> String {
    let scaled = |value: f64, unit: &str| {
        let text = if value < 10.0 { format!("{value:.1}") } else { format!("{value:.0}") };
        format!("{}{unit}", text.strip_suffix(".0").unwrap_or(&text))
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => scaled(n as f64 / 1_000.0, "k"),
        _ => scaled(n as f64 / 1_000_000.0, "M"),
    }
}

/// Input and output prices per million tokens, e.g. `$4 in · $20 out /1M`; `None` when unknown.
fn format_prices(cost: &crate::config::ModelCost) -> Option<String> {
    if cost.input <= 0.0 && cost.output <= 0.0 {
        return None;
    }
    let dollars = |price: f64| {
        let text = format!("{price:.2}");
        format!("${}", text.trim_end_matches('0').trim_end_matches('.'))
    };
    let mut text = format!("{} in · {} out /1M", dollars(cost.input), dollars(cost.output));
    if let Some(long) = cost.long_prompt {
        text.push_str(&format!(
            " ({} · {} over {})",
            dollars(long.input),
            dollars(long.output),
            format_tokens(long.above).to_uppercase()
        ));
    }
    Some(text)
}

/// The warning under the input while the prompt cache has expired.
fn stale_cache_hint(stale: &crate::prompt_cache::StaleCache) -> String {
    format!(
        "Cache expired: your next message re-sends {} tokens for ~${:.2} (${:.2} cached) · /compact to shrink",
        format_tokens(stale.tokens),
        stale.rewrite_cost,
        stale.cached_cost
    )
}

fn relative_time(time: std::time::SystemTime) -> String {
    let secs = std::time::SystemTime::now().duration_since(time).map_or(0, |elapsed| elapsed.as_secs());
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

/// Interpret pasted text that is a path to an image (drag and drop).
fn pasted_image_path(text: &str, cwd: &Path) -> Option<PathBuf> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return None;
    }
    let unquoted = trimmed.trim_matches(|c| c == '\'' || c == '"');
    let unescaped = unquoted.replace("\\ ", " ");
    let unescaped = unescaped.strip_prefix("file://").unwrap_or(&unescaped);
    let path = crate::tools::resolve_path(unescaped, cwd);
    (path.is_file() && crate::images::is_image_file(&path)).then_some(path)
}

impl App {
    fn new(agent: Agent, guard: TerminalGuard, app_tx: mpsc::UnboundedSender<AppMsg>) -> App {
        let settings = &agent.setup().settings;
        let mut editor = Editor::default();
        editor.set_history(load_history());
        let mut app = App {
            hide_thinking: settings.hide_thinking,
            tool_lines: settings.tool_output_lines.max(1),
            git_branch: git_branch(agent.cwd()),
            agent,
            guard,
            screen: Screen::new(),
            editor,
            attachments: Vec::new(),
            pending: Vec::new(),
            last_blank: true,
            blocks: BTreeMap::new(),
            streaming_tool: None,
            running_tools: Vec::new(),
            busy_since: None,
            stale_cache_hint: None,
            file_index: None,
            file_index_started: None,
            file_completion: None,
            file_completion_dismissed: None,
            status: None,
            bash_live: None,
            queued: (Vec::new(), Vec::new()),
            overlay: None,
            checking_logins: 0,
            synced_providers: HashSet::new(),
            suggestion: 0,
            notice: None,
            spinner: 0,
            expanded: false,
            footer: Default::default(),
            last_ctrl_c: None,
            app_tx,
            quit: false,
        };
        app.refresh_footer();
        app
    }

    // --- Output -------------------------------------------------------------------------------

    fn width(&self) -> usize {
        terminal::size().0
    }

    fn commit(&mut self, lines: Vec<Line>) {
        let width = self.width();
        for line in lines {
            let is_blank = line.text.is_empty() && line.first.is_empty();
            if is_blank && self.last_blank {
                continue;
            }
            self.last_blank = is_blank;
            if line.text.is_empty() {
                self.pending.push(line.first.to_string());
                continue;
            }
            self.pending.extend(wrap_prefixed(&line.text, width, line.first, line.rest));
        }
    }

    fn gap(&mut self) {
        self.commit(vec![Line::plain("")]);
    }

    fn notice(&mut self, text: &str) {
        self.gap();
        self.commit(vec![render::notice_line(text)]);
    }

    fn error(&mut self, text: &str) {
        self.gap();
        self.commit(vec![render::error_line(text)]);
    }

    fn warning(&mut self, text: &str) {
        self.gap();
        self.commit(vec![Line::indented(paint(YELLOW, &format!("warning: {text}")), "", "  ")]);
    }

    fn tool_max_lines(&self) -> usize {
        if self.expanded { self.tool_lines * 20 } else { self.tool_lines }
    }

    fn refresh_footer(&mut self) {
        let stats = self.agent.stats();
        let model = self.agent.model();
        let thinking = self.agent.thinking();
        let mut left = crate::util::tildify(self.agent.cwd());
        if let Some(branch) = &self.git_branch {
            left.push_str(&format!(" ({branch})"));
        }
        if let Some(name) = self.agent.session_name() {
            left.push_str(&format!(" · {name}"));
        }
        let percent = if stats.context_window > 0 {
            stats.context_tokens as f64 * 100.0 / stats.context_window as f64
        } else {
            0.0
        };
        let percent = if percent < 10.0 { format!("{percent:.1}") } else { format!("{percent:.0}") };
        // Uncached input, output, and cache reads and writes are billed differently, so they are
        // shown apart; cache reads, the bulk of a cached session's input, cost about a tenth.
        let tokens = &stats.tokens;
        let mut right = format!(
            "{percent}%/{} · ↑{} ↓{}",
            format_tokens(stats.context_window),
            format_tokens(tokens.input),
            format_tokens(tokens.output)
        );
        if tokens.cache_read > 0 {
            right.push_str(&format!(" R{}", format_tokens(tokens.cache_read)));
        }
        if tokens.cache_write > 0 {
            right.push_str(&format!(" W{}", format_tokens(tokens.cache_write)));
        }
        if stats.auto_compact_window.is_some() {
            right.push_str(&format!(" · compact at {}", format_tokens(stats.compaction_threshold)));
        }
        if stats.cost > 0.0 {
            right.push_str(&format!(" · ${:.2}", stats.cost));
        }
        right.push_str(&format!(" · {}", self.agent.registry().label(&model)));
        if !model.thinking_levels.is_empty() {
            right.push_str(&format!(" · {thinking}"));
        }
        self.footer = (left, right);
        // The model, the context, or the agent's state may have changed.
        self.refresh_stale_cache_hint();
    }

    fn footer_line(&self, width: usize) -> String {
        let (left, right) = &self.footer;
        let right_width = visible_width(right);
        if right_width + 4 >= width {
            return dim(&truncate(right, width));
        }
        let left = truncate(left, width - right_width - 2);
        let pad = width - visible_width(&left) - right_width;
        dim(&format!("{left}{}{right}", " ".repeat(pad)))
    }

    // --- Live region --------------------------------------------------------------------------

    fn spinner_frame(&self) -> &'static str {
        SPINNER[self.spinner % SPINNER.len()]
    }

    fn suggestions(&self) -> Vec<(String, String)> {
        let text = self.editor.text();
        if !text.starts_with('/') || text.contains(char::is_whitespace) {
            return Vec::new();
        }
        let typed = &text[1..];
        let mut out: Vec<(String, String)> = COMMANDS
            .iter()
            .filter(|(name, _, _)| name.starts_with(typed))
            .map(|(name, desc, _)| (format!("/{name}"), desc.to_string()))
            .collect();
        for skill in &self.agent.setup().skills {
            let name = format!("skill:{}", skill.name);
            if name.starts_with(typed) {
                out.push((format!("/{name}"), skill.description.clone()));
            }
        }
        out
    }

    fn live(&self) -> (Vec<String>, Option<(usize, usize)>) {
        let width = self.width();
        let mut lines: Vec<String> = Vec::new();
        let push_wrapped =
            |lines: &mut Vec<String>, line: Line| lines.extend(wrap_prefixed(&line.text, width, line.first, line.rest));

        for block in self.blocks.values() {
            match block.kind {
                StreamKind::Text => {
                    for line in block.markdown.preview(&sanitize(&block.partial), width) {
                        push_wrapped(&mut lines, Line::plain(line));
                    }
                }
                StreamKind::Thinking if self.hide_thinking && block.had_content => {
                    lines.push(render::hidden_thinking());
                }
                StreamKind::Thinking if !block.partial.is_empty() => {
                    push_wrapped(
                        &mut lines,
                        Line::indented(format!("{GRAY}{ITALIC}{}{RESET}", sanitize(&block.partial)), "  ", "  "),
                    );
                }
                _ => {}
            }
        }
        if let Some((name, bytes)) = &self.streaming_tool {
            let size = if *bytes > 0 {
                format!(" {GRAY}({}){RESET}", crate::tools::truncate::format_size(*bytes))
            } else {
                String::new()
            };
            lines
                .push(truncate(&format!("{YELLOW}{}{RESET} {BOLD}{name}{RESET} …{size}", self.spinner_frame()), width));
        }
        for tool in &self.running_tools {
            let header = render::tool_header(&tool.name, &tool.args, ToolState::Running, self.spinner_frame());
            let elapsed = tool.started.elapsed().as_secs();
            let suffix = if elapsed >= 2 { format!(" {GRAY}{elapsed}s{RESET}") } else { String::new() };
            lines.push(truncate(&format!("{}{suffix}", header.text), width));
            push_output_tail(&mut lines, &tool.output, width);
        }
        if let Some((command, output)) = &self.bash_live {
            lines.push(truncate(
                &format!("{YELLOW}{}{RESET} {BOLD}{}{RESET}", self.spinner_frame(), sanitize(command)),
                width,
            ));
            push_output_tail(&mut lines, output, width);
        }

        let busy = self.agent.busy();
        if busy.is_some() || self.status.is_some() {
            lines.push(String::new());
            let elapsed = self.busy_since.map(|t| format!(" {}s", t.elapsed().as_secs())).unwrap_or_default();
            let label = match (&self.status, busy) {
                (Some(status), _) => status.clone(),
                (None, Some(Busy::Compacting)) => "Compacting context…".to_string(),
                (None, Some(Busy::Bash)) => "Running command…".to_string(),
                _ => "Working…".to_string(),
            };
            lines.push(truncate(
                &format!("{CYAN}{}{RESET} {label}{GRAY}{elapsed} · esc to interrupt{RESET}", self.spinner_frame()),
                width,
            ));
        }
        for text in &self.queued.0 {
            lines.push(truncate(&dim(&format!("↳ steer: {}", sanitize(text).replace('\n', " "))), width));
        }
        for text in &self.queued.1 {
            lines.push(truncate(&dim(&format!("↳ follow-up: {}", sanitize(text).replace('\n', " "))), width));
        }
        if let Some(notice) = &self.notice {
            for line in notice.lines() {
                lines.push(truncate(&dim(line), width));
            }
        }

        let border_color = thinking_color(self.agent.thinking());
        if let Some(overlay) = &self.overlay {
            let border = format!("{border_color}{}{RESET}", "─".repeat(width));
            lines.push(border.clone());
            let mut cursor = None;
            match overlay {
                Overlay::Login(login) => {
                    let (prompt, column) = login.prompt.render(width);
                    cursor = Some((lines.len() + 1, column));
                    lines.extend(prompt);
                }
                Overlay::Model(s, _) | Overlay::Thinking(s, _) | Overlay::Session(s, _) => {
                    lines.extend(s.render(width))
                }
            }
            lines.push(border);
            lines.push(self.footer_line(width));
            return (lines, cursor);
        }

        if !self.attachments.is_empty() {
            let labels: Vec<String> = (1..=self.attachments.len()).map(|i| format!("[image #{i}]")).collect();
            lines
                .push(format!("{CYAN}{}{RESET} {GRAY}(backspace on an empty prompt removes){RESET}", labels.join(" ")));
        }
        // The screen shows `height - 1` live lines; keep the borders, at least one editor row, and
        // what follows the editor on screen, and give the editor at most half the terminal.
        let height = terminal::size().1;
        let below = self.below_editor(width, height.saturating_sub(4).max(1));
        let room = height.saturating_sub(below.len() + 3).min(height / 2).max(1);
        let content_width = width.saturating_sub(2).max(4);
        let view = self.editor.view(content_width, room);
        lines.push(editor_border(border_color, width, view.above, '↑'));
        let editor_top = lines.len();
        for (i, row) in view.rows.iter().enumerate() {
            let prefix = if i == 0 && view.above == 0 { render::PROMPT_PREFIX } else { "  " };
            lines.push(format!("{prefix}{row}"));
        }
        if self.editor.is_empty() {
            let placeholder = if busy == Some(Busy::Running) {
                "steer the agent, or Alt+Enter to queue a follow-up"
            } else {
                "ask anything · / for commands · ! to run a shell command"
            };
            lines[editor_top] =
                format!("{}{GRAY}{}{RESET}", render::PROMPT_PREFIX, truncate(placeholder, content_width));
        }
        lines.push(editor_border(border_color, width, view.below, '↓'));
        lines.extend(below);
        (lines, Some((editor_top + view.cursor.0, view.cursor.1 + 2)))
    }

    /// Completions or the footer, shown under the editor in at most `limit` lines.
    fn below_editor(&self, width: usize, limit: usize) -> Vec<String> {
        let suggestions = self.suggestions();
        let (lines, selected): (Vec<String>, usize) = if let Some(completion) = &self.file_completion {
            let selected = self.suggestion.min(completion.matches.len() - 1);
            let lines = completion.matches.iter().enumerate().map(|(i, (path, _))| {
                let line = if i == selected { format!("{CYAN}{BOLD}@{path}{RESET}") } else { format!("@{path}") };
                truncate(&line, width)
            });
            (lines.collect(), selected)
        } else if suggestions.is_empty() {
            let mut lines = Vec::new();
            if limit > 1
                && let Some(hint) = self.stale_cache_hint.as_ref().filter(|_| self.agent.busy().is_none())
            {
                lines.push(paint(YELLOW, &truncate(hint, width)));
            }
            lines.push(self.footer_line(width));
            return lines;
        } else {
            let selected = self.suggestion.min(suggestions.len() - 1);
            let lines = suggestions.iter().enumerate().take(8).map(|(i, (name, desc))| {
                let line = if i == selected {
                    format!("{CYAN}{BOLD}{name}{RESET}  {GRAY}{desc}{RESET}")
                } else {
                    format!("{name}  {GRAY}{desc}{RESET}")
                };
                truncate(&line, width)
            });
            (lines.collect(), selected)
        };
        // On a short terminal, show the part of the list that holds the selection.
        let first = (selected + 1).saturating_sub(limit);
        lines.into_iter().skip(first).take(limit).collect()
    }

    fn draw(&mut self) -> Result<()> {
        let (live, cursor) = self.live();
        let pending = std::mem::take(&mut self.pending);
        self.screen.draw(&pending, &live, cursor)?;
        Ok(())
    }

    fn animating(&self) -> bool {
        self.agent.busy().is_some()
            || !self.running_tools.is_empty()
            || self.streaming_tool.is_some()
            || self.bash_live.is_some()
    }

    // --- Agent events -------------------------------------------------------------------------

    fn flush_blocks(&mut self) {
        let indices: Vec<usize> = self.blocks.keys().copied().collect();
        for index in indices {
            self.flush_block(index);
        }
    }

    fn flush_block(&mut self, index: usize) {
        let Some(mut block) = self.blocks.remove(&index) else { return };
        if !block.partial.is_empty() {
            let line = std::mem::take(&mut block.partial);
            self.emit_block_line(&mut block, &line);
        }
        let held: Vec<Line> = block.markdown.finish(self.width()).into_iter().map(Line::plain).collect();
        if !held.is_empty() {
            self.commit_block(&mut block, held);
        }
        if matches!(block.kind, StreamKind::Thinking) && self.hide_thinking && block.had_content {
            self.gap();
            self.commit(vec![Line::plain(render::hidden_thinking())]);
        }
    }

    fn emit_block_line(&mut self, block: &mut StreamBlock, line: &str) {
        let line = sanitize(line);
        if !block.started && line.trim().is_empty() {
            return;
        }
        block.had_content = true;
        let rendered = match block.kind {
            StreamKind::Text => block.markdown.render_line(&line, self.width()).into_iter().map(Line::plain).collect(),
            StreamKind::Thinking if self.hide_thinking => return,
            StreamKind::Thinking => vec![Line::indented(format!("{GRAY}{ITALIC}{line}{RESET}"), "  ", "  ")],
        };
        self.commit_block(block, rendered);
    }

    /// Commit a streamed block's lines, setting the block apart from what precedes it.
    fn commit_block(&mut self, block: &mut StreamBlock, lines: Vec<Line>) {
        if !block.started {
            block.started = true;
            self.gap();
        }
        self.commit(lines);
    }

    fn on_delta(&mut self, delta: StreamDelta) {
        match delta {
            StreamDelta::TextStart { content_index } | StreamDelta::ThinkingStart { content_index } => {
                let kind = if matches!(delta, StreamDelta::TextStart { .. }) {
                    StreamKind::Text
                } else {
                    StreamKind::Thinking
                };
                self.blocks.insert(
                    content_index,
                    StreamBlock {
                        kind,
                        partial: String::new(),
                        markdown: MarkdownRenderer::default(),
                        started: false,
                        had_content: false,
                    },
                );
            }
            StreamDelta::TextDelta { content_index, delta } | StreamDelta::ThinkingDelta { content_index, delta } => {
                let Some(mut block) = self.blocks.remove(&content_index) else { return };
                block.partial.push_str(&delta);
                if !delta.trim().is_empty() {
                    block.had_content = true;
                }
                while let Some(pos) = block.partial.find('\n') {
                    let line: String = block.partial.drain(..=pos).collect();
                    self.emit_block_line(&mut block, line.trim_end_matches('\n'));
                }
                self.blocks.insert(content_index, block);
            }
            StreamDelta::TextEnd { content_index } | StreamDelta::ThinkingEnd { content_index } => {
                self.flush_block(content_index)
            }
            StreamDelta::ToolcallStart { tool_name, .. } => self.streaming_tool = Some((tool_name, 0)),
            StreamDelta::ToolcallDelta { delta, .. } => {
                if let Some((_, bytes)) = &mut self.streaming_tool {
                    *bytes += delta.len();
                }
            }
            StreamDelta::ToolcallEnd { .. } => self.streaming_tool = None,
        }
    }

    fn on_agent(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.busy_since = Some(Instant::now());
                self.stale_cache_hint = None;
            }
            AgentEvent::AgentEnd { .. } => {
                self.busy_since = None;
                self.status = None;
                self.streaming_tool = None;
                self.flush_blocks();
                self.git_branch = git_branch(self.agent.cwd());
                self.refresh_footer();
            }
            AgentEvent::MessageStart { message } => match &message {
                Message::User(user) => {
                    self.gap();
                    self.commit(render::user_lines(user));
                }
                Message::Assistant(_) => self.blocks.clear(),
                _ => {}
            },
            AgentEvent::MessageUpdate { assistant_message_event, .. } => {
                self.status = None;
                self.on_delta(assistant_message_event);
            }
            AgentEvent::MessageEnd { message: Message::Assistant(assistant) } => {
                self.flush_blocks();
                self.streaming_tool = None;
                match assistant.stop_reason {
                    StopReason::Error => self.error(assistant.error_message.as_deref().unwrap_or("request failed")),
                    StopReason::Aborted => {
                        self.gap();
                        self.commit(vec![Line::plain(paint(YELLOW, "⏹ Interrupted"))]);
                    }
                    StopReason::Length => self.notice("Response hit the output token limit."),
                    _ => {}
                }
                self.refresh_footer();
            }
            AgentEvent::MessageEnd { .. } | AgentEvent::TurnStart => {}
            AgentEvent::TurnEnd { .. } => self.refresh_footer(),
            AgentEvent::ToolExecutionStart { tool_call_id, tool_name, args } => {
                self.running_tools.push(RunningTool {
                    id: tool_call_id,
                    name: tool_name,
                    args,
                    started: Instant::now(),
                    output: String::new(),
                });
            }
            AgentEvent::ToolExecutionUpdate { tool_call_id, partial_result, .. } => {
                if let Some(tool) = self.running_tools.iter_mut().find(|t| t.id == tool_call_id) {
                    tool.output = crate::message::content_text(&partial_result.content);
                }
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, tool_name, result, .. } => {
                let args = match self.running_tools.iter().position(|t| t.id == tool_call_id) {
                    Some(index) => self.running_tools.remove(index).args,
                    None => Value::Null,
                };
                let state = if result.is_error { ToolState::Failed } else { ToolState::Done };
                self.gap();
                let mut lines = vec![render::tool_header(&tool_name, &args, state, "")];
                lines.extend(render::tool_body(&tool_name, &args, &result, self.tool_max_lines()));
                self.commit(lines);
            }
            AgentEvent::CompactionStart { reason } => {
                self.status = Some(match reason {
                    CompactionReason::Manual => "Compacting context…".into(),
                    CompactionReason::Threshold => "Context is nearly full; compacting…".into(),
                    CompactionReason::Overflow => "Context overflowed; compacting and retrying…".into(),
                    CompactionReason::RequestTooLarge => {
                        "Request too large for the provider; compacting and retrying…".into()
                    }
                });
            }
            AgentEvent::CompactionEnd { result, error, .. } => {
                self.status = None;
                match (result, error) {
                    (Some(result), _) => self.notice(&format!(
                        "◇ Compacted context ({} tokens summarized)",
                        format_tokens(result.tokens_before)
                    )),
                    (None, Some(error)) => self.error(&format!("Compaction failed: {error}")),
                    _ => {}
                }
                self.refresh_footer();
            }
            AgentEvent::AutoRetryStart { attempt, max_attempts, delay_ms, error_message } => {
                self.status = Some(format!("Retrying in {:.0}s ({attempt}/{max_attempts})", delay_ms as f64 / 1000.0));
                self.notice(&format!("{} — retrying ({attempt}/{max_attempts})", sanitize(&error_message)));
            }
            AgentEvent::RequestSizeRetry { limit_bytes, error_message } => {
                self.notice(&format!(
                    "{} — retrying with images omitted to stay under {} (set maxRequestBytes for this provider \
                     to skip this)",
                    sanitize(&error_message),
                    crate::tools::truncate::format_size(limit_bytes)
                ));
            }
            // The event carries the full text; previews come from the queue itself so that pastes
            // and attached files stay collapsed.
            AgentEvent::QueueUpdate { .. } => {
                let (steering, follow_up) = self.agent.queued();
                let previews = |messages: Vec<UserMessage>| messages.iter().map(|m| queued_draft(m).text).collect();
                self.queued = (previews(steering), previews(follow_up));
            }
            AgentEvent::CacheWarm { .. } => self.refresh_footer(),
        }
    }

    fn on_app(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::BashUpdate(output) => {
                if let Some((_, live)) = &mut self.bash_live {
                    *live = output;
                }
            }
            AppMsg::BashDone(result) => {
                self.bash_live = None;
                match result {
                    Ok(message) => {
                        self.gap();
                        self.commit(render::bash_execution_lines(&message, self.tool_max_lines()));
                    }
                    Err(err) => self.error(&format!("{err:#}")),
                }
                self.refresh_footer();
            }
            AppMsg::LoginChecked(login) => self.finish_login(*login),
            AppMsg::ModelsSynced { provider, trigger, result } => self.finish_model_sync(&provider, trigger, result),
            AppMsg::FileIndex(index) => {
                self.file_index = Some(index);
                self.update_file_completion();
            }
            AppMsg::Budget(provider, result) => {
                self.notice = None;
                match result {
                    Ok(budget) => self.show_budget(&provider, &budget),
                    Err(err) => self.error(&format!("Could not get {provider}'s budget: {err:#}")),
                }
            }
            AppMsg::Update(outcome) => match crate::update::describe(&outcome) {
                Some((text, true)) => self.warning(&text),
                Some((text, false)) => self.notice(&text),
                None => {}
            },
        }
    }

    // --- Input --------------------------------------------------------------------------------

    fn content_width(&self) -> usize {
        self.width().saturating_sub(2).max(4)
    }

    fn on_terminal(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let result = if self.overlay.is_some() {
                    self.on_overlay_key(key)
                } else {
                    self.notice = None;
                    let result = self.on_key(key);
                    self.update_file_completion();
                    result
                };
                // A failed action (switching models, saving settings, ...) is reported and the
                // session continues; terminal failures surface from drawing instead.
                if let Err(err) = result {
                    self.error(&format!("{err:#}"));
                }
            }
            Event::Paste(text) => {
                if let Some(Overlay::Login(login)) = &mut self.overlay {
                    login.prompt.paste(&text);
                    return Ok(());
                }
                if self.overlay.is_some() {
                    return Ok(());
                }
                if let Some(path) = pasted_image_path(&text, self.agent.cwd()) {
                    match crate::images::load_file(&path, self.agent.max_image_bytes()) {
                        Ok(image) => self.attachments.push(image.block),
                        Err(err) => self.notice = Some(format!("Could not attach {}: {err:#}", path.display())),
                    }
                } else {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    if editor::should_collapse(&text) {
                        self.editor.insert_paste(text);
                    } else {
                        self.editor.insert(&text);
                    }
                    self.update_file_completion();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if !(ctrl && key.code == KeyCode::Char('c')) {
            self.last_ctrl_c = None;
        }
        let suggestions = self.suggestions();
        if let Some(count) = self.file_completion.as_ref().map(|completion| completion.matches.len()) {
            match key.code {
                KeyCode::Enter | KeyCode::Tab if !shift && !alt => {
                    self.accept_file_completion();
                    return Ok(());
                }
                KeyCode::Up => {
                    self.suggestion = self.suggestion.checked_sub(1).unwrap_or(count - 1);
                    return Ok(());
                }
                KeyCode::Down => {
                    self.suggestion = (self.suggestion + 1) % count;
                    return Ok(());
                }
                KeyCode::Esc => {
                    let (start, token) = self.editor.token_before_cursor();
                    self.file_completion_dismissed = Some((start, token.to_string()));
                    return Ok(());
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Enter if shift => self.editor.insert_newline(),
            KeyCode::Enter if alt => {
                if self.agent.busy() == Some(Busy::Running) {
                    self.submit(Some(QueueMode::FollowUp))?;
                } else {
                    self.editor.insert_newline();
                }
            }
            KeyCode::Char('j') if ctrl => self.editor.insert_newline(),
            KeyCode::Enter => {
                if self.editor.char_before_cursor() == Some('\\') {
                    self.editor.backspace();
                    self.editor.insert_newline();
                } else if !suggestions.is_empty()
                    && !COMMANDS.iter().any(|(n, _, _)| self.editor.text() == format!("/{n}"))
                {
                    let (name, _) = suggestions[self.suggestion.min(suggestions.len() - 1)].clone();
                    let takes_args = name.starts_with("/skill:")
                        || COMMANDS.iter().any(|(n, _, args)| *args && name == format!("/{n}"));
                    self.editor.set_text(&name);
                    self.suggestion = 0;
                    if takes_args {
                        self.editor.insert(" ");
                    } else {
                        self.submit(Some(QueueMode::Steer))?;
                    }
                } else {
                    self.submit(Some(QueueMode::Steer))?;
                }
            }
            KeyCode::Tab => self.complete(&suggestions),
            KeyCode::BackTab => match self.agent.cycle_thinking()? {
                Some(level) => {
                    self.notice = Some(format!("Thinking level: {level}"));
                    self.save_default_thinking(level);
                    self.refresh_footer();
                }
                None => self.notice = Some("This model has no thinking levels.".into()),
            },
            KeyCode::Esc => {
                if self.agent.busy().is_some() {
                    let restored = self.agent.abort();
                    self.restore_queued(restored);
                } else if !suggestions.is_empty() {
                    self.editor.take();
                }
            }
            KeyCode::Char('c') if ctrl => {
                if !self.editor.is_empty() || !self.attachments.is_empty() {
                    self.editor.take();
                    self.attachments.clear();
                } else if self.agent.busy().is_some() {
                    self.agent.abort();
                } else if self.last_ctrl_c.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                    self.quit = true;
                } else {
                    self.last_ctrl_c = Some(Instant::now());
                    self.notice = Some("Press Ctrl+C again to exit".into());
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.editor.is_empty() && self.agent.busy().is_none() {
                    self.quit = true;
                } else {
                    self.editor.delete();
                }
            }
            KeyCode::Char('l') if ctrl => self.open_model_selector(),
            KeyCode::Char('t') if ctrl => {
                self.hide_thinking = !self.hide_thinking;
                self.notice = Some(if self.hide_thinking { "Thinking hidden" } else { "Thinking shown" }.into());
            }
            KeyCode::Char('o') if ctrl => {
                self.expanded = !self.expanded;
                self.notice = Some(if self.expanded { "Tool output expanded" } else { "Tool output collapsed" }.into());
            }
            KeyCode::Char('g') if ctrl => self.external_editor()?,
            KeyCode::Char('v') if ctrl => self.paste_clipboard_image(),
            KeyCode::Char('p') if ctrl => {
                if !self.editor.expand_paste() {
                    self.notice = Some(if self.editor.has_pastes() {
                        "Move the cursor next to a collapsed paste to expand it".into()
                    } else {
                        "No collapsed paste to expand".into()
                    });
                }
            }
            KeyCode::Up if alt => {
                let (steering, follow_up) = self.agent.clear_queue();
                self.restore_queued(steering.into_iter().chain(follow_up).collect());
            }
            KeyCode::Up => {
                if !suggestions.is_empty() {
                    self.suggestion = self.suggestion.checked_sub(1).unwrap_or(suggestions.len().min(8) - 1);
                } else if !self.editor.up(self.content_width()) {
                    self.editor.history_prev();
                }
            }
            KeyCode::Down => {
                if !suggestions.is_empty() {
                    self.suggestion = (self.suggestion + 1) % suggestions.len().min(8);
                } else if !self.editor.down(self.content_width()) {
                    self.editor.history_next();
                }
            }
            KeyCode::Left if alt || ctrl => self.editor.word_left(),
            KeyCode::Right if alt || ctrl => self.editor.word_right(),
            KeyCode::Char('b') if alt => self.editor.word_left(),
            KeyCode::Char('f') if alt => self.editor.word_right(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Char('a') if ctrl => self.editor.home(),
            KeyCode::Char('e') if ctrl => self.editor.end(),
            KeyCode::Char('w') if ctrl => self.editor.delete_word_back(),
            KeyCode::Backspace if alt || ctrl => self.editor.delete_word_back(),
            KeyCode::Char('u') if ctrl => self.editor.delete_to_line_start(),
            KeyCode::Char('k') if ctrl => self.editor.delete_to_line_end(),
            KeyCode::Backspace => {
                if self.editor.is_empty() {
                    self.attachments.pop();
                } else {
                    self.editor.backspace();
                }
            }
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Char(c) if !ctrl => {
                let mut buf = [0u8; 4];
                self.editor.insert(c.encode_utf8(&mut buf));
                self.suggestion = 0;
            }
            _ => {}
        }
        Ok(())
    }

    fn complete(&mut self, suggestions: &[(String, String)]) {
        if !suggestions.is_empty() {
            let (name, _) = &suggestions[self.suggestion.min(suggestions.len() - 1)];
            self.editor.set_text(&format!("{name} "));
            self.suggestion = 0;
            return;
        }
        let (start, token) = self.editor.token_before_cursor();
        let (at, token) = match token.strip_prefix('@') {
            Some(rest) => ("@", rest.to_string()),
            None => ("", token.to_string()),
        };
        let (dir_part, prefix) = match token.rfind('/') {
            Some(i) => (token[..=i].to_string(), token[i + 1..].to_string()),
            None => (String::new(), token.clone()),
        };
        let dir = crate::tools::resolve_path(if dir_part.is_empty() { "." } else { &dir_part }, self.agent.cwd());
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        let mut matches: Vec<(String, bool)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                (name.starts_with(&prefix) && (prefix.starts_with('.') || !name.starts_with('.')))
                    .then(|| (name, e.path().is_dir()))
            })
            .collect();
        matches.sort();
        match matches.as_slice() {
            [] => {}
            [(name, is_dir)] => {
                let suffix = if *is_dir { "/" } else { " " };
                self.editor.replace_before_cursor(start, &format!("{at}{dir_part}{name}{suffix}"));
            }
            many => {
                let first = &many[0].0;
                let common = many.iter().fold(first.len(), |len, (name, _)| {
                    first
                        .chars()
                        .zip(name.chars())
                        .take_while(|(a, b)| a == b)
                        .map(|(a, _)| a.len_utf8())
                        .sum::<usize>()
                        .min(len)
                });
                if common > prefix.len() {
                    self.editor.replace_before_cursor(start, &format!("{at}{dir_part}{}", &first[..common]));
                }
                let names: Vec<String> =
                    many.iter().take(30).map(|(n, d)| if *d { format!("{n}/") } else { n.clone() }).collect();
                self.notice = Some(names.join("  "));
            }
        }
    }

    /// Put queued messages back into the editor, ahead of what it holds.
    fn restore_queued(&mut self, messages: Vec<UserMessage>) {
        let mut restored = Draft::default();
        for draft in messages.iter().map(queued_draft).filter(|draft| !draft.text.is_empty()) {
            if !restored.text.is_empty() {
                restored.append(Draft::plain("\n\n"));
            }
            restored.append(draft);
        }
        if restored.text.is_empty() {
            return;
        }
        if !self.editor.is_empty() {
            restored.append(Draft::plain("\n\n"));
        }
        self.editor.prepend(restored);
    }

    fn paste_clipboard_image(&mut self) {
        let max_encoded = self.agent.max_image_bytes();
        let result = arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.get_image())
            .map_err(anyhow::Error::from)
            .and_then(|image| {
                crate::images::from_rgba(image.width as u32, image.height as u32, image.bytes.into_owned(), max_encoded)
            });
        match result {
            Ok(image) => self.attachments.push(image.block),
            Err(_) => self.notice = Some("No image on the clipboard".into()),
        }
    }

    fn external_editor(&mut self) -> Result<()> {
        let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
        let path = std::env::temp_dir().join(format!("viper-prompt-{}.md", uuid::Uuid::new_v4().simple()));
        let written = self.editor.snapshot().expanded();
        std::fs::write(&path, &written)?;
        self.screen.clear()?;
        self.guard.suspend()?;
        let status = tokio::task::block_in_place(|| {
            std::process::Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(&path).status()
        });
        self.guard.resume()?;
        match status {
            Ok(status) if status.success() => {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                // Unchanged text keeps its pastes collapsed.
                if text.trim_end_matches('\n') != written.trim_end_matches('\n') {
                    self.editor.set_text(text.trim_end_matches('\n'));
                }
            }
            Ok(status) => self.notice = Some(format!("Editor exited with {status}")),
            Err(err) => self.notice = Some(format!("Could not run {editor}: {err}")),
        }
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    fn submit(&mut self, queue: Option<QueueMode>) -> Result<()> {
        let mut draft = self.editor.snapshot();
        draft.trim_end();
        let (text, pastes) = draft.expand_trimmed();
        if text.trim().is_empty() && self.attachments.is_empty() {
            return Ok(());
        }
        self.editor.take();
        self.editor.push_history(&draft);
        append_history(&draft);

        if let Some(rest) = text.strip_prefix('/') {
            let name = rest.split_whitespace().next().unwrap_or("");
            if COMMANDS.iter().any(|(n, _, _)| *n == name) {
                let args = rest[name.len()..].trim().to_string();
                return self.command(name, &args);
            }
        }
        if let Some(command) = text.strip_prefix('!') {
            let (exclude, command) = match command.strip_prefix('!') {
                Some(rest) => (true, rest.trim()),
                None => (false, command.trim()),
            };
            if command.is_empty() {
                return Ok(());
            }
            if self.agent.busy().is_some() {
                self.editor.set_draft(draft);
                self.notice = Some("Wait for the agent to finish (or press Esc) before running a command".into());
                return Ok(());
            }
            self.bash_live = Some((command.to_string(), String::new()));
            let (agent, tx, command) = (self.agent.clone(), self.app_tx.clone(), command.to_string());
            tokio::spawn(async move {
                let update_tx = tx.clone();
                let result = agent
                    .run_bash(&command, exclude, move |output| {
                        let _ = update_tx.send(AppMsg::BashUpdate(output.to_string()));
                    })
                    .await;
                let _ = tx.send(AppMsg::BashDone(result));
            });
            return Ok(());
        }

        let mut attachments = match crate::mentions::attachments(&text, self.agent.cwd(), self.agent.max_image_bytes())
        {
            Ok(files) => files,
            Err(err) => {
                self.editor.set_draft(draft);
                return Err(err);
            }
        };
        attachments.append(&mut self.attachments);
        let content = crate::agent::user_content(&text, attachments);
        let content = crate::modes::expand_skill(&self.agent, content)?;
        // A skill command rewrites the text, which moves the pastes.
        let unchanged = matches!(content.first(), Some(ContentBlock::Text { text: sent }) if *sent == text);
        let pastes = if unchanged { pastes } else { Vec::new() };
        self.agent.prompt_message(UserMessage { pastes, ..UserMessage::new(content) }, queue)?;
        Ok(())
    }

    /// Build the file index for `@` completion in the background.
    fn index_files(&mut self) {
        self.file_index_started = Some(Instant::now());
        let (root, tx) = (self.agent.cwd().to_path_buf(), self.app_tx.clone());
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(AppMsg::FileIndex(Arc::new(file_index::FileIndex::build(&root))));
        });
    }

    /// Find the paths matching the `@` mention at the cursor, if one is being typed.
    fn update_file_completion(&mut self) {
        let (start, token) = self.editor.token_before_cursor();
        let dismissed = self.file_completion_dismissed.as_ref().is_some_and(|(at, text)| *at == start && text == token);
        let Some(query) = token.strip_prefix('@').filter(|_| !dismissed && self.overlay.is_none()) else {
            self.file_completion = None;
            return;
        };
        let query = query.to_string();
        if self.file_index_started.is_none_or(|started| started.elapsed() > FILE_INDEX_MAX_AGE) {
            self.index_files();
        }
        let Some(index) = &self.file_index else { return };
        let matches: Vec<(String, bool)> =
            index.search(&query, 8).into_iter().map(|entry| (entry.path.clone(), entry.is_dir)).collect();
        if self.file_completion.as_ref().is_none_or(|current| current.start != start || current.query != query) {
            self.suggestion = 0;
        }
        self.file_completion = (!matches.is_empty()).then_some(FileCompletion { start, query, matches });
    }

    /// Put the selected path in place of the `@` mention being typed. A directory stays open for
    /// completing a path inside it.
    fn accept_file_completion(&mut self) {
        let Some(completion) = self.file_completion.take() else { return };
        let (path, is_dir) = &completion.matches[self.suggestion.min(completion.matches.len() - 1)];
        let separator = if *is_dir { "" } else { " " };
        self.editor.replace_before_cursor(completion.start, &format!("@{path}{separator}"));
        self.suggestion = 0;
    }

    /// Update the hint shown when the prompt cache has expired; returns whether it changed. While
    /// the agent works, its cache is warm.
    fn refresh_stale_cache_hint(&mut self) -> bool {
        let stale = if self.agent.busy().is_none() { self.agent.stale_cache() } else { None };
        let hint = stale.map(|stale| stale_cache_hint(&stale));
        let changed = hint != self.stale_cache_hint;
        self.stale_cache_hint = hint;
        changed
    }

    // --- Commands -----------------------------------------------------------------------------

    fn command(&mut self, name: &str, args: &str) -> Result<()> {
        match name {
            "help" => {
                let mut lines = vec![Line::plain(bold("Commands"))];
                for (name, desc, _) in COMMANDS {
                    lines.push(Line::plain(format!("  {CYAN}/{name:<10}{RESET} {desc}")));
                }
                for skill in &self.agent.setup().skills {
                    lines.push(Line::indented(
                        format!("{CYAN}/skill:{}{RESET} {GRAY}{}{RESET}", skill.name, skill.description),
                        "  ",
                        "    ",
                    ));
                }
                self.gap();
                self.commit(lines);
            }
            "hotkeys" => {
                let mut lines = vec![Line::plain(bold("Keyboard shortcuts"))];
                for (keys, desc) in HOTKEYS {
                    lines.push(Line::indented(format!("{CYAN}{keys:<30}{RESET} {desc}"), "  ", "  "));
                }
                self.gap();
                self.commit(lines);
            }
            "quit" => self.quit = true,
            "model" if args.is_empty() => self.open_model_selector(),
            "model" => self.apply_model(self.agent.registry().find(args)?)?,
            "thinking" if args.is_empty() => self.open_thinking_selector(),
            "thinking" => self.apply_thinking(args.parse()?)?,
            "new" => {
                self.agent.new_session()?;
                self.notice("New session started.");
                self.refresh_footer();
            }
            "resume" => self.open_session_selector(),
            "session" => self.show_session(),
            "name" => {
                self.agent.set_session_name(args)?;
                self.notice(&format!("Session named \"{args}\"."));
                self.refresh_footer();
            }
            "compact" => {
                // Progress and the result arrive as compaction events.
                self.agent.compact((!args.is_empty()).then(|| args.to_string()))?;
            }
            "autocompact" => self.autocompact(args)?,
            "cache" => self.cache_retention(args)?,
            "login" => self.start_login(args),
            "logout" => self.logout(args)?,
            "sync-models" => self.sync_models(args)?,
            "budget" => self.check_budget(args)?,
            "copy" => match self.agent.last_assistant_text() {
                Some(text) => match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                    Ok(()) => self.notice = Some("Copied the last response.".into()),
                    Err(err) => self.error(&format!("Could not copy: {err}")),
                },
                None => self.notice = Some("Nothing to copy yet.".into()),
            },
            _ => {}
        }
        Ok(())
    }

    /// `/autocompact [<size>|auto|off|on]`: change when auto-compaction runs for the current
    /// model, saving the choice to the global settings like Claude Code does.
    fn autocompact(&mut self, args: &str) -> Result<()> {
        let model = self.agent.model();
        let key = model.key();
        let label = self.agent.registry().label(&model);
        let arg = args.trim().to_ascii_lowercase();
        let saved = match arg.as_str() {
            "" => Ok(()),
            "on" | "off" => {
                let enabled = arg == "on";
                self.agent.set_auto_compaction(enabled);
                Settings::save_auto_compaction(enabled)
            }
            "auto" => {
                self.agent.set_auto_compact_window(None);
                Settings::save_auto_compact_window(&key, None)
            }
            size => {
                let window = parse_auto_compact_window(size)?;
                self.agent.set_auto_compact_window(Some(window));
                let enable = (!self.agent.snapshot().auto_compaction_enabled).then(|| {
                    self.agent.set_auto_compaction(true);
                    Settings::save_auto_compaction(true)
                });
                Settings::save_auto_compact_window(&key, Some(window)).and(enable.unwrap_or(Ok(())))
            }
        };

        let snapshot = self.agent.snapshot();
        let threshold = format_tokens(snapshot.compaction_threshold);
        let mut text = if !snapshot.auto_compaction_enabled {
            "Auto-compaction is off.".to_string()
        } else {
            match snapshot.auto_compact_window {
                Some(window) if window > snapshot.compaction_threshold => format!(
                    "Auto-compaction runs at {threshold} tokens for {label} ({} requested; capped by the model's {} window).",
                    format_tokens(window),
                    format_tokens(snapshot.model.context_window)
                ),
                Some(_) => format!("Auto-compaction runs at {threshold} tokens for {label}."),
                None => format!(
                    "Auto-compaction runs at {threshold} tokens for {label} (auto: the {} window minus room for the response).",
                    format_tokens(snapshot.model.context_window)
                ),
            }
        };
        if arg.is_empty() {
            text.push_str(" Change it with /autocompact <size> (100k–1M), auto, off, or on.");
        }
        self.notice(&text);
        if let Err(err) = saved {
            self.error(&format!("The change applies to this session but could not be saved: {err:#}"));
        }
        self.refresh_footer();
        Ok(())
    }

    /// `/cache [long|short]`: change how long the prompt cache lasts, saving the choice to the
    /// global settings.
    fn cache_retention(&mut self, args: &str) -> Result<()> {
        let arg = args.trim();
        let saved = if arg.is_empty() {
            Ok(())
        } else {
            let retention: CacheRetention = arg.parse()?;
            self.agent.set_cache_retention(retention);
            Settings::save_cache_retention(retention)
        };

        let snapshot = self.agent.snapshot();
        let mut text = match snapshot.cache_retention {
            CacheRetention::Long => "The prompt cache lasts an hour after each use; writes cost 2x the input price.",
            CacheRetention::Short => {
                "The prompt cache lasts 5 minutes after each use; writes cost 1.25x the input price."
            }
        }
        .to_string();
        if !snapshot.model.cache_control {
            text.push_str(&format!(" {} does not use it.", self.agent.registry().label(&snapshot.model)));
        }
        if arg.is_empty() {
            text.push_str(" Change it with /cache long or /cache short.");
        }
        self.notice(&text);
        if let Err(err) = saved {
            self.error(&format!("The change applies to this session but could not be saved: {err:#}"));
        }
        Ok(())
    }

    /// `/budget [provider]`: ask the provider (by default the current model's) for its budget.
    fn check_budget(&mut self, args: &str) -> Result<()> {
        let registry = self.agent.registry();
        let provider = match args.trim() {
            "" => self.agent.model().provider,
            name => name.to_string(),
        };
        let model = registry.provider_model(&provider).cloned().ok_or_else(|| {
            anyhow::anyhow!("Unknown provider '{provider}' (configured: {})", registry.providers().join(", "))
        })?;
        self.notice = Some(format!("Checking {provider}'s budget…"));
        let (client, tx) = (self.agent.http_client().clone(), self.app_tx.clone());
        tokio::spawn(async move {
            let result = crate::budget::fetch(&client, &model).await;
            let _ = tx.send(AppMsg::Budget(provider, result));
        });
        Ok(())
    }

    fn show_budget(&mut self, provider: &str, budget: &crate::budget::Budget) {
        let mut rows = vec![("spent", format!("${:.2}", budget.spend))];
        match budget.max_budget {
            Some(cap) => {
                let period = budget.duration.as_deref().map(|d| format!(" per {d}")).unwrap_or_default();
                rows.push(("cap", format!("${cap:.2}{period}")));
            }
            None => rows.push(("cap", "none".into())),
        }
        if let Some(remaining) = budget.remaining {
            let share =
                budget.max_budget.filter(|cap| *cap > 0.0).map(|cap| format!(" ({:.0}%)", remaining / cap * 100.0));
            rows.push(("left", format!("${remaining:.2}{}", share.unwrap_or_default())));
        }
        if let Some(reset) = &budget.reset_at {
            rows.push(("resets", reset.clone()));
        }
        let mut lines = vec![Line::plain(bold(&format!("Budget ({provider})")))];
        for (key, value) in rows {
            lines.push(Line::indented(format!("{GRAY}{key:<9}{RESET}{value}"), "  ", "           "));
        }
        self.gap();
        self.commit(lines);
    }

    /// `/sync-models <provider>`: add the models the provider's server offers to models.json.
    fn sync_models(&mut self, args: &str) -> Result<()> {
        let provider = args.trim();
        if provider.is_empty() || provider.contains(char::is_whitespace) {
            bail!("Usage: /sync-models <provider> (configured: {})", self.agent.registry().providers().join(", "));
        }
        self.spawn_model_sync(provider, SyncTrigger::Requested);
        Ok(())
    }

    /// Add the models `provider`'s server offers to models.json in the background; the result
    /// arrives as `AppMsg::ModelsSynced`.
    fn spawn_model_sync(&mut self, provider: &str, trigger: SyncTrigger) {
        if trigger == SyncTrigger::Requested {
            self.notice = Some(format!("Listing the models {provider} offers…"));
        }
        self.synced_providers.insert(provider.to_string());
        let registry = self.agent.registry();
        let (client, tx, provider) = (self.agent.http_client().clone(), self.app_tx.clone(), provider.to_string());
        tokio::spawn(async move {
            let result = crate::model_sync::sync(&client, &registry, &provider).await;
            let _ = tx.send(AppMsg::ModelsSynced { provider, trigger, result });
        });
    }

    /// Sync, in the background, each models.json provider with credentials that has not been
    /// synced this session, so the model selector offers models a gateway gained since `/login`.
    /// The built-in Anthropic models are a curated list and are not synced.
    fn sync_providers_in_background(&mut self) {
        let registry = self.agent.registry();
        let providers: Vec<String> = registry
            .providers()
            .into_iter()
            .filter(|provider| *provider != "anthropic" && !self.synced_providers.contains(*provider))
            .filter(|provider| registry.provider_model(provider).is_some_and(has_credentials))
            .map(str::to_string)
            .collect();
        for provider in providers {
            self.spawn_model_sync(&provider, SyncTrigger::Background);
        }
    }

    fn finish_model_sync(&mut self, provider: &str, trigger: SyncTrigger, result: Result<SyncReport>) {
        let background = trigger == SyncTrigger::Background;
        if background && result.as_ref().is_ok_and(|report| report.added.is_empty()) {
            return;
        }
        if !background {
            self.notice = None;
        }
        match result.and_then(|report| Ok((report, self.agent.registry().reload()?))) {
            Ok((report, registry)) => {
                self.agent.set_registry(registry);
                self.refresh_model_selector();
                // A background sync interrupts only to announce new models.
                let report = if background { SyncReport { unlisted: Vec::new(), ..report } } else { report };
                self.notice(&report.describe(provider));
                // Still on a model without a key: offer the models that can be used now.
                let usable = !self.agent.registry().available().is_empty();
                if self.overlay.is_none() && usable && !has_credentials(&self.agent.model()) {
                    self.open_model_selector();
                }
            }
            Err(err) if background => self.notice = Some(format!("Could not refresh {provider}'s models: {err:#}")),
            Err(err) => self.error(&format!("Could not sync {provider}'s models: {err:#}")),
        }
        self.refresh_footer();
    }

    /// `/login <provider>`: ask for the base URL and API key, check the key, and save it.
    fn start_login(&mut self, args: &str) {
        let registry = self.agent.registry();
        let provider = args.trim();
        if provider.is_empty() || provider.contains(char::is_whitespace) {
            self.error(&format!("Usage: /login <provider> (configured: {})", registry.providers().join(", ")));
            return;
        }
        let existing = registry.provider_model(provider).cloned();
        let previous_url = existing.as_ref().map(|model| model.base_url.clone());
        let title = if existing.is_some() {
            format!("Base URL for {provider}")
        } else {
            format!("Base URL for {provider} (new provider)")
        };
        let prompt =
            TextPrompt::new(title, previous_url.as_deref().unwrap_or(""), false, "enter continue · esc cancel");
        self.overlay = Some(Overlay::Login(Box::new(Login {
            provider: provider.to_string(),
            template: existing.unwrap_or_else(|| Model::connection(provider, "")),
            previous_url,
            base_url: None,
            prompt,
        })));
    }

    fn on_login_key(&mut self, key: KeyEvent) {
        let Some(Overlay::Login(login)) = &mut self.overlay else { return };
        let value = match login.prompt.handle_key(key) {
            PromptAction::None => return,
            PromptAction::Cancel => {
                self.overlay = None;
                self.notice = Some("Login cancelled.".into());
                return;
            }
            PromptAction::Submit(value) => value,
        };
        if login.base_url.is_none() {
            let url = value.trim_end_matches('/');
            let host = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"));
            if host.is_none_or(str::is_empty) {
                login.prompt.set_error("Enter a URL starting with https:// or http://");
                return;
            }
            login.base_url = Some(url.to_string());
            login.prompt = TextPrompt::new(
                format!("API key for {}", login.provider),
                "",
                true,
                "paste or type the key · enter check and save · esc cancel",
            );
            return;
        }
        if value.is_empty() {
            login.prompt.set_error("Enter the API key");
            return;
        }

        let Some(Overlay::Login(login)) = self.overlay.take() else { return };
        let Login { provider, mut template, previous_url, base_url, .. } = *login;
        let base_url = base_url.expect("the base URL step comes first");
        template.base_url = base_url.clone();
        let save_url = (previous_url.as_deref() != Some(base_url.as_str())).then(|| base_url.clone());
        self.notice = Some(format!("Checking the key with {base_url}…"));
        self.checking_logins += 1;
        let (client, tx) = (self.agent.http_client().clone(), self.app_tx.clone());
        tokio::spawn(async move {
            let check = crate::provider::check_credentials(&client, &template, &value).await;
            let login = CheckedLogin { provider, base_url, save_url, key: value, check };
            let _ = tx.send(AppMsg::LoginChecked(Box::new(login)));
        });
    }

    /// Save a checked login to auth.json and models.json and start using it.
    fn finish_login(&mut self, login: CheckedLogin) {
        self.checking_logins -= 1;
        self.notice = None;
        let outcome = match &login.check {
            CredentialCheck::Rejected(message) => {
                self.error(&format!("{} rejected the key: {message}. Nothing was saved.", login.provider));
                return;
            }
            CredentialCheck::Accepted(count) => format!("the server lists {count} models"),
            CredentialCheck::Unverified(reason) => format!("the key could not be verified ({reason})"),
        };
        let saved = crate::auth::login(
            &auth_path(),
            &models_path(),
            &self.agent.registry(),
            &login.provider,
            &login.key,
            login.save_url.as_deref(),
        );
        let registry = match saved {
            Ok(registry) => registry,
            Err(err) => {
                self.error(&format!("Could not save the login: {err:#}"));
                return;
            }
        };
        let configured = registry.all().iter().any(|model| model.provider == login.provider);
        // A new provider whose server lists models gets them added right away.
        let sync = !configured && matches!(login.check, CredentialCheck::Accepted(count) if count > 0);
        // Without a usable model, start using the provider just logged in to.
        let replacement = (!has_credentials(&self.agent.model()))
            .then(|| registry.available().into_iter().find(|model| model.provider == login.provider).cloned())
            .flatten();
        self.agent.set_registry(registry);
        let switched = replacement.and_then(|model| {
            let label = self.agent.registry().label(&model);
            self.agent.set_model(model).ok().map(|()| label)
        });
        let mut text = format!(
            "Logged in to {} at {}: {outcome}. The key is saved in {}.",
            login.provider,
            login.base_url,
            crate::util::tildify(&auth_path())
        );
        if !configured && !sync {
            text.push_str(&format!(
                " No models are configured for this provider yet; run /sync-models {} to add the ones it offers.",
                login.provider
            ));
        }
        if let Some(label) = switched {
            text.push_str(&format!(" Now using {label}."));
        }
        match login.check {
            CredentialCheck::Accepted(_) => self.notice(&text),
            _ => self.warning(&text),
        }
        if sync {
            self.spawn_model_sync(&login.provider, SyncTrigger::Requested);
        }
        self.refresh_footer();
    }

    /// `/logout [provider]`: delete the API keys saved by `/login`, for one provider or all of
    /// them, and stop using them in this session.
    fn logout(&mut self, args: &str) -> Result<()> {
        let provider = Some(args.trim()).filter(|name| !name.is_empty());
        if provider.is_some_and(|name| name.contains(char::is_whitespace)) {
            bail!("Usage: /logout [provider]");
        }
        // A run holds the key for its requests, and a login being checked would save its key again.
        self.agent.ensure_idle()?;
        if self.checking_logins > 0 {
            bail!("a login is still being checked; try again when it finishes");
        }

        let logout = crate::auth::logout(&auth_path(), &models_path(), &self.agent.registry(), provider)
            .context("Not logged out; the saved keys are unchanged")?;
        let remaining = remaining_keys(&logout.registry, provider);
        self.agent.set_registry(logout.registry);

        let path = crate::util::tildify(&auth_path());
        let mut text = match (logout.removed.is_empty(), provider) {
            (false, _) => format!("Logged out of {}: deleted from {path}.", logout.removed.join(", ")),
            (true, Some(name)) => format!("No API key is saved for {name} in {path}."),
            (true, None) => format!("No API keys are saved in {path}."),
        };
        if let Some(name) = logout.forgotten_override {
            text.push_str(&format!(" Stopped using the --api-key key for {name}."));
        }
        let model = self.agent.model();
        if !has_credentials(&model) {
            text.push_str(&format!(" Use /login {} to add a key", model.provider));
            let others = !self.agent.registry().available().is_empty();
            text.push_str(if others { ", or /model to choose another model." } else { "." });
        }
        self.notice(&text);
        if !remaining.is_empty() {
            self.warning(&format!(
                "viper can still use keys set outside /login: {}. Remove them from the environment or models.json to \
                 stop using them.",
                remaining.join(", ")
            ));
        }
        if let Some(err) = logout.models_error {
            self.warning(&format!("could not check for keys set in the environment or models.json: {err:#}"));
        }
        self.refresh_footer();
        Ok(())
    }

    fn show_session(&mut self) {
        let stats = self.agent.stats();
        let mut lines = vec![Line::plain(bold("Session"))];
        let file = stats.session_file.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(not saved)".into());
        let rows = [
            ("id", stats.session_id.clone()),
            ("file", file),
            ("name", self.agent.session_name().unwrap_or_else(|| "-".into())),
            (
                "messages",
                format!(
                    "{} user, {} assistant, {} tool results",
                    stats.user_messages, stats.assistant_messages, stats.tool_results
                ),
            ),
            (
                "context",
                format!("{} of {} tokens", format_tokens(stats.context_tokens), format_tokens(stats.context_window)),
            ),
            (
                "tokens",
                format!(
                    "{} in, {} out, {} cache read, {} cache write",
                    format_tokens(stats.tokens.input),
                    format_tokens(stats.tokens.output),
                    format_tokens(stats.tokens.cache_read),
                    format_tokens(stats.tokens.cache_write)
                ),
            ),
            ("cost", format!("${:.4}", stats.cost)),
        ];
        for (key, value) in rows {
            lines.push(Line::indented(format!("{GRAY}{key:<9}{RESET}{value}"), "  ", "           "));
        }
        self.gap();
        self.commit(lines);
    }

    /// Switch to a model the user chose and make it the default for new sessions.
    fn apply_model(&mut self, model: crate::config::Model) -> Result<()> {
        let key = model.key();
        let label = self.agent.registry().label(&model);
        self.agent.set_model(model)?;
        self.notice(&format!("Model: {label}"));
        if let Err(err) = Settings::save_default_model(&key) {
            self.error(&format!("Could not save the default model: {err:#}"));
        }
        self.refresh_footer();
        Ok(())
    }

    /// Set a thinking level the user chose and make it the default for new sessions. The
    /// requested level is saved, so a model supporting more than the current one gets it.
    fn apply_thinking(&mut self, level: ThinkingLevel) -> Result<()> {
        let applied = self.agent.set_thinking(level)?;
        self.notice(&format!("Thinking level: {applied}"));
        self.save_default_thinking(level);
        self.refresh_footer();
        Ok(())
    }

    fn save_default_thinking(&mut self, level: ThinkingLevel) {
        if let Err(err) = Settings::save_default_thinking_level(level) {
            self.error(&format!("Could not save the default thinking level: {err:#}"));
        }
    }

    fn open_model_selector(&mut self) {
        let (items, models, initial) = self.model_selector_entries();
        self.overlay =
            Some(Overlay::Model(Selector::new("Model", items, initial, "↑↓ select · enter use · esc cancel"), models));
        self.sync_providers_in_background();
    }

    /// Show the current models in the open model selector, keeping its filter and selection.
    fn refresh_model_selector(&mut self) {
        if !matches!(self.overlay, Some(Overlay::Model(..))) {
            return;
        }
        let (items, models, _) = self.model_selector_entries();
        if let Some(Overlay::Model(selector, shown)) = &mut self.overlay {
            selector.set_items(items);
            *shown = models;
        }
    }

    /// The model selector's items, the models they stand for, and the current model's index.
    fn model_selector_entries(&self) -> (Vec<Item>, Vec<crate::config::Model>, usize) {
        let current = self.agent.model().key();
        // Models without credentials are listed only when nothing is usable, to explain why.
        let registry = &self.agent.registry();
        let available: Vec<&crate::config::Model> = registry.available();
        let models: Vec<crate::config::Model> =
            if available.is_empty() { registry.all().to_vec() } else { available.into_iter().cloned().collect() };
        // Names in one column, then provider, window, and prices, aligned; the full id stays
        // searchable.
        let width = models.iter().map(|m| visible_width(&m.name)).max().unwrap_or(0).min(40);
        let provider_width = models.iter().map(|m| visible_width(&m.provider)).max().unwrap_or(0);
        let window = |m: &crate::config::Model| format!("{} ctx", format_tokens(m.context_window));
        let window_width = models.iter().map(|m| window(m).len()).max().unwrap_or(0);
        let items = models
            .iter()
            .map(|m| {
                let mut detail = format!("{:<provider_width$} · {:<window_width$}", m.provider, window(m));
                if let Some(prices) = format_prices(&m.cost) {
                    detail.push_str(&format!(" · {prices}"));
                }
                if !has_credentials(m) {
                    detail.push_str(" · no credentials");
                }
                Item { label: format!("{:<width$}", m.name), detail: detail.trim_end().to_string(), keywords: m.key() }
            })
            .collect();
        let initial = models.iter().position(|m| m.key() == current).unwrap_or(0);
        (items, models, initial)
    }

    fn open_thinking_selector(&mut self) {
        let model = self.agent.model();
        if model.thinking_levels.is_empty() {
            self.notice = Some("This model has no thinking levels.".into());
            return;
        }
        let levels = model.thinking_levels.clone();
        let items = levels.iter().map(|l| Item { label: l.to_string(), ..Default::default() }).collect();
        let initial = levels.iter().position(|l| *l == self.agent.thinking()).unwrap_or(0);
        self.overlay =
            Some(Overlay::Thinking(Selector::new("Thinking level", items, initial, "enter use · esc cancel"), levels));
    }

    fn open_session_selector(&mut self) {
        let sessions = crate::session::list_sessions(self.agent.cwd());
        if sessions.is_empty() {
            self.notice = Some("No saved sessions for this directory.".into());
            return;
        }
        let items = sessions.iter().map(session_item).collect();
        let paths = sessions.into_iter().map(|s| s.path).collect();
        self.overlay =
            Some(Overlay::Session(Selector::new("Resume session", items, 0, "enter resume · esc cancel"), paths));
    }

    fn on_overlay_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(overlay) = &mut self.overlay else { return Ok(()) };
        let selector = match overlay {
            Overlay::Model(s, _) | Overlay::Thinking(s, _) | Overlay::Session(s, _) => s,
            Overlay::Login(_) => {
                self.on_login_key(key);
                return Ok(());
            }
        };
        let index = match selector.handle_key(key) {
            SelectAction::None => return Ok(()),
            SelectAction::Cancel => {
                self.overlay = None;
                return Ok(());
            }
            SelectAction::Choose(index) => index,
        };
        match self.overlay.take().expect("overlay checked above") {
            Overlay::Login(_) => unreachable!("login keys are handled above"),
            Overlay::Model(_, mut models) => self.apply_model(models.swap_remove(index))?,
            Overlay::Thinking(_, levels) => self.apply_thinking(levels[index])?,
            Overlay::Session(_, paths) => {
                let warnings = self.agent.switch_session(&paths[index])?;
                self.notice(&format!("Resumed {}", paths[index].display()));
                for warning in warnings {
                    self.error(&warning);
                }
                let lines = render::transcript_lines(
                    &self.agent.session_messages(),
                    self.hide_thinking,
                    self.tool_max_lines(),
                    self.width(),
                );
                self.commit(lines);
                self.refresh_footer();
            }
        }
        Ok(())
    }

    fn welcome(&mut self, warnings: &[String]) {
        let setup = self.agent.setup();
        let model = self.agent.model();
        let mut lines = vec![Line::plain(format!(
            "{BOLD}{CYAN}viper{RESET} {GRAY}v{}{RESET}  {} {GRAY}· {}{RESET}",
            env!("CARGO_PKG_VERSION"),
            model.name,
            model.provider
        ))];
        if !setup.context_files.is_empty() {
            let files: Vec<String> = setup.context_files.iter().map(|f| crate::util::tildify(&f.path)).collect();
            lines.push(Line::indented(dim(&format!("context: {}", files.join(", "))), "", "  "));
        }
        if !setup.skills.is_empty() {
            let names: Vec<&str> = setup.skills.iter().map(|s| s.name.as_str()).collect();
            lines.push(Line::indented(dim(&format!("skills: {}", names.join(", "))), "", "  "));
        }
        let mut problems: Vec<String> = warnings.to_vec();
        problems.extend(setup.skill_warnings.iter().cloned());
        for problem in problems {
            lines.push(Line::indented(paint(YELLOW, &format!("warning: {problem}")), "", "  "));
        }
        lines.push(Line::plain(dim("esc interrupt · shift+tab thinking · ctrl+l model")));
        self.commit(lines);
    }
}

/// The keys `registry` can use, as `provider (source)`, for `provider` or for every provider.
/// After a logout these are the ones set in the environment or models.json, which `/logout` leaves
/// alone.
fn remaining_keys(registry: &ModelRegistry, provider: Option<&str>) -> Vec<String> {
    registry
        .providers()
        .into_iter()
        .filter(|name| provider.is_none_or(|provider| provider == *name))
        .filter_map(|name| registry.provider_model(name))
        .filter(|model| has_credentials(model))
        .filter_map(|model| Some(format!("{} ({})", model.provider, model.api_key.as_ref()?.describe())))
        .collect()
}

/// The last lines of a running command's output, under its header.
fn push_output_tail(lines: &mut Vec<String>, output: &str, width: usize) {
    let tail: Vec<&str> = output.lines().rev().take(5).collect();
    for (i, line) in tail.iter().rev().enumerate() {
        let prefix = if i == 0 { render::BODY_FIRST } else { render::BODY_REST };
        lines.push(truncate(&format!("{prefix}{}", dim(&sanitize(line))), width));
    }
}

fn session_item(summary: &crate::session::SessionSummary) -> Item {
    let title = summary.name.clone().unwrap_or_else(|| summary.first_message.replace('\n', " "));
    let title = if title.trim().is_empty() { "(empty)".to_string() } else { title };
    Item {
        label: truncate(&sanitize(&title), 60),
        detail: format!("{} · {} messages", relative_time(summary.modified), summary.message_count),
        ..Default::default()
    }
}

/// How often a long-running session checks for a newer release.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Check for a newer release now and then periodically, reporting the first news. A check that
/// cannot reach GitHub is retried at the next interval.
fn spawn_update_checks(client: reqwest::Client, install: bool, tx: mpsc::UnboundedSender<AppMsg>) {
    tokio::spawn(async move {
        loop {
            if let Ok(outcome) = crate::update::check(&client, install).await
                && !matches!(outcome, crate::update::Outcome::UpToDate)
            {
                let _ = tx.send(AppMsg::Update(outcome));
                return;
            }
            tokio::time::sleep(UPDATE_CHECK_INTERVAL).await;
        }
    });
}

/// Run the interactive UI until the user exits.
pub async fn run(
    agent: Agent,
    mut events: mpsc::UnboundedReceiver<AgentEvent>,
    initial: Vec<Vec<ContentBlock>>,
    warnings: Vec<String>,
) -> Result<ExitCode> {
    let guard = TerminalGuard::enter().context("could not set up the terminal")?;
    let (app_tx, mut app_rx) = mpsc::unbounded_channel();
    if crate::update::enabled() {
        crate::update::remove_old_exe();
        let install = agent.setup().settings.auto_update;
        spawn_update_checks(agent.http_client().clone(), install, app_tx.clone());
    }
    let mut app = App::new(agent.clone(), guard, app_tx);
    app.welcome(&warnings);
    let history = agent.session_messages();
    if !history.is_empty() {
        let lines = render::transcript_lines(&history, app.hide_thinking, app.tool_max_lines(), app.width());
        app.commit(lines);
        app.notice("Resumed session.");
    }
    for (i, content) in initial.into_iter().enumerate() {
        let content = match crate::modes::expand_skill(&agent, content) {
            Ok(content) => content,
            Err(err) => {
                app.error(&format!("{err:#}"));
                continue;
            }
        };
        let queue = if i == 0 { None } else { Some(QueueMode::FollowUp) };
        if let Err(err) = agent.prompt(content, queue) {
            app.error(&format!("{err:#}"));
        }
    }

    let mut terminal_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The cache expires while nothing happens on screen, so check for that on a timer.
    let mut stale_cache_check = tokio::time::interval(Duration::from_secs(1));
    stale_cache_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    loop {
        if dirty {
            app.draw()?;
            dirty = false;
        }
        if app.quit {
            break;
        }
        tokio::select! {
            event = terminal_events.next() => match event {
                Some(Ok(event)) => {
                    app.on_terminal(event)?;
                    dirty = true;
                }
                Some(Err(err)) => return Err(err).context("terminal input failed"),
                None => break,
            },
            Some(event) = events.recv() => {
                app.on_agent(event);
                while let Ok(event) = events.try_recv() {
                    app.on_agent(event);
                }
                dirty = true;
            }
            Some(msg) = app_rx.recv() => {
                app.on_app(msg);
                dirty = true;
            }
            _ = tick.tick() => {
                if app.animating() || app.status.is_some() {
                    app.spinner += 1;
                    dirty = true;
                }
            }
            _ = stale_cache_check.tick() => {
                if app.refresh_stale_cache_hint() {
                    dirty = true;
                }
            }
        }
    }

    if agent.busy().is_some() {
        agent.abort();
        let _ = tokio::time::timeout(Duration::from_secs(3), agent.wait_idle()).await;
    }
    app.screen.clear()?;
    let session_path = agent.session_path().filter(|p| p.exists());
    drop(app);
    if let Some(path) = session_path {
        println!("{GRAY}Session saved to {}{RESET}", crate::util::tildify(&path));
        println!("{GRAY}Continue with: viper -c{RESET}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Let the user pick a saved session before starting (`viper --resume`).
pub async fn pick_session(cwd: &Path) -> Result<Option<PathBuf>> {
    let sessions = crate::session::list_sessions(cwd);
    if sessions.is_empty() {
        eprintln!("No saved sessions for {}", cwd.display());
        return Ok(None);
    }
    let _guard = TerminalGuard::enter()?;
    let mut screen = Screen::new();
    let items = sessions.iter().map(session_item).collect();
    let mut selector = Selector::new("Resume session", items, 0, "↑↓ select · enter resume · esc cancel");
    let mut events = EventStream::new();
    let choice = loop {
        screen.draw(&[], &selector.render(terminal::size().0), None)?;
        match events.next().await {
            Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => match selector.handle_key(key) {
                SelectAction::None => {}
                SelectAction::Cancel => break None,
                SelectAction::Choose(index) => break Some(sessions[index].path.clone()),
            },
            Some(Ok(_)) => {}
            Some(Err(err)) => return Err(err.into()),
            None => break None,
        }
    };
    screen.clear()?;
    Ok(choice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_model_prices() {
        let cost = |input, output| crate::config::ModelCost { input, output, ..Default::default() };
        assert_eq!(format_prices(&cost(4.0, 20.0)).as_deref(), Some("$4 in · $20 out /1M"));
        assert_eq!(format_prices(&cost(0.15, 0.528)).as_deref(), Some("$0.15 in · $0.53 out /1M"));
        assert_eq!(format_prices(&cost(2.5, 10.0)).as_deref(), Some("$2.5 in · $10 out /1M"));
        assert_eq!(format_prices(&cost(0.0, 0.0)), None);

        let haiku = crate::config::builtin_anthropic_models().into_iter().find(|m| m.id == "claude-haiku-5-5").unwrap();
        assert_eq!(format_prices(&haiku.cost).as_deref(), Some("$0.1 in · $0.5 out /1M ($0.5 · $2.5 over 100K)"));
    }

    #[test]
    fn describes_an_expired_cache() {
        let stale = crate::prompt_cache::StaleCache {
            idle: Duration::from_secs(720),
            tokens: 401_000,
            rewrite_cost: 2.0,
            cached_cost: 0.08,
        };
        assert_eq!(
            stale_cache_hint(&stale),
            "Cache expired: your next message re-sends 401k tokens for ~$2.00 ($0.08 cached) · /compact to shrink"
        );
    }

    #[test]
    fn history_keeps_collapsed_pastes() {
        let mut editor = Editor::default();
        editor.insert("fix ");
        editor.insert_paste("error\n".repeat(20));
        let draft = editor.snapshot();
        let mut lines = vec![history_line(&Draft::plain("plain")).unwrap(), history_line(&draft).unwrap()];
        assert_eq!(lines[0], r#""plain""#);
        // A paste that no longer fits its text is dropped rather than recalled wrongly.
        let mut broken = draft.clone();
        broken.pastes[0].range.end += 100;
        lines.push(history_line(&broken).unwrap());
        lines.push("not json".into());
        assert_eq!(parse_history(&lines.join("\n")), vec![Draft::plain("plain"), draft]);
    }

    #[test]
    fn logout_reports_keys_it_does_not_manage() {
        use crate::config::ConfigValue;
        let model = |provider: &str, api_key| Model { api_key, ..Model::connection(provider, "http://unused") };
        let registry = ModelRegistry::from_models(vec![
            model("command", Some(ConfigValue::Command("pass show gw".into()))),
            model("literal", Some(ConfigValue::Literal("sk-secret".into()))),
            model("logged-out", None),
            model("unset", Some(ConfigValue::Env("VIPER_TEST_UNSET_KEY".into()))),
        ]);
        assert_eq!(remaining_keys(&registry, None), ["command (!pass show gw)", "literal (literal key)"]);
        assert_eq!(remaining_keys(&registry, Some("literal")), ["literal (literal key)"]);
        assert_eq!(remaining_keys(&registry, Some("logged-out")), Vec::<String>::new());
    }

    fn pasted_message() -> (String, UserMessage) {
        let pasted = "line\n".repeat(30);
        let text = format!("look at {pasted}please");
        let start = "look at ".len();
        let span = start..start + pasted.len();
        let pastes = vec![span];
        (text.clone(), UserMessage { pastes, ..UserMessage::new(vec![ContentBlock::text(text)]) })
    }

    #[test]
    fn transcript_collapses_pastes() {
        let (_, user) = pasted_message();
        let lines: Vec<String> =
            render::user_lines(&user).into_iter().map(|line| crate::util::strip_ansi(&line.text)).collect();
        assert_eq!(lines, vec!["look at [pasted 30 lines]please"]);
    }

    #[test]
    fn queued_messages_return_collapsed_without_attachments() {
        let (text, mut user) = pasted_message();
        let file = std::env::temp_dir().join(format!("viper-queued-{}.txt", uuid::Uuid::new_v4().simple()));
        std::fs::write(&file, "contents").unwrap();
        user.content.push(crate::mentions::attach(&file, "notes.txt", crate::images::max_encoded_bytes(None)).unwrap());
        std::fs::remove_file(&file).unwrap();
        let draft = queued_draft(&user);
        assert_eq!(draft.text, "look at [pasted 30 lines]please");
        assert_eq!(draft.expanded(), text);
    }

    #[test]
    fn formats_token_counts() {
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(4_500), "4.5k");
        assert_eq!(format_tokens(12_345), "12k");
        assert_eq!(format_tokens(1_000_000), "1M");
        assert_eq!(format_tokens(128_000), "128k");
    }
}
