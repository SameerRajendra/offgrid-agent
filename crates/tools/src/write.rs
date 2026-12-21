//! `fs_write` and `fs_patch` (Write tier inside the workspace, Dangerous in
//! other allowed folders). Each call shows a diff before approval and is
//! journaled, so it can be undone.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use similar::{ChangeTag, TextDiff};

use crate::journal::write_with_journal;
use crate::util::looks_binary;
use crate::{Preview, RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;

/// Write inside the workspace; anywhere else (other allowed folders) is Dangerous.
fn tier_for_path(args: &Value, ctx: &ToolCtx) -> RiskTier {
    match args.get("path").and_then(Value::as_str).map(|p| ctx.roots.resolve_new(p)) {
        Some(Ok(p)) if p.starts_with(ctx.roots.workspace()) => RiskTier::Write,
        Some(Ok(_)) => RiskTier::Dangerous,
        _ => RiskTier::Write, // the call will fail with a clear error
    }
}

/// Resolves a path for writing and reads what is there now.
fn target(ctx: &ToolCtx, path: &str) -> Result<(PathBuf, Option<Vec<u8>>), String> {
    let p = ctx.roots.resolve_new(path).map_err(|e| e.to_string())?;
    if p.is_dir() {
        return Err(format!("{path} is a folder"));
    }
    let old = if p.exists() { Some(std::fs::read(&p).map_err(|e| format!("cannot read {path}: {e}"))?) } else { None };
    Ok((p, old))
}

/// Unified diff of old → new, with added/removed line counts.
pub fn diff_text(shown: &str, old: &str, new: &str) -> (String, usize, usize) {
    let d = TextDiff::from_lines(old, new);
    let (mut added, mut removed) = (0, 0);
    for c in d.iter_all_changes() {
        match c.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    let text = d.unified_diff().context_radius(3).header(&format!("a/{shown}"), &format!("b/{shown}")).to_string();
    (text, added, removed)
}

fn commit(ctx: &ToolCtx, path: &Path, old: Option<&[u8]>, new: &str, what: &str) -> ToolResult {
    let shown = ctx.roots.display(path);
    let (_, added, removed) = diff_text(&shown, &old.map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default(), new);
    let summary = format!("{what} {shown} (+{added} −{removed})");
    match write_with_journal(ctx.store.as_deref(), (&ctx.session_id, &ctx.run_id, &ctx.call_id), &summary, path, old, new.as_bytes()) {
        Ok(plan) => {
            let lines = new.lines().count();
            ToolResult::ok(format!("{summary}; the file now has {lines} lines."), summary).with_plan(plan)
        }
        Err(e) => ToolResult::err(e),
    }
}

fn diff_preview(ctx: &ToolCtx, path: &Path, old: Option<&[u8]>, new: &str) -> Preview {
    let shown = ctx.roots.display(path);
    let old_s = old.map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
    let (diff, added, removed) = diff_text(&shown, &old_s, new);
    Preview::Diff { path: shown, diff, new_file: old.is_none(), added, removed }
}

// ---------------------------------------------------------------- fs_write

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsWriteArgs {
    /// File to create or overwrite, relative to the workspace. Missing folders are created.
    pub path: String,
    /// The complete new content of the file.
    pub content: String,
}

pub struct FsWrite;

#[async_trait]
impl Tool for FsWrite {
    fn name(&self) -> &'static str {
        "fs_write"
    }
    fn description(&self) -> &'static str {
        "Create a file or replace its whole content. For changing part of an existing file use fs_patch instead. Shows the user a diff and can be undone."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsWriteArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Write
    }
    fn risk_for(&self, args: &Value, ctx: &ToolCtx) -> RiskTier {
        tier_for_path(args, ctx)
    }
    async fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<Preview> {
        let a: FsWriteArgs = serde_json::from_value(args.clone()).ok()?;
        Some(match target(ctx, &a.path) {
            Ok((p, old)) => diff_preview(ctx, &p, old.as_deref(), &a.content),
            Err(reason) => Preview::Invalid { reason },
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsWriteArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        if a.content.len() > MAX_WRITE_BYTES {
            return ToolResult::err(format!("content is larger than {} MB", MAX_WRITE_BYTES / 1024 / 1024));
        }
        let ctx2 = ctx.clone();
        tokio::task::spawn_blocking(move || {
            let (p, old) = match target(&ctx2, &a.path) {
                Ok(t) => t,
                Err(e) => return ToolResult::err(e),
            };
            if old.as_deref().is_some_and(looks_binary) {
                return ToolResult::err(format!("{} is a binary file; not overwriting it", a.path));
            }
            if old.as_deref() == Some(a.content.as_bytes()) {
                return ToolResult::ok(format!("{} already has exactly this content; nothing changed.", a.path), "unchanged");
            }
            commit(&ctx2, &p, old.as_deref(), &a.content, if old.is_some() { "rewrote" } else { "created" })
        })
        .await
        .unwrap_or_else(|e| ToolResult::err(format!("fs_write panicked: {e}")))
    }
}

// ---------------------------------------------------------------- fs_patch

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsPatchArgs {
    /// File to change, relative to the workspace.
    pub path: String,
    /// Exact text to replace, copied from the file including indentation. Must occur exactly once.
    #[serde(default)]
    pub old_text: Option<String>,
    /// Text that replaces old_text (empty to delete it).
    #[serde(default)]
    pub new_text: Option<String>,
    /// Alternatively, a unified diff (lines starting with " ", "-", "+" under "@@" headers).
    #[serde(default)]
    pub diff: Option<String>,
}

pub struct FsPatch;

/// Applies a patch to `text`; errors explain how to fix the call.
pub fn apply_patch(text: &str, a: &FsPatchArgs) -> Result<String, String> {
    let crlf = text.contains("\r\n");
    let norm = text.replace("\r\n", "\n");
    let out = if let Some(old) = &a.old_text {
        let old = old.replace("\r\n", "\n");
        let new = a.new_text.clone().unwrap_or_default().replace("\r\n", "\n");
        if old.is_empty() {
            return Err("old_text is empty; give the exact text to replace".into());
        }
        match norm.matches(&old).count() {
            1 => norm.replacen(&old, &new, 1),
            0 => {
                // Tolerate trailing-whitespace differences line by line, without
                // stripping trailing whitespace from untouched lines.
                let old_lines: Vec<&str> = old.lines().collect();
                let file_lines: Vec<&str> = norm.lines().collect();
                let pos = (!old_lines.is_empty()).then(|| find_trimmed_unique(&file_lines, &old_lines)).flatten();
                if let Some(i) = pos {
                    let ends_nl = norm.ends_with('\n');
                    let mut out_lines: Vec<&str> = Vec::with_capacity(file_lines.len());
                    out_lines.extend_from_slice(&file_lines[..i]);
                    let new_trimmed = new.strip_suffix('\n').unwrap_or(&new);
                    if !new.is_empty() {
                        out_lines.extend(new_trimmed.split('\n'));
                    }
                    out_lines.extend_from_slice(&file_lines[i + old_lines.len()..]);
                    let mut joined = out_lines.join("\n");
                    let at_end = i + old_lines.len() == file_lines.len();
                    if !joined.is_empty() && (ends_nl || (at_end && new.ends_with('\n'))) {
                        joined.push('\n');
                    }
                    joined
                } else {
                    return Err("old_text was not found in the file. Read the file and copy the exact lines, including indentation.".into());
                }
            }
            n => return Err(format!("old_text occurs {n} times; include more surrounding lines so it is unique.")),
        }
    } else if let Some(diff) = &a.diff {
        apply_unified(&norm, &diff.replace("\r\n", "\n"))?
    } else {
        return Err("give old_text and new_text, or a unified diff".into());
    };
    Ok(if crlf { out.replace('\n', "\r\n") } else { out })
}

/// Applies unified-diff hunks by matching their old lines in the text, using
/// the line numbers only as a hint (models often get them wrong).
fn apply_unified(text: &str, diff: &str) -> Result<String, String> {
    let ends_nl = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    struct Hunk {
        hint: usize,
        old: Vec<String>,
        new: Vec<String>,
    }
    let mut hunks: Vec<Hunk> = Vec::new();
    for l in diff.lines() {
        if l.starts_with("@@") {
            let hint = l.split_whitespace().nth(1).and_then(|s| s.trim_start_matches('-').split(',').next()?.parse::<usize>().ok()).unwrap_or(1);
            hunks.push(Hunk { hint, old: vec![], new: vec![] });
            continue;
        }
        if l.starts_with("---") || l.starts_with("+++") || l.starts_with("diff ") || l.starts_with("index ") || l.starts_with('\\') {
            continue;
        }
        let Some(h) = hunks.last_mut() else { continue };
        match l.chars().next() {
            Some('+') => h.new.push(l[1..].to_string()),
            Some('-') => h.old.push(l[1..].to_string()),
            Some(' ') => {
                h.old.push(l[1..].to_string());
                h.new.push(l[1..].to_string());
            }
            None => {
                // a blank context line whose leading space was dropped
                h.old.push(String::new());
                h.new.push(String::new());
            }
            _ => return Err(format!("unexpected diff line {l:?}; every line in a hunk starts with ' ', '-' or '+'")),
        }
    }
    if hunks.is_empty() {
        return Err("the diff has no @@ hunks".into());
    }
    let mut offset: isize = 0;
    for (n, h) in hunks.iter().enumerate() {
        let hint = ((h.hint as isize - 1) + offset).max(0) as usize;
        let pos = if h.old.is_empty() {
            hint.min(lines.len())
        } else {
            find_block(&lines, &h.old, hint).ok_or_else(|| {
                format!("hunk {} does not match the file (its context and '-' lines were not found). Read the file again, or use old_text/new_text.", n + 1)
            })?
        };
        lines.splice(pos..pos + h.old.len(), h.new.iter().cloned());
        offset += h.new.len() as isize - h.old.len() as isize;
    }
    let mut out = lines.join("\n");
    if ends_nl || text.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

/// Position of `block` in `lines`: exact match nearest `hint`, else ignoring trailing whitespace.
fn find_block(lines: &[String], block: &[String], hint: usize) -> Option<usize> {
    if block.len() > lines.len() {
        return None;
    }
    let mut best: Option<usize> = None;
    for strict in [true, false] {
        for i in 0..=lines.len() - block.len() {
            let ok = lines[i..i + block.len()].iter().zip(block).all(|(a, b)| if strict { a == b } else { a.trim_end() == b.trim_end() });
            if ok && best.is_none_or(|b| i.abs_diff(hint) < b.abs_diff(hint)) {
                best = Some(i);
            }
        }
        if best.is_some() {
            return best;
        }
    }
    None
}

/// Returns the index if `block` matches `lines` at exactly one position when
/// ignoring trailing whitespace on each line.
fn find_trimmed_unique(lines: &[&str], block: &[&str]) -> Option<usize> {
    if block.is_empty() || block.len() > lines.len() {
        return None;
    }
    let mut found = None;
    for i in 0..=lines.len() - block.len() {
        if lines[i..i + block.len()].iter().zip(block).all(|(a, b)| a.trim_end() == b.trim_end()) {
            if found.is_some() {
                return None;
            }
            found = Some(i);
        }
    }
    found
}

fn patched(ctx: &ToolCtx, a: &FsPatchArgs) -> Result<(PathBuf, Vec<u8>, String), String> {
    let (p, old) = target(ctx, &a.path)?;
    let old = old.ok_or_else(|| format!("{} does not exist; create it with fs_write", a.path))?;
    if looks_binary(&old) {
        return Err(format!("{} is a binary file", a.path));
    }
    let text = std::str::from_utf8(&old).map_err(|_| format!("{} is not valid UTF-8 text; refusing to patch it to avoid corrupting bytes", a.path))?;
    let new = apply_patch(text, a)?;
    Ok((p, old, new))
}

#[async_trait]
impl Tool for FsPatch {
    fn name(&self) -> &'static str {
        "fs_patch"
    }
    fn description(&self) -> &'static str {
        "Change part of an existing text file: replace old_text (copied exactly from the file, unique) with new_text, or apply a unified diff. Shows the user a diff and can be undone."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsPatchArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Write
    }
    fn risk_for(&self, args: &Value, ctx: &ToolCtx) -> RiskTier {
        tier_for_path(args, ctx)
    }
    async fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<Preview> {
        let a: FsPatchArgs = serde_json::from_value(args.clone()).ok()?;
        Some(match patched(ctx, &a) {
            Ok((p, old, new)) => diff_preview(ctx, &p, Some(&old), &new),
            Err(reason) => Preview::Invalid { reason },
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsPatchArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let ctx2 = ctx.clone();
        tokio::task::spawn_blocking(move || match patched(&ctx2, &a) {
            Ok((_, old, new)) if old == new.as_bytes() => ToolResult::ok("the patch changes nothing", "unchanged"),
            Ok((p, old, new)) => commit(&ctx2, &p, Some(&old), &new, "patched"),
            Err(e) => ToolResult::err(e),
        })
        .await
        .unwrap_or_else(|e| ToolResult::err(format!("fs_patch panicked: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AllowedRoots, SandboxConfig};
    use serde_json::json;
    use std::sync::Arc;

    fn args(old: Option<&str>, new: Option<&str>, diff: Option<&str>) -> FsPatchArgs {
        FsPatchArgs { path: "x".into(), old_text: old.map(String::from), new_text: new.map(String::from), diff: diff.map(String::from) }
    }

    #[test]
    fn replace_unique_text_keeping_crlf() {
        let t = "a = 1\r\nb = 2\r\n";
        assert_eq!(apply_patch(t, &args(Some("b = 2"), Some("b = 3"), None)).unwrap(), "a = 1\r\nb = 3\r\n");
        assert!(apply_patch("x\nx\n", &args(Some("x"), Some("y"), None)).unwrap_err().contains("2 times"));
        assert!(apply_patch("x\n", &args(Some("zz"), Some("y"), None)).unwrap_err().contains("not found"));
        // trailing spaces in the model's copy are tolerated without trimming other lines
        assert_eq!(
            apply_patch("keep  \ndef f():\n    return 1\n", &args(Some("def f():  \n    return 1"), Some("def f():\n    return 2"), None)).unwrap(),
            "keep  \ndef f():\n    return 2\n"
        );
        // invalid UTF-8 is refused instead of silently replaced with U+FFFD
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("latin1.txt"), b"caf\xe9 = 1\n").unwrap();
        let roots = Arc::new(AllowedRoots::new(&ws, &[], "/workspace").unwrap());
        let ctx = ToolCtx::new(roots, SandboxConfig::default());
        let err = patched(&ctx, &FsPatchArgs { path: "latin1.txt".into(), old_text: Some("1".into()), new_text: Some("2".into()), diff: None }).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
    }

    #[test]
    fn unified_diff_with_wrong_line_numbers() {
        let t = "one\ntwo\nthree\nfour\nfive\n";
        let d = "--- a/x\n+++ b/x\n@@ -40,3 +40,3 @@\n three\n-four\n+FOUR\n five\n";
        assert_eq!(apply_patch(t, &args(None, None, Some(d))).unwrap(), "one\ntwo\nthree\nFOUR\nfive\n");
        let bad = "@@ -1,1 +1,1 @@\n-nope\n+x\n";
        assert!(apply_patch(t, &args(None, None, Some(bad))).unwrap_err().contains("hunk 1"));
    }

    #[tokio::test]
    async fn write_patch_and_undo_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let st = Arc::new(store::Store::open_in_memory(&tmp.path().join("art")).unwrap());
        let roots = Arc::new(AllowedRoots::new(&ws, std::slice::from_ref(&other), "/workspace").unwrap());
        let ctx = ToolCtx { store: Some(st.clone()), ..ToolCtx::new(roots.clone(), SandboxConfig::default()) };

        // tiers
        assert_eq!(FsWrite.risk_for(&json!({"path":"a.txt"}), &ctx), RiskTier::Write);
        assert_eq!(FsWrite.risk_for(&json!({"path": other.join("b.txt").display().to_string()}), &ctx), RiskTier::Dangerous);

        // preview of a new file, then create it in a new folder
        let p = FsWrite.preview(&json!({"path":"src/app.py","content":"print(1)\n"}), &ctx).await.unwrap();
        assert!(matches!(&p, Preview::Diff { new_file: true, added: 1, removed: 0, .. }), "{p:?}");
        let r = FsWrite.execute(json!({"path":"src/app.py","content":"print(1)\n"}), &ctx).await;
        assert!(r.ok, "{}", r.content);
        let create_plan = r.plan_id.clone().unwrap();

        // patch it
        let r2 = FsPatch.execute(json!({"path":"src/app.py","old_text":"print(1)","new_text":"print(2)"}), &ctx).await;
        assert!(r2.ok, "{}", r2.content);
        assert_eq!(std::fs::read_to_string(ws.join("src/app.py")).unwrap(), "print(2)\n");

        // undoing the create first is refused: the file changed after it was written
        assert!(crate::journal::undo_plan(&st, &roots, &create_plan).unwrap_err().contains("changed after"));
        // undo the patch, then the create (which also removes the new folder)
        crate::journal::undo_plan(&st, &roots, r2.plan_id.as_deref().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("src/app.py")).unwrap(), "print(1)\n");
        let msg = crate::journal::undo_plan(&st, &roots, &create_plan).unwrap();
        assert!(!ws.join("src").exists(), "{msg}");
        assert!(crate::journal::undo_plan(&st, &roots, &create_plan).unwrap_err().contains("already undone"));

        // a bad patch shows as invalid in the preview
        std::fs::write(ws.join("n.txt"), "abc\n").unwrap();
        let p = FsPatch.preview(&json!({"path":"n.txt","old_text":"zzz","new_text":"y"}), &ctx).await.unwrap();
        assert!(matches!(p, Preview::Invalid { .. }));
        assert!(!FsWrite.execute(json!({"path":"../escape.txt","content":"x"}), &ctx).await.ok);
    }
}
