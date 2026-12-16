use std::path::Path;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::listing::{GlobFilter, WALK_TIME_LIMIT, WalkBudget, empty_text, listing_text, walker};
use super::path::resolve_path;
use super::truncate::DEFAULT_MAX_BYTES;
use super::{Tool, ToolContext, ToolOutput, UpdateFn, parse_args};

pub struct FindTool;

const DEFAULT_LIMIT: usize = 1000;

#[derive(Deserialize)]
struct Args {
    pattern: String,
    path: Option<String>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for FindTool {
    fn name(&self) -> &'static str {
        "find"
    }

    fn description(&self) -> String {
        format!(
            "Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects \
             .gitignore and stays on one filesystem. Output is truncated to {DEFAULT_LIMIT} results or {}KB (whichever \
             is hit first). The search stops after {}s and returns what it found.",
            DEFAULT_MAX_BYTES / 1024,
            WALK_TIME_LIMIT.as_secs()
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob pattern to match files, e.g. '*.ts', '**/*.json', or 'src/**/*.spec.ts'"},
                "path": {"type": "string", "description": "Directory to search in (default: current directory)"},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum number of results (default: 1000)"}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    fn snippet(&self) -> &'static str {
        "Find files by glob pattern (respects .gitignore)"
    }

    fn guidelines(&self) -> &'static [&'static str] {
        &["Use find to locate files instead of running find or ls -R through bash."]
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value, _update: UpdateFn) -> anyhow::Result<ToolOutput> {
        let args: Args = parse_args("find", args)?;
        let root = resolve_path(args.path.as_deref().unwrap_or("."), &ctx.cwd);
        if !root.is_dir() {
            anyhow::bail!("Path not found or not a directory: {}", root.display());
        }
        let glob = GlobFilter::new(&args.pattern)?;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).max(1);
        let budget = WalkBudget::new(ctx.cancel.clone(), WALK_TIME_LIMIT);
        let found = tokio::task::spawn_blocking(move || search(&root, &glob, limit, budget)).await??;
        Ok(found.output(limit))
    }
}

struct Found {
    results: Vec<String>,
    limit_reached: bool,
    /// Set when the walk ran out of time; tells the model its results are partial.
    exhausted_note: Option<String>,
}

impl Found {
    fn output(self, limit: usize) -> ToolOutput {
        let mut notes = Vec::new();
        if self.limit_reached {
            notes.push(format!("{limit} results limit reached. Use limit={} for more, or refine pattern", limit * 2));
        }
        let details = json!({
            "count": self.results.len(),
            "limitReached": self.limit_reached,
            "timedOut": self.exhausted_note.is_some(),
        });
        notes.extend(self.exhausted_note);
        let text = if self.results.is_empty() {
            empty_text("No files found matching pattern", &notes)
        } else {
            listing_text(&self.results, notes)
        };
        ToolOutput::text(text).with_details(details)
    }
}

fn search(root: &Path, glob: &GlobFilter, limit: usize, budget: WalkBudget) -> anyhow::Result<Found> {
    let mut found = Found { results: Vec::new(), limit_reached: false, exhausted_note: None };
    for entry in walker(root) {
        if budget.exhausted()? {
            found.exhausted_note = Some(budget.exhausted_note());
            break;
        }
        let Ok(entry) = entry else { continue };
        let Ok(relative) = entry.path().strip_prefix(root) else { continue };
        if relative.as_os_str().is_empty() || !glob.matches(relative) {
            continue;
        }
        if found.results.len() >= limit {
            found.limit_reached = true;
            break;
        }
        let mut display = relative.to_string_lossy().replace('\\', "/");
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            display.push('/');
        }
        found.results.push(display);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::tools::tests_support::{context, noop};

    #[tokio::test]
    async fn matches_names_and_paths_respecting_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/nested/b.rs"), "").unwrap();
        std::fs::write(dir.path().join("ignored.rs"), "").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        let ctx = context(dir.path());
        let out = FindTool.execute(&ctx, json!({"pattern": "*.rs"}), noop()).await.unwrap();
        assert_eq!(crate::message::content_text(&out.content), "src/a.rs\nsrc/nested/b.rs");
        let out = FindTool.execute(&ctx, json!({"pattern": "src/*/b.rs"}), noop()).await.unwrap();
        assert_eq!(crate::message::content_text(&out.content), "src/nested/b.rs");
    }

    #[test]
    fn reports_a_walk_that_ran_out_of_time() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "").unwrap();
        let glob = GlobFilter::new("*.rs").unwrap();
        let budget = WalkBudget::new(CancellationToken::new(), Duration::ZERO);
        let out = search(dir.path(), &glob, DEFAULT_LIMIT, budget).unwrap().output(DEFAULT_LIMIT);
        assert_eq!(
            crate::message::content_text(&out.content),
            "No files found matching pattern\n\n[Search stopped after 0s, so results are incomplete. Search a narrower path]"
        );
        assert_eq!(out.details.unwrap()["timedOut"], true);
    }
}
