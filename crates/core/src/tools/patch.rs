use std::path::PathBuf;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use similar::TextDiff;

use crate::error::{HarnessError, Result};
use crate::hashline::{self, PosSpec};
use crate::tools::fs_tools::atomic_write;
use crate::tools::{append_diagnostics, parse_args, schema_of, Tool, ToolContext, ToolOutput};

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct PatchFileArgs {
    pub path: String,
    /// First line of the range: the anchor `read` printed for it (`12#AB`), or
    /// a bare line number (`12`).
    pub pos: String,
    /// Last line of the range, inclusive. Repeat the same line as `pos` for a
    /// one-line change.
    pub end: String,
    /// The new content, one entry per line, exactly as it should appear in the
    /// file. Pass `[]` to delete the range.
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct PatchArgs {
    /// One entry per change. The same path may appear more than once; every
    /// change is applied bottom-up against the same snapshot of that file.
    pub files: Vec<PatchFileArgs>,
    /// Validate and produce a diff without touching disk.
    pub dry_run: Option<bool>,
}

pub struct PatchTool;

#[async_trait]
impl Tool for PatchTool {
    fn name(&self) -> &str {
        "patch"
    }

    fn description(&self) -> String {
        "Change a file by line: {files: [{path, pos, end, lines}], dry_run?}. This is the \
         cheapest way to edit code you have just read - address the lines, do not retype \
         the old text.\n\
         - pos: first line of the range. Copy the anchor `read` printed for that line, \
         e.g. `12#AB` (the part before `|`).\n\
         - end: last line of the range, inclusive. Required; for a one-line change repeat \
         the same line.\n\
         - lines: the new content, one line per entry, exactly as it should appear in the \
         file - no `12#AB|` prefix from read and no diff markers. Pass `[]` to delete the \
         range.\n\
         - files: one entry per change; the same path may appear several times, so a \
         refactor that touches several places is one call.\n\
         Every change is validated against the file as it is on disk now, before anything \
         is written: a stale anchor rejects the whole call with E_STALE_ANCHOR and the \
         current anchor table, and nothing is written. Returns a unified diff per file, \
         the fresh anchors for what was written, and LSP diagnostics when available.\n\
         Example - replace lines 12-14 with two lines:\n\
         {\"files\":[{\"path\":\"src/a.rs\",\"pos\":\"12#AB\",\"end\":\"14#CD\",\"lines\":[\"fn a() {\",\"    b();\"]}]}\n\
         Example - insert one line after line 12 (repeat line 12, then add the new line):\n\
         {\"files\":[{\"path\":\"src/a.rs\",\"pos\":\"12#AB\",\"end\":\"12#AB\",\"lines\":[\"<line 12 exactly as read>\",\"// new line\"]}]}\n\
         Example - delete lines 12-14:\n\
         {\"files\":[{\"path\":\"src/a.rs\",\"pos\":\"12#AB\",\"end\":\"14#CD\",\"lines\":[]}]}"
            .to_string()
    }

    fn schema(&self) -> Value {
        schema_of::<PatchArgs>()
    }

    async fn run(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput> {
        let args: PatchArgs = parse_args(args)?;
        if args.files.is_empty() {
            return Err(HarnessError::tool("E_INVALID_PATCH", "files[] is empty"));
        }
        let dry_run = args.dry_run.unwrap_or(false);
        let prepared = prepare_files(ctx, &args.files)?;

        if prepared.iter().all(|file| !file.applied.changed) {
            return no_changes(ctx, &prepared, dry_run);
        }
        for file in prepared.iter().filter(|file| file.applied.changed) {
            ctx.noop.reset(&file.rel);
        }
        if dry_run {
            let mut content = String::from("dry_run: no files were written\n");
            for file in &prepared {
                content.push_str(&render(file));
            }
            let files: Vec<Value> = prepared
                .iter()
                .map(|file| {
                    json!({
                        "path": file.rel,
                        "changed": file.applied.changed,
                        "lines_added": file.applied.lines_added,
                        "lines_removed": file.applied.lines_removed,
                    })
                })
                .collect();
            return Ok(ToolOutput::ok(content).with_metadata(json!({
                "changed": true,
                "dry_run": true,
                "files": files,
            })));
        }

        // Every file is validated before any is written, and a file that changed
        // on disk since it was read aborts the whole call: a multi-file refactor
        // must not leave the workspace half-patched.
        for file in &prepared {
            let current = std::fs::read(&file.path)?;
            if current != file.raw {
                return Err(HarnessError::tool(
                    "E_STALE_SNAPSHOT",
                    format!(
                        "{} changed on disk after the snapshot was read; re-read it and retry",
                        file.rel
                    ),
                ));
            }
        }
        let mut content = String::new();
        let mut files: Vec<Value> = Vec::new();
        for file in prepared.iter().filter(|file| file.applied.changed) {
            let applied = &file.applied;
            let new_text = reconstruct(&applied.new_lines, applied.crlf, applied.trailing_newline);
            atomic_write(&file.path, new_text.as_bytes(), true)?;
            content.push_str(&render(file));
            let diagnostics = append_diagnostics(ctx, &file.path, &mut content).await;
            files.push(json!({
                "path": file.rel,
                "lines_added": applied.lines_added,
                "lines_removed": applied.lines_removed,
                "diagnostics": diagnostics,
            }));
        }
        Ok(ToolOutput::ok(content).with_metadata(json!({
            "changed": true,
            "dry_run": false,
            "files": files,
        })))
    }
}

/// One file of a prepared batch: read, decoded and validated, but not written.
struct PreparedFile {
    path: PathBuf,
    rel: String,
    raw: Vec<u8>,
    applied: Applied,
}

/// One change, resolved against the file's pre-edit snapshot.
#[derive(Debug, Clone)]
pub struct Change {
    pub pos: PosSpec,
    pub end: PosSpec,
    pub lines: Vec<String>,
}

impl Change {
    /// Parse one `files[]` entry. Nothing here needs the file: the range and
    /// the anchors are checked against the snapshot in `apply_changes`.
    pub fn from_args(args: &PatchFileArgs) -> Result<Self> {
        let pos = PosSpec::parse(&args.pos)
            .map_err(|e| HarnessError::tool("E_INVALID_PATCH", format!("invalid pos: {e}")))?;
        let end = PosSpec::parse(&args.end)
            .map_err(|e| HarnessError::tool("E_INVALID_PATCH", format!("invalid end: {e}")))?;
        Ok(Change {
            pos,
            end,
            lines: args.lines.clone(),
        })
    }
}

/// Group the entries of one call by path, keeping the order in which each path
/// first appeared. One path gives one file read, one anchor table and one
/// bottom-up application.
fn group(files: &[PatchFileArgs]) -> Vec<(&str, Vec<&PatchFileArgs>)> {
    let mut groups: Vec<(&str, Vec<&PatchFileArgs>)> = Vec::new();
    for file in files {
        match groups
            .iter_mut()
            .find(|(path, _)| *path == file.path.as_str())
        {
            Some((_, items)) => items.push(file),
            None => groups.push((file.path.as_str(), vec![file])),
        }
    }
    groups
}

/// Read and validate every file of the call. Nothing touches disk here, which is
/// what makes a batch all-or-nothing.
fn prepare_files(ctx: &ToolContext, files: &[PatchFileArgs]) -> Result<Vec<PreparedFile>> {
    let width = ctx.config.edit.anchor_width;
    let mut prepared = Vec::new();
    for (path_arg, items) in group(files) {
        if let Some(max) = ctx.config.edit.max_ops_per_call {
            if items.len() > max {
                return Err(HarnessError::tool(
                    "E_INVALID_PATCH",
                    format!(
                        "{path_arg}: {} changes supplied but edit.max_ops_per_call={max}; send at \
                         most {max} change(s) per file",
                        items.len()
                    ),
                ));
            }
        }
        let path = ctx.resolver.resolve_existing(path_arg)?;
        let rel = ctx.rel(&path);
        if path.is_dir() {
            return Err(HarnessError::tool(
                "E_IS_DIR",
                format!("{rel} is a directory"),
            ));
        }
        let raw = std::fs::read(&path)?;
        if crate::tools::fs_tools::is_binary(&raw) {
            return Err(HarnessError::tool(
                "E_BINARY",
                format!("refusing to edit binary file {rel}"),
            ));
        }
        let original = std::str::from_utf8(&raw).map_err(|_| {
            // `is_binary` already rejects invalid UTF-8; keep this explicit so
            // the edit path never turns undecodable bytes into replacement
            // characters.
            HarnessError::tool("E_BINARY", format!("refusing to edit non-UTF-8 file {rel}"))
        })?;
        let mut changes = Vec::with_capacity(items.len());
        for item in items {
            changes.push(Change::from_args(item)?);
        }
        let applied = apply_changes(original, &changes, width)?;
        prepared.push(PreparedFile {
            path,
            rel,
            raw,
            applied,
        });
    }
    Ok(prepared)
}

/// Diff plus the anchors the next patch can address, tagged with the file it
/// belongs to.
fn render(file: &PreparedFile) -> String {
    let applied = &file.applied;
    if !applied.changed {
        return format!("=== {} ===\nno changes\n", file.rel);
    }
    format!(
        "=== {} ===\n{}\n--- Anchors {}-{} ---\n{}",
        file.rel, applied.diff, applied.anchor_start, applied.anchor_end, applied.anchor_table
    )
}

/// A batch that left every file alone is reported but writes nothing. Repeating
/// the same one is a loop the model has to break itself.
fn no_changes(ctx: &ToolContext, prepared: &[PreparedFile], dry_run: bool) -> Result<ToolOutput> {
    let mut content = format!("no changes (dry_run={dry_run})\n");
    let mut counts = Vec::new();
    for file in prepared {
        let fingerprint = format!("{:x}", xxhash_rust::xxh32::xxh32(file.rel.as_bytes(), 0));
        counts.push(ctx.noop.record(&file.rel, &fingerprint));
        content.push_str(&format!(
            "=== {} ===\nno changes\n--- Anchors {}# ---\n{}",
            file.rel, file.applied.anchor_start, file.applied.old_anchor_table
        ));
    }
    let repeated = counts.iter().copied().max().unwrap_or(0);
    if repeated >= 3 {
        return Err(HarnessError::tool(
            "E_NOOP_LOOP",
            format!(
                "the same no-op patch was applied {repeated} times in a row; stop repeating it and \
                 inspect the current file with `read`"
            ),
        ));
    }
    Ok(ToolOutput::ok(content).with_metadata(json!({ "changed": false })))
}

#[derive(Debug)]
pub struct Applied {
    pub new_lines: Vec<String>,
    pub diff: String,
    pub changed: bool,
    pub anchor_start: usize,
    pub anchor_end: usize,
    pub anchor_table: String,
    pub old_anchor_table: String,
    pub crlf: bool,
    pub trailing_newline: bool,
    pub lines_added: usize,
    pub lines_removed: usize,
}

/// Pure batch-validation + application, also used by the unit tests.
pub fn apply_changes(original: &str, changes: &[Change], width: usize) -> Result<Applied> {
    let crlf = original.contains("\r\n");
    let trailing_newline = original.ends_with('\n');
    // `str::lines` already removes CRLF; keep any embedded CR intact so a patch
    // round-trips the file exactly as `read` saw it.
    let original_lines: Vec<String> = original.lines().map(str::to_string).collect();
    let total = original_lines.len();
    let refs: Vec<&str> = original_lines.iter().map(|s| s.as_str()).collect();
    let anchors = hashline::anchors(&refs, width);
    if changes.is_empty() {
        return Err(HarnessError::tool("E_INVALID_PATCH", "no changes supplied"));
    }

    let mut min_touched = usize::MAX;
    let mut max_touched = 0usize;
    for (index, change) in changes.iter().enumerate() {
        let start = change.pos.line;
        let end = change.end.line;
        if total == 0 {
            return Err(HarnessError::tool(
                "E_INVALID_PATCH",
                format!(
                    "the file is empty; there is no line to address. Use `write` to put content \
                     in it (change #{index})"
                ),
            ));
        }
        if start > total || end > total {
            return Err(HarnessError::tool(
                "E_INVALID_PATCH",
                format!(
                    "range {start}..={end} is outside the file (1..={total}); the file is \
                     {total} lines long"
                ),
            ));
        }
        if end < start {
            return Err(HarnessError::tool(
                "E_INVALID_PATCH",
                format!("range {start}..={end} ends before it starts; `end` is the LAST line"),
            ));
        }

        // Anchor validation against the frozen pre-edit snapshot.
        let mut stale = Vec::new();
        for spec in [&change.pos, &change.end] {
            if let Some(expected) = &spec.anchor {
                let actual = &anchors[spec.line - 1];
                if actual != expected {
                    stale.push(json!({
                        "line": spec.line,
                        "expected": expected,
                        "actual": actual,
                        "content": original_lines[spec.line - 1],
                    }));
                }
            }
        }
        if !stale.is_empty() {
            let (lo, hi) = anchor_window(&change.pos, Some(&change.end), total);
            return Err(HarnessError::tool_details(
                "E_STALE_ANCHOR",
                "one or more anchors no longer match the file; the whole batch was rejected and \
                 nothing was written. Re-read the file and use the anchors below.",
                json!({
                    "stale": stale,
                    "anchors": anchor_block(&original_lines, lo, hi, width).2,
                }),
            ));
        }

        min_touched = min_touched.min(start);
        max_touched = max_touched.max(end);
    }

    // Two changes that touch the same line cannot both be applied to the same
    // snapshot; the second one would silently undo the first.
    let mut spans: Vec<(usize, usize, usize)> = changes
        .iter()
        .enumerate()
        .map(|(i, change)| (change.pos.line, change.end.line, i))
        .collect();
    spans.sort();
    for pair in spans.windows(2) {
        let (s1, e1, i1) = pair[0];
        let (s2, _, i2) = pair[1];
        if s2 <= e1 {
            return Err(HarnessError::tool_details(
                "E_OVERLAP",
                format!("changes #{i1} and #{i2} touch the same lines; merge them into one"),
                json!({ "first": [s1, e1], "second": [s2, pair[1].1] }),
            ));
        }
    }

    let mut new_lines = original_lines.clone();
    // Bottom-up: a change below never invalidates the line numbers of a change
    // above it.
    for change in changes.iter().rev() {
        new_lines.splice(
            change.pos.line - 1..change.end.line,
            change.lines.iter().cloned(),
        );
    }

    let changed = new_lines != original_lines;
    let new_text = reconstruct(&new_lines, crlf, trailing_newline);
    let diff = unified_diff(original, &new_text);
    let (start, end) = changed_range(&original_lines, &new_lines);
    let (anchor_start, anchor_end, table) = anchor_block(&new_lines, start, end, width);
    let old_start = min_touched.min(total.max(1));
    let old_end = max_touched.min(total);
    Ok(Applied {
        lines_added: new_lines.len().saturating_sub(total),
        lines_removed: total.saturating_sub(new_lines.len()),
        new_lines,
        diff,
        changed,
        anchor_start,
        anchor_end,
        anchor_table: table,
        old_anchor_table: anchor_table(&original_lines, old_start, old_end, width),
        crlf,
        trailing_newline,
    })
}

fn reconstruct(lines: &[String], crlf: bool, trailing_newline: bool) -> String {
    let eol = if crlf { "\r\n" } else { "\n" };
    let mut out = lines.join(eol);
    if trailing_newline && !lines.is_empty() {
        out.push_str(eol);
    }
    out
}

fn unified_diff(old: &str, new: &str) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header("a", "b")
        .to_string()
}

fn changed_range(old: &[String], new: &[String]) -> (usize, usize) {
    let mut first = None;
    let mut last = 1usize;
    for (i, line) in new.iter().enumerate() {
        let same = old.get(i) == Some(line);
        if !same {
            if first.is_none() {
                first = Some(i + 1);
            }
            last = i + 1;
        }
    }
    if new.len() < old.len() && first.is_none() {
        first = Some(new.len().max(1));
        last = old.len().max(1);
    }
    (first.unwrap_or(1), last.max(first.unwrap_or(1)))
}

fn anchor_window(pos: &PosSpec, end: Option<&PosSpec>, total: usize) -> (usize, usize) {
    let lo = pos.line.saturating_sub(2).max(1);
    let hi = end
        .map(|e| e.line)
        .unwrap_or(pos.line)
        .saturating_add(2)
        .min(total.max(1));
    (lo, hi)
}

fn anchor_block(
    lines: &[String],
    start: usize,
    end: usize,
    width: usize,
) -> (usize, usize, String) {
    if lines.is_empty() {
        return (1, 0, "(empty file)".to_string());
    }
    let start = start.max(1).min(lines.len());
    let end = end.max(start).min(lines.len());
    let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
    let mut out = String::new();
    for (n, anchor) in hashline::anchors_range(&refs, start, end, width) {
        out.push_str(&hashline::format_line(n, &anchor, &lines[n - 1]));
        out.push('\n');
    }
    (start, end, out)
}

fn anchor_table(lines: &[String], start: usize, end: usize, width: usize) -> String {
    if lines.is_empty() {
        return "(empty file)".to_string();
    }
    let start = start.max(1).min(lines.len());
    let end = end.max(start).min(lines.len());
    anchor_block(lines, start, end, width).2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(pos: &str, end: &str, lines: &[&str]) -> Change {
        Change {
            pos: PosSpec::parse(pos).unwrap(),
            end: PosSpec::parse(end).unwrap(),
            lines: lines.iter().map(|s| s.to_string()).collect(),
        }
    }

    const SRC: &str = "one\ntwo\nthree\nfour\nfive\n";

    #[test]
    fn replace_single_line() {
        let applied = apply_changes(SRC, &[change("2", "2", &["TWO"])], 2).unwrap();
        assert_eq!(applied.new_lines[1], "TWO");
        assert!(applied.changed);
        assert!(applied.diff.contains("-two"));
        assert!(applied.diff.contains("+TWO"));
    }

    #[test]
    fn replace_a_range_and_delete_one() {
        let applied = apply_changes(
            SRC,
            &[change("2", "3", &["TWO-THREE"]), change("5", "5", &[])],
            2,
        )
        .unwrap();
        assert_eq!(applied.new_lines, vec!["one", "TWO-THREE", "four"]);
    }

    /// Insertion is a replace of the line it goes after: the old line is
    /// repeated, the new line follows it.
    #[test]
    fn inserting_is_replacing_a_line_with_itself_plus_one() {
        let applied =
            apply_changes(SRC, &[change("2", "2", &["two", "two and a half"])], 2).unwrap();
        assert_eq!(
            applied.new_lines,
            vec!["one", "two", "two and a half", "three", "four", "five"]
        );
    }

    #[test]
    fn stale_anchor_rejects_whole_batch() {
        let layout = hashline::anchors(&SRC.lines().collect::<Vec<_>>(), 2);
        let wrong = if layout[1] == "ZZ" { "YY" } else { "ZZ" };
        let err = apply_changes(SRC, &[change(&format!("2#{wrong}"), "2", &["x"])], 2).unwrap_err();
        assert_eq!(err.code(), "E_STALE_ANCHOR");
    }

    #[test]
    fn good_anchor_is_accepted() {
        let layout = hashline::anchors(&SRC.lines().collect::<Vec<_>>(), 2);
        let applied = apply_changes(
            SRC,
            &[change(&format!("2#{}", layout[1]), "2", &["TWO"])],
            2,
        )
        .unwrap();
        assert_eq!(applied.new_lines[1], "TWO");
    }

    #[test]
    fn overlapping_changes_are_rejected() {
        let err = apply_changes(
            SRC,
            &[change("2", "3", &["x"]), change("3", "4", &["y"])],
            2,
        )
        .unwrap_err();
        assert_eq!(err.code(), "E_OVERLAP");
    }

    /// Two changes on the same line are the same conflict as an overlap.
    #[test]
    fn two_changes_on_one_line_are_rejected() {
        let err = apply_changes(
            SRC,
            &[change("2", "2", &["a"]), change("2", "2", &["b"])],
            2,
        )
        .unwrap_err();
        assert_eq!(err.code(), "E_OVERLAP");
    }

    #[test]
    fn a_range_that_ends_before_it_starts_is_invalid() {
        let err = apply_changes(SRC, &[change("4", "2", &["x"])], 2).unwrap_err();
        assert_eq!(err.code(), "E_INVALID_PATCH");
        assert!(err.to_string().contains("ends before it starts"), "{err}");
    }

    #[test]
    fn a_range_outside_the_file_is_invalid() {
        let err = apply_changes(SRC, &[change("2", "9", &["x"])], 2).unwrap_err();
        assert_eq!(err.code(), "E_INVALID_PATCH");
        assert!(err.to_string().contains("1..=5"), "{err}");
    }

    #[test]
    fn bottom_up_application_keeps_line_numbers_frozen() {
        let applied = apply_changes(
            SRC,
            &[
                change("2", "2", &["TWO", "2b"]),
                change("4", "4", &["FOUR"]),
            ],
            2,
        )
        .unwrap();
        assert_eq!(
            applied.new_lines,
            vec!["one", "TWO", "2b", "three", "FOUR", "five"]
        );
    }

    #[test]
    fn crlf_source_round_trips() {
        let src = "alpha\r\nbeta\r\n";
        let applied = apply_changes(src, &[change("2", "2", &["BETA"])], 2).unwrap();
        let text = reconstruct(&applied.new_lines, applied.crlf, applied.trailing_newline);
        assert_eq!(text, "alpha\r\nBETA\r\n");
    }

    #[test]
    fn embedded_cr_survives_a_patch() {
        let src = "a\rb\nc\n";
        let applied = apply_changes(src, &[change("2", "2", &["C"])], 2).unwrap();
        assert_eq!(applied.new_lines[0], "a\rb");
        assert_eq!(
            reconstruct(&applied.new_lines, applied.crlf, applied.trailing_newline),
            "a\rb\nC\n"
        );
    }

    /// The anchor on `end` guards the last line of a range, not just `pos`.
    #[test]
    fn end_anchor_is_verified_too() {
        let layout = hashline::anchors(&SRC.lines().collect::<Vec<_>>(), 2);
        let range = |end_anchor: &str| {
            change(
                &format!("2#{}", layout[1]),
                &format!("3#{end_anchor}"),
                &["TWO-THREE"],
            )
        };
        let applied = apply_changes(SRC, &[range(&layout[2])], 2).unwrap();
        assert_eq!(applied.new_lines, vec!["one", "TWO-THREE", "four", "five"]);

        let wrong = if layout[2] == "ZZ" { "YY" } else { "ZZ" };
        let err = apply_changes(SRC, &[range(wrong)], 2).unwrap_err();
        assert_eq!(err.code(), "E_STALE_ANCHOR");
    }

    /// Moving a line without changing it must break the anchor that was taken
    /// at its old number: that drift is the whole reason anchors exist.
    #[test]
    fn a_shifted_line_is_stale() {
        let before = "one\ntwo\nthree\n";
        let layout = hashline::anchors(&before.lines().collect::<Vec<_>>(), 2);
        let after = "zero\none\ntwo\nthree\n";
        // Line 2 is now "one", so the anchor for "two" no longer matches.
        let err = apply_changes(
            after,
            &[change(&format!("2#{}", layout[1]), "2", &["TWO"])],
            2,
        )
        .unwrap_err();
        assert_eq!(err.code(), "E_STALE_ANCHOR");
    }

    /// The anchors the tool prints must address the lines it just wrote, or the
    /// next patch in the same turn has nothing to hold on to.
    #[test]
    fn returned_anchor_table_addresses_the_new_content() {
        let applied = apply_changes(SRC, &[change("3", "3", &["THREE", "THREE-B"])], 2).unwrap();
        let table: Vec<(usize, String)> = applied
            .anchor_table
            .lines()
            .filter_map(|row| {
                let (pos, _content) = row.split_once('|')?;
                let (line, anchor) = pos.split_once('#')?;
                Some((line.parse().ok()?, anchor.to_string()))
            })
            .collect();
        // The table covers the patched range plus context lines.
        assert!(table.len() >= 2, "{:?}", applied.anchor_table);
        assert!(table.iter().any(|(line, _)| *line == 3));
        assert!(table.iter().any(|(line, _)| *line == 4));
        let current = reconstruct(&applied.new_lines, applied.crlf, applied.trailing_newline);
        // Every printed anchor parses and verifies against the patched file.
        for (line, anchor) in &table {
            assert!(
                apply_changes(
                    &current,
                    &[change(
                        &format!("{line}#{anchor}"),
                        &line.to_string(),
                        &["X"]
                    )],
                    2
                )
                .is_ok(),
                "line {line} anchor {anchor} does not verify"
            );
        }
        // ...and a wrong anchor on that line is still rejected.
        let err = apply_changes(&current, &[change("3#ZZ", "3", &["X"])], 2).unwrap_err();
        assert_eq!(err.code(), "E_STALE_ANCHOR");
    }

    /// `edit.anchorWidth` can widen the anchor to 3-4 characters; parsing and
    /// verification must follow the width, not assume two.
    #[test]
    fn widened_anchors_parse_and_verify() {
        for width in 2..=4 {
            let layout = hashline::anchors(&SRC.lines().collect::<Vec<_>>(), width);
            assert_eq!(layout[1].len(), width);
            assert!(
                apply_changes(
                    SRC,
                    &[change(&format!("2#{}", layout[1]), "2", &["TWO"])],
                    width
                )
                .is_ok(),
                "width {width}"
            );
        }
    }

    #[test]
    fn anchor_block_is_directly_feedable() {
        let applied = apply_changes(SRC, &[change("3", "3", &["THREE"])], 2).unwrap();
        let first = applied.anchor_table.lines().next().unwrap();
        assert!(first.contains('#'));
        assert!(first.contains('|'));
        let anchor = first.split('#').nth(1).unwrap().split('|').next().unwrap();
        assert!(anchor.bytes().all(|b| hashline::ALPHABET.contains(&b)));
    }

    #[test]
    fn empty_file_cannot_be_patched() {
        let err = apply_changes("", &[change("1", "1", &["x"])], 2).unwrap_err();
        assert_eq!(err.code(), "E_INVALID_PATCH");
        assert!(err.to_string().contains("write"), "{err}");
    }

    /// A `lines` entry is written verbatim: no prefix stripping, no trimming.
    /// The 2B pastes `#VB|` in front of content it copies; sending that back
    /// unchanged is its own mistake to see in the diff.
    #[test]
    fn lines_are_written_verbatim() {
        let applied = apply_changes(SRC, &[change("2", "2", &["#VB|two"])], 2).unwrap();
        assert_eq!(applied.new_lines[1], "#VB|two");
    }

    #[test]
    fn dry_run_reports_diff_without_writing() {
        // Delegated to the tool; pure layer only proves the diff is computed.
        let applied = apply_changes(SRC, &[change("1", "1", &["ONE"])], 2).unwrap();
        assert!(applied.diff.starts_with("--- a"));
    }
}
