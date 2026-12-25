//! Native file tools (Read tier). They run on Windows against real folders,
//! always through `AllowedRoots`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use globset::GlobBuilder;
use ignore::{WalkBuilder, WalkState};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::util::{human_size, looks_binary};
use crate::{RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

const MAX_LIST_ENTRIES: usize = 400;
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;
/// PDFs and Office files are extracted to text first, so they may be larger.
const MAX_DOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 2 * 1024 * 1024;

async fn blocking<F>(f: F) -> ToolResult
where
    F: FnOnce() -> ToolResult + Send + 'static,
{
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| ToolResult::err(format!("tool panicked: {e}")))
}

// ---------------------------------------------------------------- fs_list

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsListArgs {
    /// Folder to list, relative to the workspace (default ".").
    #[serde(default)]
    pub path: Option<String>,
    /// How many levels deep to list, 1-4 (default 1).
    #[serde(default)]
    pub depth: Option<u32>,
    /// Include hidden files and folders (default false).
    #[serde(default)]
    pub include_hidden: Option<bool>,
}

pub struct FsList;

#[async_trait]
impl Tool for FsList {
    fn name(&self) -> &'static str {
        "fs_list"
    }
    fn description(&self) -> &'static str {
        "List files and folders in a directory inside the allowed folders. Folders end with '/'. Respects .gitignore."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsListArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsListArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let roots = ctx.roots.clone();
        blocking(move || {
            let input = a.path.as_deref().unwrap_or(".");
            let dir = match roots.resolve_existing(input) {
                Ok(p) => p,
                Err(e) => return ToolResult::err(e.to_string()),
            };
            if !dir.is_dir() {
                return ToolResult::err(format!("not a directory: {input}"));
            }
            let depth = a.depth.unwrap_or(1).clamp(1, 4) as usize;
            let walker = WalkBuilder::new(&dir)
                .max_depth(Some(depth))
                .hidden(!a.include_hidden.unwrap_or(false))
                .require_git(false)
                .sort_by_file_path(|x, y| x.cmp(y))
                .build();
            let mut lines = Vec::new();
            let (mut files, mut dirs, mut more) = (0usize, 0usize, 0usize);
            for entry in walker.flatten() {
                if entry.depth() == 0 {
                    continue;
                }
                let rel = entry.path().strip_prefix(&dir).unwrap_or(entry.path()).to_string_lossy().replace('\\', "/");
                let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
                if is_dir { dirs += 1 } else { files += 1 }
                if lines.len() >= MAX_LIST_ENTRIES {
                    more += 1;
                    continue;
                }
                if is_dir {
                    lines.push(format!("{rel}/"));
                } else {
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    lines.push(format!("{rel}  ({})", human_size(size)));
                }
            }
            let shown = roots.display(&dir);
            let mut out = format!("[{shown}: {dirs} folders, {files} files, depth {depth}]\n");
            if lines.is_empty() {
                out.push_str("(empty)\n");
            } else {
                out.push_str(&lines.join("\n"));
                out.push('\n');
            }
            if more > 0 {
                out.push_str(&format!("… {more} more entries not shown\n"));
            }
            ToolResult::ok(out, format!("{shown}: {dirs} folders, {files} files"))
        })
        .await
    }
}

// ---------------------------------------------------------------- fs_read

/// Characters per fs_read page; below the agent's tool-output cap.
pub const READ_PAGE_CHARS: usize = 10_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsReadArgs {
    /// File to read, relative to the workspace.
    pub path: String,
    /// First line to return, 1-based (default 1).
    #[serde(default)]
    pub start_line: Option<usize>,
    /// Maximum number of lines to return (default 400). A page also stops at about 10,000 characters.
    #[serde(default)]
    pub max_lines: Option<usize>,
}

pub struct FsRead;

#[async_trait]
impl Tool for FsRead {
    fn name(&self) -> &'static str {
        "fs_read"
    }
    fn description(&self) -> &'static str {
        "Read a file inside the allowed folders as text: plain text and code, plus PDF, Word (.docx), PowerPoint (.pptx) and spreadsheets (.xlsx, .xls, .ods), which are converted to text. Use start_line and max_lines to page through long files."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsReadArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsReadArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let roots = ctx.roots.clone();
        blocking(move || {
            let path = match roots.resolve_existing(&a.path) {
                Ok(p) => p,
                Err(e) => return ToolResult::err(e.to_string()),
            };
            if path.is_dir() {
                return ToolResult::err(format!("{} is a folder; use fs_list", a.path));
            }
            let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let document = crate::extract::is_document(&path);
            let cap = if document { MAX_DOC_BYTES } else { MAX_READ_BYTES };
            if len > cap {
                return ToolResult::err(format!("{} is {} — too large to read; use fs_search", a.path, human_size(len)));
            }
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => return ToolResult::err(format!("cannot read {}: {e}", a.path)),
            };
            let text: std::borrow::Cow<'_, str> = if document {
                match crate::extract::extract(&path, &bytes) {
                    Ok(t) => t.into(),
                    Err(e) => return ToolResult::err(format!("{}: {e}", a.path)),
                }
            } else {
                if looks_binary(&bytes) {
                    return ToolResult::err(format!("{} looks like a binary file ({})", a.path, human_size(len)));
                }
                String::from_utf8_lossy(&bytes)
            };
            let all: Vec<&str> = text.lines().collect();
            let total = all.len();
            let start = a.start_line.unwrap_or(1).max(1);
            let max = a.max_lines.unwrap_or(400).clamp(1, 2000);
            let shown = roots.display(&path);
            if total > 0 && start > total {
                return ToolResult::err(format!("{shown} has only {total} lines"));
            }
            // Stop at a line boundary once the page reaches READ_PAGE_CHARS, so the
            // page fits in the context whole and the paging hint stays exact.
            let mut end = (start - 1 + max).min(total);
            // A little more than a page is given whole: the last lines are not worth
            // another call.
            let wanted: usize = all.iter().take(end).skip(start - 1).map(|l| l.chars().count() + 1).sum();
            let page = if wanted <= READ_PAGE_CHARS * 23 / 20 { wanted } else { READ_PAGE_CHARS };
            let mut chars = 0usize;
            for (i, line) in all.iter().enumerate().take(end).skip(start - 1) {
                chars += line.chars().count() + 1;
                if chars > page && i >= start {
                    end = i;
                    break;
                }
            }
            let body = all.get(start.saturating_sub(1)..end).unwrap_or(&[]).join("\n");
            let header = if total == 0 {
                format!("[{shown}: empty file]")
            } else {
                format!("[{shown}: lines {start}-{end} of {total}]")
            };
            let more = if end < total { format!("\n[… {} more lines; continue with start_line={}]", total - end, end + 1) } else { String::new() };
            ToolResult::ok(format!("{header}\n{body}{more}"), format!("{shown}: lines {start}-{end} of {total}"))
        })
        .await
    }
}

// ---------------------------------------------------------------- fs_stat

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsStatArgs {
    /// File or folder, relative to the workspace.
    pub path: String,
}

pub struct FsStat;

#[async_trait]
impl Tool for FsStat {
    fn name(&self) -> &'static str {
        "fs_stat"
    }
    fn description(&self) -> &'static str {
        "Show a file's or folder's type, size, modified time and, for text files, line count."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsStatArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsStatArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let roots = ctx.roots.clone();
        blocking(move || {
            let path = match roots.resolve_existing(&a.path) {
                Ok(p) => p,
                Err(e) => return ToolResult::err(e.to_string()),
            };
            let md = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(e) => return ToolResult::err(format!("cannot stat {}: {e}", a.path)),
            };
            let shown = roots.display(&path);
            let when = |t: std::io::Result<std::time::SystemTime>| {
                t.ok().map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_else(|| "?".into())
            };
            let mut out = vec![format!("path: {shown}")];
            if md.is_dir() {
                let n = std::fs::read_dir(&path).map(|d| d.count()).unwrap_or(0);
                out.push(format!("type: folder ({n} entries)"));
            } else {
                out.push(format!("type: file{}", if crate::extract::is_document(&path) { " (document; fs_read extracts its text)" } else { "" }));
                out.push(format!("size: {} ({} bytes)", human_size(md.len()), md.len()));
                if md.len() <= MAX_READ_BYTES
                    && !crate::extract::is_document(&path)
                    && let Ok(mut f) = std::fs::File::open(&path)
                {
                    use std::io::Read;
                    let mut buf = [0u8; 8192];
                    let n = f.read(&mut buf).unwrap_or(0);
                    if looks_binary(&buf[..n]) {
                        out.push("content: binary".into());
                    } else {
                        let mut lines = buf[..n].iter().filter(|&&b| b == b'\n').count();
                        let mut total = n;
                        let mut last = (n > 0).then(|| buf[n - 1]);
                        while let Ok(k) = f.read(&mut buf) {
                            if k == 0 {
                                break;
                            }
                            lines += buf[..k].iter().filter(|&&b| b == b'\n').count();
                            total += k;
                            last = Some(buf[k - 1]);
                        }
                        if total > 0 && last != Some(b'\n') {
                            lines += 1;
                        }
                        out.push(format!("lines: {lines}"));
                    }
                }
            }
            out.push(format!("modified: {}", when(md.modified())));
            out.push(format!("created: {}", when(md.created())));
            if md.permissions().readonly() {
                out.push("read-only: yes".into());
            }
            ToolResult::ok(out.join("\n"), format!("{shown}: {}", out[1].trim_start_matches("type: ")))
        })
        .await
    }
}

// ---------------------------------------------------------------- fs_search

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsSearchArgs {
    /// File name to match: a glob such as "**/*.md" or "*.rs", or plain text matched case-insensitively against file names.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Text to look for inside files (case-insensitive). Returns matching lines.
    #[serde(default)]
    pub content: Option<String>,
    /// Folder to search in, relative to the workspace (default ".").
    #[serde(default)]
    pub path: Option<String>,
    /// Maximum results (default 50).
    #[serde(default)]
    pub max_results: Option<usize>,
}

pub struct FsSearch;

enum NameMatch {
    Any,
    Glob(globset::GlobMatcher),
    Substr(String),
}

impl NameMatch {
    fn new(pattern: Option<&str>) -> Result<Self, String> {
        let Some(p) = pattern.map(str::trim).filter(|p| !p.is_empty() && *p != "*" && *p != "**") else {
            return Ok(Self::Any);
        };
        if p.contains(['*', '?', '[', '{']) {
            let g = GlobBuilder::new(p).case_insensitive(true).literal_separator(false).build().map_err(|e| format!("bad glob {p:?}: {e}"))?;
            Ok(Self::Glob(g.compile_matcher()))
        } else {
            Ok(Self::Substr(p.to_lowercase()))
        }
    }

    fn matches(&self, rel: &str, name: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Glob(g) => g.is_match(rel) || g.is_match(name),
            Self::Substr(s) => name.to_lowercase().contains(s),
        }
    }
}

fn scan_content(path: &Path, needle: &str, rel: &str, out: &mut Vec<String>, max: usize) {
    let Ok(meta) = std::fs::metadata(path) else { return };
    let document = crate::extract::is_document(path);
    if meta.len() > if document { MAX_DOC_BYTES } else { MAX_SCAN_BYTES } {
        return;
    }
    let Ok(bytes) = std::fs::read(path) else { return };
    let text = if document {
        let Ok(t) = crate::extract::extract(path, &bytes) else { return };
        t.into()
    } else if looks_binary(&bytes) {
        return;
    } else {
        String::from_utf8_lossy(&bytes)
    };
    for (i, line) in text.lines().enumerate() {
        if out.len() >= max {
            return;
        }
        if line.to_lowercase().contains(needle) {
            let t: String = line.trim().chars().take(200).collect();
            out.push(format!("{rel}:{}: {t}", i + 1));
        }
    }
}

#[async_trait]
impl Tool for FsSearch {
    fn name(&self) -> &'static str {
        "fs_search"
    }
    fn description(&self) -> &'static str {
        "Find files by name (glob or text) and/or search inside files for text, within the allowed folders. Respects .gitignore and skips hidden files. PDF and Office files are searched inside only when path is that one file."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsSearchArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsSearchArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let roots = ctx.roots.clone();
        let cancel = ctx.cancel.clone();
        blocking(move || {
            if a.pattern.as_deref().is_none_or(|p| p.trim().is_empty()) && a.content.as_deref().is_none_or(|c| c.trim().is_empty()) {
                return ToolResult::err("give a pattern, content, or both");
            }
            let base: PathBuf = match roots.resolve_existing(a.path.as_deref().unwrap_or(".")) {
                Ok(p) => p,
                Err(e) => return ToolResult::err(e.to_string()),
            };
            let matcher = match NameMatch::new(a.pattern.as_deref()) {
                Ok(m) => m,
                Err(e) => return ToolResult::err(e),
            };
            let needle = a.content.as_deref().map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty());
            let max = a.max_results.unwrap_or(50).clamp(1, 200);
            let mut results = Vec::new();
            let mut files_matched = 0usize;
            let mut unread_documents = 0usize;
            let walker = WalkBuilder::new(&base).require_git(false).sort_by_file_path(|x, y| x.cmp(y)).build();
            for entry in walker.flatten() {
                if results.len() >= max || cancel.is_cancelled() {
                    break;
                }
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let rel = roots.display(entry.path());
                let name = entry.file_name().to_string_lossy();
                if !matcher.matches(&rel, &name) {
                    continue;
                }
                match &needle {
                    None => {
                        files_matched += 1;
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        results.push(format!("{rel}  ({})", human_size(size)));
                    }
                    // Extracting every PDF in a folder would take minutes.
                    Some(_) if crate::extract::is_document(entry.path()) && !base.is_file() => unread_documents += 1,
                    Some(n) => {
                        let before = results.len();
                        scan_content(entry.path(), n, &rel, &mut results, max);
                        if results.len() > before {
                            files_matched += 1;
                        }
                    }
                }
            }
            let kind = if needle.is_some() { "matching lines" } else { "files" };
            let capped = if results.len() >= max { " (limit reached)" } else { "" };
            let summary = format!("{} {kind} in {files_matched} files{capped}", results.len());
            let body = if results.is_empty() { "(no matches)".to_string() } else { results.join("\n") };
            let note = match unread_documents {
                0 => String::new(),
                n => format!("\n[{n} PDF or Office files here were not searched inside; give one as path to search it]"),
            };
            ToolResult::ok(format!("[{summary}]\n{body}{note}"), summary)
        })
        .await
    }
}

// ---------------------------------------------------------------- fs_duplicates

const MAX_DUPE_FILES: usize = 50_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsDuplicatesArgs {
    /// Folder to scan: relative to the workspace (default ".") or a full path inside an allowed folder (e.g. Downloads).
    #[serde(default)]
    pub path: Option<String>,
    /// Maximum folder depth to scan (default: all subfolders, up to 16). Use 1 for just this folder.
    #[serde(default)]
    pub depth: Option<u32>,
    /// Ignore files smaller than this many bytes (default 1, skips empty files).
    #[serde(default)]
    pub min_size_bytes: Option<u64>,
    /// Include hidden files and folders such as .evals or .git (default false).
    #[serde(default)]
    pub include_hidden: Option<bool>,
    /// Maximum duplicate groups to show (default 50, max 200).
    #[serde(default)]
    pub max_groups: Option<usize>,
}

pub struct FsDuplicates;

#[async_trait]
impl Tool for FsDuplicates {
    fn name(&self) -> &'static str {
        "fs_duplicates"
    }
    fn description(&self) -> &'static str {
        "Find files with identical content (SHA-256) inside any allowed folder, including folders outside the workspace that shell/python cannot see. Skips hidden files and empty files by default. Read-only."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsDuplicatesArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsDuplicatesArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let roots = ctx.roots.clone();
        let cancel = ctx.cancel.clone();
        blocking(move || {
            let input = a.path.as_deref().unwrap_or(".");
            let dir = match roots.resolve_existing(input) {
                Ok(p) => p,
                Err(e) => return ToolResult::err(e.to_string()),
            };
            if !dir.is_dir() {
                return ToolResult::err(format!("not a directory: {input}"));
            }
            let depth = a.depth.unwrap_or(16).clamp(1, 32) as usize;
            let min_size = a.min_size_bytes.unwrap_or(1);
            let max_groups = a.max_groups.unwrap_or(50).clamp(1, 200);
            let walker = WalkBuilder::new(&dir)
                .max_depth(Some(depth))
                .hidden(!a.include_hidden.unwrap_or(false))
                .require_git(false)
                .sort_by_file_path(|x, y| x.cmp(y))
                .build();

            let mut by_size: std::collections::HashMap<u64, Vec<PathBuf>> = std::collections::HashMap::new();
            let mut scanned = 0usize;
            let mut capped = false;
            for entry in walker.flatten() {
                if cancel.is_cancelled() {
                    return ToolResult::err("cancelled by user");
                }
                if entry.depth() == 0 || !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else { continue };
                let size = meta.len();
                if size < min_size {
                    continue;
                }
                if scanned >= MAX_DUPE_FILES {
                    capped = true;
                    break;
                }
                scanned += 1;
                by_size.entry(size).or_default().push(entry.into_path());
            }

            let mut hashed = 0usize;
            let mut skipped = 0usize;
            let mut groups: Vec<(u64, Vec<String>)> = Vec::new();
            for (size, paths) in by_size {
                if paths.len() < 2 {
                    continue;
                }
                let mut by_hash: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
                for p in paths {
                    if cancel.is_cancelled() {
                        return ToolResult::err("cancelled by user");
                    }
                    hashed += 1;
                    match crate::journal::fingerprint_tag(&p) {
                        Ok(h) => by_hash.entry(h).or_default().push(roots.display(&p)),
                        Err(_) => skipped += 1,
                    }
                }
                for (_, mut list) in by_hash {
                    if list.len() > 1 {
                        list.sort();
                        groups.push((size, list));
                    }
                }
            }

            // Biggest reclaimable space first.
            groups.sort_by(|a, b| {
                let wa = (a.1.len() as u64 - 1) * a.0;
                let wb = (b.1.len() as u64 - 1) * b.0;
                wb.cmp(&wa).then_with(|| a.1[0].cmp(&b.1[0]))
            });

            let total_groups = groups.len();
            let extra_files: usize = groups.iter().map(|(_, p)| p.len() - 1).sum();
            let wasted_bytes: u64 = groups.iter().map(|(sz, p)| (p.len() as u64 - 1) * *sz).sum();
            let shown_dir = roots.display(&dir);
            let mut header = format!(
                "[{shown_dir}: {extra_files} duplicate copies in {total_groups} groups, {} reclaimable (scanned {scanned} files, hashed {hashed}",
                human_size(wasted_bytes)
            );
            if skipped > 0 {
                header.push_str(&format!(", skipped {skipped} unreadable/linked"));
            }
            if capped {
                header.push_str(&format!(", stopped at {MAX_DUPE_FILES} files"));
            }
            header.push(')');
            header.push(']');

            let summary = format!("{extra_files} duplicates in {total_groups} groups ({} reclaimable)", human_size(wasted_bytes));
            if groups.is_empty() {
                return ToolResult::ok(format!("{header}\nNo duplicate files found."), summary);
            }
            let mut out = vec![header];
            for (i, (size, paths)) in groups.iter().take(max_groups).enumerate() {
                let wasted = (paths.len() as u64 - 1) * *size;
                out.push(format!("\n{}. {} copies × {} ({} extra):", i + 1, paths.len(), human_size(*size), human_size(wasted)));
                for p in paths {
                    out.push(format!("   - {p}"));
                }
            }
            if total_groups > max_groups {
                out.push(format!("\n… {} more groups not shown (raise max_groups to see them)", total_groups - max_groups));
            }
            out.push("\nTo remove extra copies, keep one file per group and pass the others to fs_trash (Recycle Bin). Identical files inside installers, driver packages or app folders are often all needed; do not remove those.".into());
            ToolResult::ok(out.join("\n"), summary)
        })
        .await
    }
}

// ---------------------------------------------------------------- fs_largest

/// A whole drive takes seconds on an SSD; a slow disk gets a partial answer, not an endless wait.
const LARGEST_TIME_LIMIT: Duration = Duration::from_secs(120);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsLargestArgs {
    /// Folder or whole drive to scan with all its subfolders, e.g. "D:\\" or "docs" (default: the workspace). One drive per call.
    #[serde(default)]
    pub path: Option<String>,
    /// How many files to show (default 20, max 100).
    #[serde(default)]
    pub max_results: Option<usize>,
}

pub struct FsLargest;

/// Scans everything under `dir` (hidden files too; links are not followed) and
/// returns the report. Reads only names and sizes, never file contents.
fn largest_files(dir: &Path, max: usize, limit: Duration, roots: &crate::AllowedRoots, cancel: &CancellationToken) -> ToolResult {
    // The `max` biggest so far, smallest on top. `floor` is the size a file must
    // beat once the heap is full, so most files never take the lock.
    let top: Mutex<BinaryHeap<Reverse<(u64, PathBuf)>>> = Mutex::new(BinaryHeap::new());
    let floor = AtomicU64::new(0);
    let (files, bytes, unread) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let timed_out = AtomicBool::new(false);
    let started = Instant::now();
    WalkBuilder::new(dir).standard_filters(false).follow_links(false).build_parallel().run(|| {
        Box::new(|entry| {
            if cancel.is_cancelled() {
                return WalkState::Quit;
            }
            if started.elapsed() > limit {
                timed_out.store(true, Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                unread.fetch_add(1, Relaxed);
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return WalkState::Continue;
            }
            let Ok(meta) = entry.metadata() else {
                unread.fetch_add(1, Relaxed);
                return WalkState::Continue;
            };
            let size = meta.len();
            files.fetch_add(1, Relaxed);
            bytes.fetch_add(size, Relaxed);
            if size > floor.load(Relaxed) {
                let mut top = top.lock().unwrap();
                top.push(Reverse((size, entry.into_path())));
                if top.len() > max {
                    top.pop();
                }
                if top.len() == max {
                    floor.store(top.peek().map_or(0, |r| r.0.0), Relaxed);
                }
            }
            WalkState::Continue
        })
    });
    if cancel.is_cancelled() {
        return ToolResult::err("cancelled by user");
    }
    let (files, bytes, unread) = (files.into_inner(), bytes.into_inner(), unread.into_inner());
    let mut found: Vec<(u64, PathBuf)> = top.into_inner().unwrap().into_iter().map(|r| r.0).collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut header = format!("[{}: {files} files, {} in total", roots.display(dir), human_size(bytes));
    if unread > 0 {
        header.push_str(&format!("; {unread} files or folders could not be read, so larger files may be missing"));
    }
    if timed_out.into_inner() {
        header.push_str(&format!("; INCOMPLETE: stopped after {} s, so larger files may be missing (scan a subfolder instead)", limit.as_secs()));
    }
    header.push(']');
    let Some((biggest, _)) = found.first() else {
        return ToolResult::ok(format!("{header}\nNo files larger than 0 bytes found."), "no files found");
    };
    let summary = format!("{} largest of {files} files; biggest {}", found.len(), human_size(*biggest));
    let mut out = vec![header];
    for (i, (size, p)) in found.iter().enumerate() {
        out.push(format!("{}. {}  {}", i + 1, human_size(*size), roots.display(p)));
    }
    ToolResult::ok(out.join("\n"), summary)
}

#[async_trait]
impl Tool for FsLargest {
    fn name(&self) -> &'static str {
        "fs_largest"
    }
    fn description(&self) -> &'static str {
        "Find the largest files in a folder or on a whole drive, biggest first, with the total size. Scans a full drive in seconds to a minute and needs no approval; use it instead of find, du or python for questions about file sizes and disk space. Includes hidden files. Read-only."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsLargestArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsLargestArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let roots = ctx.roots.clone();
        let cancel = ctx.cancel.clone();
        blocking(move || {
            let input = a.path.as_deref().unwrap_or(".").trim();
            // "D:" alone means the drive here, not that drive's current folder.
            let drive = matches!(input.as_bytes(), [l, b':'] if l.is_ascii_alphabetic()).then(|| format!("{input}\\"));
            let dir = match roots.resolve_existing(drive.as_deref().unwrap_or(input)) {
                Ok(p) => p,
                Err(e) => return ToolResult::err(e.to_string()),
            };
            if !dir.is_dir() {
                return ToolResult::err(format!("not a directory: {input}"));
            }
            largest_files(&dir, a.max_results.unwrap_or(20).clamp(1, 100), LARGEST_TIME_LIMIT, &roots, &cancel)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AllowedRoots, SandboxConfig};
    use serde_json::json;
    use std::sync::Arc;

    fn ctx() -> (tempfile::TempDir, ToolCtx) {
        let t = tempfile::tempdir().unwrap();
        let ws = t.path().join("ws");
        std::fs::create_dir_all(ws.join("docs")).unwrap();
        std::fs::write(ws.join("README.md"), "# Demo\nThis project says hello.\nline three\n").unwrap();
        std::fs::write(ws.join("docs/guide.md"), "Say HELLO to the guide\n").unwrap();
        std::fs::write(ws.join("data.bin"), [0u8, 1, 2, 3]).unwrap();
        let roots = Arc::new(AllowedRoots::new(&ws, &[], "/workspace").unwrap());
        (t, ToolCtx::new(roots, SandboxConfig::default()))
    }

    #[tokio::test]
    async fn list_shows_dirs_and_files() {
        let (_t, c) = ctx();
        let r = FsList.execute(json!({}), &c).await;
        assert!(r.ok, "{}", r.content);
        assert!(r.content.contains("docs/"));
        assert!(r.content.contains("README.md"));
        let deep = FsList.execute(json!({"depth": 2}), &c).await;
        assert!(deep.content.contains("docs/guide.md"));
    }

    #[tokio::test]
    async fn read_pages_and_refuses_escape_and_binary() {
        let (_t, c) = ctx();
        let r = FsRead.execute(json!({"path":"README.md","max_lines":1}), &c).await;
        assert!(r.ok);
        assert!(r.content.contains("# Demo"));
        assert!(r.content.contains("start_line=2"));
        assert!(!FsRead.execute(json!({"path":"../x"}), &c).await.ok);
        assert!(!FsRead.execute(json!({"path":"data.bin"}), &c).await.ok);
        assert!(!FsRead.execute(json!({"nope": 1}), &c).await.ok);
    }

    #[tokio::test]
    async fn long_pages_stop_at_the_char_budget_with_an_exact_hint() {
        let (t, c) = ctx();
        let line = "x".repeat(49);
        std::fs::write(t.path().join("ws").join("long.txt"), (0..1000).map(|i| format!("{i:04}{line}\n")).collect::<String>()).unwrap();
        let r = FsRead.execute(json!({"path":"long.txt","max_lines":2000}), &c).await;
        assert!(r.ok);
        assert!(r.content.chars().count() < READ_PAGE_CHARS + 200, "{}", r.content.len());
        let shown = r.content.lines().filter(|l| l.ends_with(&line)).count();
        assert!(r.content.contains(&format!("continue with start_line={}", shown + 1)), "{}", &r.content[r.content.len() - 80..]);
        let next = FsRead.execute(json!({"path":"long.txt","start_line": shown + 1, "max_lines": 1}), &c).await;
        assert!(next.content.contains(&format!("{:04}{line}", shown)));
    }

    #[tokio::test]
    async fn search_looks_inside_one_document_and_says_when_it_did_not() {
        let (_d, c) = ctx();
        let doc = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/fixtures/documents/reports/q3.docx");
        std::fs::copy(doc, c.roots.workspace().join("q3.docx")).unwrap();
        let r = FsSearch.execute(json!({"content": "q3"}), &c).await;
        assert!(r.content.contains("1 PDF or Office files here were not searched inside"), "{}", r.content);
        let r = FsSearch.execute(json!({"content": "q3", "path": "q3.docx"}), &c).await;
        assert!(r.content.contains("q3.docx:") && !r.content.contains("not searched"), "{}", r.content);
    }

    #[tokio::test]
    async fn search_by_glob_and_content() {
        let (_t, c) = ctx();
        let r = FsSearch.execute(json!({"pattern":"**/*.md"}), &c).await;
        assert!(r.content.contains("docs/guide.md") && r.content.contains("README.md"), "{}", r.content);
        let r = FsSearch.execute(json!({"content":"hello"}), &c).await;
        assert!(r.content.contains("README.md:2:"), "{}", r.content);
        assert!(r.content.contains("docs/guide.md:1:"));
        let r = FsSearch.execute(json!({"pattern":"guide"}), &c).await;
        assert!(r.content.contains("docs/guide.md") && !r.content.contains("README"));
    }

    #[tokio::test]
    async fn duplicates_groups_by_sha256_and_skips_hidden_and_empty() {
        let (t, c) = ctx();
        let ws = t.path().join("ws");
        std::fs::write(ws.join("copy1.txt"), "same content").unwrap();
        std::fs::write(ws.join("docs/copy2.txt"), "same content").unwrap();
        std::fs::write(ws.join("unique.txt"), "same length!").unwrap();
        std::fs::write(ws.join("empty1.txt"), "").unwrap();
        std::fs::write(ws.join("empty2.txt"), "").unwrap();
        std::fs::create_dir_all(ws.join(".evals")).unwrap();
        std::fs::write(ws.join(".evals/copy3.txt"), "same content").unwrap();
        let r = FsDuplicates.execute(json!({}), &c).await;
        assert!(r.ok, "{}", r.content);
        assert!(r.content.contains("1 duplicate copies in 1 groups"), "{}", r.content);
        assert!(r.content.contains("copy1.txt") && r.content.contains("docs/copy2.txt"), "{}", r.content);
        assert!(!r.content.contains("unique.txt") && !r.content.contains("empty1.txt") && !r.content.contains(".evals"), "{}", r.content);
    }

    #[tokio::test]
    async fn largest_lists_biggest_first_with_hidden_files() {
        let (t, c) = ctx();
        let ws = t.path().join("ws");
        std::fs::create_dir_all(ws.join(".cache")).unwrap();
        std::fs::write(ws.join(".gitignore"), "*.iso\n").unwrap();
        std::fs::write(ws.join("docs/big.iso"), vec![0u8; 5000]).unwrap();
        std::fs::write(ws.join(".cache/mid.bin"), vec![0u8; 3000]).unwrap();
        std::fs::write(ws.join("small.bin"), vec![0u8; 1000]).unwrap();
        let r = FsLargest.execute(json!({"max_results": 2}), &c).await;
        assert!(r.ok, "{}", r.content);
        let lines: Vec<_> = r.content.lines().collect();
        assert_eq!(lines[1..], ["1. 4.9 KB  docs/big.iso", "2. 2.9 KB  .cache/mid.bin"], "{}", r.content);
        assert!(lines[0].starts_with("[.: 7 files, "), "{}", lines[0]);
        assert_eq!(r.summary, "2 largest of 7 files; biggest 4.9 KB");
        let r = FsLargest.execute(json!({"path": "docs"}), &c).await;
        assert!(r.content.contains("big.iso") && !r.content.contains("small.bin"), "{}", r.content);
    }

    #[tokio::test]
    async fn largest_stays_in_the_allowed_folders_and_reports_partial_scans() {
        let (t, c) = ctx();
        std::fs::write(t.path().join("outside.bin"), vec![0u8; 9000]).unwrap();
        for p in ["..", "C:", "C:\\", "/mnt/c", "README.md", "nope"] {
            let r = FsLargest.execute(json!({"path": p}), &c).await;
            assert!(!r.ok, "{p}: {}", r.content);
        }
        let ws = c.roots.workspace();
        #[cfg(windows)]
        {
            // A junction inside the folder is not followed out of it.
            let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(ws.join("link")).arg(t.path()).output().unwrap();
            assert!(made.status.success());
        }
        let r = FsLargest.execute(json!({}), &c).await;
        assert!(r.ok && !r.content.contains("outside.bin"), "{}", r.content);
        let r = largest_files(ws, 5, Duration::ZERO, &c.roots, &c.cancel);
        assert!(r.ok && r.content.contains("INCOMPLETE"), "{}", r.content);
        c.cancel.cancel();
        assert!(!FsLargest.execute(json!({}), &c).await.ok);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn largest_accepts_a_bare_drive_letter() {
        let (t, c) = ctx();
        let roots = Arc::new(AllowedRoots::new(t.path().join("ws"), &[], "/workspace").unwrap().with_allow_all(true));
        let c = ToolCtx { roots, ..c };
        c.cancel.cancel(); // only the path matters: the scan stops at once
        for p in ["C:", "c:", "C:\\", "/mnt/c"] {
            let r = FsLargest.execute(json!({"path": p}), &c).await;
            assert!(r.content.contains("cancelled"), "{p}: {}", r.content);
        }
    }
}
