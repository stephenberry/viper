//! Helpers shared by the tools that list paths or matches: `grep`, `find`, and `ls`.

use std::path::Path;
use std::time::{Duration, Instant};

use globset::GlobMatcher;
use tokio_util::sync::CancellationToken;

use super::truncate::{DEFAULT_MAX_BYTES, format_size, truncate_head};

/// How long a `grep` or `find` walk runs before it stops and returns what it found, so a search
/// pointed at `/` or a home directory cannot stall the agent.
pub(super) const WALK_TIME_LIMIT: Duration = Duration::from_secs(30);

/// Build a walker over `root` that respects ignore files, includes dotfiles, skips `.git`, and
/// stays on `root`'s filesystem (no network mounts, `/proc`, or other volumes).
pub(super) fn walker(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .same_file_system(true)
        .filter_entry(|entry| entry.file_name() != ".git")
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
}

/// Ends a directory walk when the agent is interrupted or the time limit passes.
pub(super) struct WalkBudget {
    cancel: CancellationToken,
    limit: Duration,
    deadline: Instant,
}

impl WalkBudget {
    pub fn new(cancel: CancellationToken, limit: Duration) -> WalkBudget {
        WalkBudget { cancel, limit, deadline: Instant::now() + limit }
    }

    /// Fails when the agent was interrupted; `Ok(true)` once the time limit has passed.
    pub fn exhausted(&self) -> anyhow::Result<bool> {
        if self.cancel.is_cancelled() {
            anyhow::bail!("Operation aborted");
        }
        Ok(Instant::now() >= self.deadline)
    }

    /// The note for a walk that ran out of time.
    pub fn exhausted_note(&self) -> String {
        format!("Search stopped after {}s, so results are incomplete. Search a narrower path", self.limit.as_secs())
    }
}

/// A glob that matches file names, or relative paths when the pattern contains `/`.
pub(super) struct GlobFilter {
    matcher: GlobMatcher,
    match_path: bool,
}

impl GlobFilter {
    pub fn new(pattern: &str) -> anyhow::Result<GlobFilter> {
        let glob = globset::GlobBuilder::new(pattern)
            .literal_separator(false)
            .build()
            .map_err(|err| anyhow::anyhow!("Invalid glob '{pattern}': {err}"))?;
        Ok(GlobFilter { matcher: glob.compile_matcher(), match_path: pattern.contains('/') })
    }

    pub fn matches(&self, relative: &Path) -> bool {
        if self.match_path {
            self.matcher.is_match(relative)
        } else {
            relative.file_name().is_some_and(|name| self.matcher.is_match(name))
        }
    }
}

/// Join listing lines, cut at the byte limit, and append the notes (plus one for the byte
/// limit when it was hit) in brackets.
pub(super) fn listing_text(lines: &[String], mut notes: Vec<String>) -> String {
    let truncation = truncate_head(&lines.join("\n"), usize::MAX, DEFAULT_MAX_BYTES);
    let mut text = truncation.content;
    if truncation.truncated {
        notes.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
    }
    append_notes(&mut text, &notes);
    text
}

/// The text for a search that found nothing, with any notes (such as running out of time).
pub(super) fn empty_text(message: &str, notes: &[String]) -> String {
    let mut text = message.to_string();
    append_notes(&mut text, notes);
    text
}

fn append_notes(text: &mut String, notes: &[String]) {
    if !notes.is_empty() {
        text.push_str(&format!("\n\n[{}]", notes.join(". ")));
    }
}
