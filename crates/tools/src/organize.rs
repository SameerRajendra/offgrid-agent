//! `fs_organize` (mkdir / move / rename / copy as one plan, one approval,
//! undoable) and `fs_trash` (Recycle Bin, Dangerous).
//!
//! A plan is first applied to a virtual copy of the affected folders. That
//! catches every conflict before anything moves, yields the before/after tree
//! for the preview, and fixes the exact primitive steps that are journaled.

use std::collections::{BTreeMap, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::journal::{Recorder, copy_recursive, fingerprint_tag, move_entry, undo_plan};
use crate::{AllowedRoots, Preview, RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

const MAX_OPS: usize = 500;
/// Entries the virtual tree may load (a moved folder's whole subtree is loaded).
const MAX_ENTRIES: usize = 20_000;
const TREE_DEPTH: usize = 3;
const TREE_LINES: usize = 60;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct OrganizeOp {
    /// mkdir, move, rename or copy.
    pub op: String,
    /// Source path (move, rename, copy).
    #[serde(default)]
    pub from: Option<String>,
    /// Target path. For move and copy, an existing folder (or one made earlier in the plan) means "into that folder". For rename, a bare name (no folder) keeps the item in its folder.
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsOrganizeArgs {
    /// Operations, applied in order as one plan. Missing parent folders are created. Nothing is ever overwritten or deleted.
    pub ops: Vec<OrganizeOp>,
}

/// One primitive step, as journaled.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub op: &'static str,
    pub src: Option<PathBuf>,
    pub dst: PathBuf,
}

/// The folders under the allowed roots as the plan sees them: path → is_dir.
#[derive(Clone)]
struct Vfs {
    entries: BTreeMap<PathBuf, bool>,
    loaded: HashSet<PathBuf>,
}

impl Vfs {
    fn new(roots: &AllowedRoots) -> Self {
        let mut entries = BTreeMap::new();
        for r in roots.roots() {
            entries.insert(r.clone(), true);
        }
        Self { entries, loaded: HashSet::new() }
    }

    fn is_dir(&self, p: &Path) -> bool {
        self.entries.get(p) == Some(&true)
    }

    /// Reads a folder's children from disk the first time it is needed.
    fn load_dir(&mut self, d: &Path) -> Result<(), String> {
        if self.loaded.contains(d) || !self.is_dir(d) {
            return Ok(());
        }
        self.loaded.insert(d.to_path_buf());
        let Ok(rd) = std::fs::read_dir(d) else { return Ok(()) };
        for e in rd.flatten() {
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            self.entries.insert(e.path(), is_dir);
        }
        if self.entries.len() > MAX_ENTRIES {
            return Err(format!("the plan touches more than {MAX_ENTRIES} files and folders; split it up"));
        }
        Ok(())
    }

    /// Loads every ancestor of `p` (from its root down) so lookups are exact.
    fn load_to(&mut self, roots: &AllowedRoots, p: &Path) -> Result<(), String> {
        let root = match roots.roots().iter().find(|r| p.starts_with(r)).cloned() {
            Some(r) => r,
            None if roots.allow_all() => {
                let r = p.ancestors().last().map(Path::to_path_buf).ok_or_else(|| format!("invalid path {}", p.display()))?;
                self.entries.entry(r.clone()).or_insert(true);
                r
            }
            None => return Err(format!("{} is outside the allowed folders", p.display())),
        };
        let mut cur = root.clone();
        self.load_dir(&cur)?;
        if let Ok(rest) = p.parent().unwrap_or(p).strip_prefix(&root) {
            for c in rest.components() {
                cur.push(c);
                self.load_dir(&cur)?;
            }
        }
        Ok(())
    }

    fn load_subtree(&mut self, d: &Path) -> Result<(), String> {
        if !self.is_dir(d) {
            return Ok(());
        }
        self.load_dir(d)?;
        let kids: Vec<PathBuf> = self.children(d).into_iter().filter(|(_, dir)| *dir).map(|(p, _)| p).collect();
        for k in kids {
            self.load_subtree(&k)?;
        }
        Ok(())
    }

    /// Loads `d` and its subfolders down to `levels` deep, for the preview.
    fn load_levels(&mut self, d: &Path, levels: usize) -> Result<(), String> {
        if levels == 0 {
            return Ok(());
        }
        self.load_dir(d)?;
        let kids: Vec<PathBuf> = self.children(d).into_iter().filter(|(_, dir)| *dir).map(|(p, _)| p).collect();
        for k in kids {
            self.load_levels(&k, levels - 1)?;
        }
        Ok(())
    }

    fn exists(&self, p: &Path) -> bool {
        self.entries.contains_key(p)
    }

    fn descendants(&self, d: &Path) -> Vec<(PathBuf, bool)> {
        self.entries
            .range::<Path, _>((Bound::Excluded(d), Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(d))
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    fn children(&self, d: &Path) -> Vec<(PathBuf, bool)> {
        self.descendants(d).into_iter().filter(|(k, _)| k.parent() == Some(d)).collect()
    }

    /// Moves (or copies) an entry and its subtree to `dst`.
    fn relocate(&mut self, src: &Path, dst: &Path, keep_source: bool) {
        let is_dir = self.is_dir(src);
        let subtree = self.descendants(src);
        if !keep_source {
            self.entries.remove(src);
            for (k, _) in &subtree {
                self.entries.remove(k);
            }
        }
        self.entries.insert(dst.to_path_buf(), is_dir);
        for (k, v) in subtree {
            let rel = k.strip_prefix(src).unwrap().to_path_buf();
            self.entries.insert(dst.join(rel), v);
        }
        let moved_loaded: Vec<PathBuf> = self.loaded.iter().filter(|l| l.starts_with(src)).cloned().collect();
        for l in moved_loaded {
            let rel = l.strip_prefix(src).unwrap().to_path_buf();
            if !keep_source {
                self.loaded.remove(&l);
            }
            self.loaded.insert(dst.join(rel));
        }
    }

    fn render(&self, roots: &AllowedRoots, d: &Path) -> String {
        let mut lines = vec![format!("{}/", roots.display(d))];
        let mut more = 0usize;
        self.render_into(d, 1, &mut lines, &mut more);
        if more > 0 {
            lines.push(format!("  … {more} more"));
        }
        lines.join("\n")
    }

    fn render_into(&self, d: &Path, depth: usize, lines: &mut Vec<String>, more: &mut usize) {
        let mut kids = self.children(d);
        kids.sort_by_key(|(p, dir)| (!dir, p.file_name().map(|n| n.to_string_lossy().to_lowercase())));
        for (p, dir) in kids {
            if lines.len() >= TREE_LINES {
                *more += 1;
                continue;
            }
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            lines.push(format!("{}{}{}", "  ".repeat(depth), name, if dir { "/" } else { "" }));
            if dir && depth < TREE_DEPTH {
                // a folder never read from disk is shown without contents
                if self.loaded.contains(&p) {
                    self.render_into(&p, depth + 1, lines, more);
                }
            }
        }
    }
}

/// A validated plan: its primitive steps and before/after trees.
pub struct Plan {
    pub steps: Vec<Step>,
    pub before: String,
    pub after: String,
    pub ops: Vec<String>,
    pub notes: Vec<String>,
}

/// Validates `ops` against the current files; errors explain how to fix the call.
pub fn plan(roots: &AllowedRoots, ops: &[OrganizeOp]) -> Result<Plan, String> {
    if ops.is_empty() {
        return Err("ops is empty".into());
    }
    if ops.len() > MAX_OPS {
        return Err(format!("more than {MAX_OPS} operations; split the plan"));
    }
    let mut vfs = Vfs::new(roots);
    let resolve = |s: &str| roots.resolve_new(s).map_err(|e| e.to_string());

    // Resolve paths up front and load what the preview should show.
    let mut affected: Vec<PathBuf> = Vec::new();
    let mut resolved = Vec::new();
    for (i, o) in ops.iter().enumerate() {
        let n = i + 1;
        let from = match (o.op.as_str(), &o.from) {
            ("mkdir", _) => None,
            ("move" | "rename" | "copy", Some(f)) => Some(resolve(f).map_err(|e| format!("op {n}: {e}"))?),
            ("move" | "rename" | "copy", None) => return Err(format!("op {n} ({}) needs \"from\"", o.op)),
            (other, _) => return Err(format!("op {n}: unknown op {other:?}; use mkdir, move, rename or copy")),
        };
        // "rename photos/A.JPG to a.jpg" means photos/a.jpg, not a.jpg in the workspace root.
        let bare = !o.to.contains(['/', '\\', ':']) && o.to != "." && o.to != "..";
        let target = match (&from, o.op.as_str()) {
            (Some(f), "rename") if bare => f.parent().map(|d| d.join(&o.to).to_string_lossy().into_owned()).unwrap_or_else(|| o.to.clone()),
            _ => o.to.clone(),
        };
        let to = resolve(&target).map_err(|e| format!("op {n}: {e}"))?;
        for p in from.iter().chain(std::iter::once(&to)) {
            vfs.load_to(roots, p)?;
            if let Some(parent) = p.parent() {
                affected.push(parent.to_path_buf());
            }
        }
        if o.op == "mkdir" || vfs.is_dir(&to) {
            affected.push(to.clone());
        }
        resolved.push((o.op.clone(), from, to));
    }
    affected.sort();
    affected.dedup();
    // Keep the outermost folders; a nested one shows inside its parent's tree.
    let shown: Vec<PathBuf> = affected
        .iter()
        .filter(|a| !affected.iter().any(|b| b != *a && a.starts_with(b) && a.components().count() - b.components().count() < TREE_DEPTH))
        .filter(|a| vfs.exists(a))
        .cloned()
        .collect();
    for d in &shown {
        vfs.load_levels(d, TREE_DEPTH)?;
    }
    let before_vfs = vfs.clone();

    let mut steps = Vec::new();
    let mut lines = Vec::new();
    let mut notes = Vec::new();
    let ensure_parents = |vfs: &mut Vfs, steps: &mut Vec<Step>, p: &Path| -> Result<(), String> {
        let mut missing = Vec::new();
        let mut cur = p.parent();
        while let Some(d) = cur {
            if vfs.exists(d) {
                if !vfs.is_dir(d) {
                    return Err(format!("{} is a file, not a folder", roots.display(d)));
                }
                break;
            }
            missing.push(d.to_path_buf());
            cur = d.parent();
        }
        for d in missing.into_iter().rev() {
            vfs.entries.insert(d.clone(), true);
            vfs.loaded.insert(d.clone());
            steps.push(Step { op: "mkdir", src: None, dst: d });
        }
        Ok(())
    };

    for (i, (op, from, to)) in resolved.into_iter().enumerate() {
        let n = i + 1;
        let shown_to = roots.display(&to);
        match op.as_str() {
            "mkdir" => {
                if vfs.exists(&to) {
                    if !vfs.is_dir(&to) {
                        return Err(format!("op {n}: {shown_to} exists and is a file"));
                    }
                    notes.push(format!("op {n}: {shown_to} already exists; skipped"));
                    continue;
                }
                ensure_parents(&mut vfs, &mut steps, &to)?;
                vfs.entries.insert(to.clone(), true);
                vfs.loaded.insert(to.clone());
                steps.push(Step { op: "mkdir", src: None, dst: to.clone() });
                lines.push(format!("mkdir {shown_to}"));
            }
            "move" | "rename" | "copy" => {
                let from = from.unwrap();
                let shown_from = roots.display(&from);
                if !vfs.exists(&from) {
                    return Err(format!("op {n}: {shown_from} does not exist (at this point in the plan){}", did_you_mean(roots, &from)));
                }
                if roots.roots().contains(&from) || from.parent().is_none() {
                    return Err(format!("op {n}: cannot {op} a root folder"));
                }
                // "into an existing folder" for move and copy; rename always names the target
                let mut dst = to.clone();
                if op != "rename" && vfs.is_dir(&to) {
                    dst = to.join(from.file_name().unwrap());
                }
                if dst == from {
                    notes.push(format!("op {n}: {shown_from} is already there; skipped"));
                    continue;
                }
                if dst.starts_with(&from) {
                    return Err(format!("op {n}: cannot put {shown_from} inside itself"));
                }
                vfs.load_to(roots, &dst)?;
                if vfs.exists(&dst) {
                    return Err(format!("op {n}: {} already exists; nothing is overwritten. Pick another name.", roots.display(&dst)));
                }
                ensure_parents(&mut vfs, &mut steps, &dst)?;
                vfs.load_subtree(&from)?;
                let keep = op == "copy";
                vfs.relocate(&from, &dst, keep);
                let prim = if keep { "copy" } else { "move" };
                steps.push(Step { op: prim, src: Some(from.clone()), dst: dst.clone() });
                lines.push(format!("{op} {shown_from} → {}", roots.display(&dst)));
            }
            _ => unreachable!(),
        }
    }
    if steps.is_empty() {
        return Err(format!("nothing to do: {}", notes.join("; ")));
    }
    let trees = |v: &Vfs| shown.iter().filter(|d| v.exists(d)).map(|d| v.render(roots, d)).collect::<Vec<_>>().join("\n");
    Ok(Plan { steps, before: trees(&before_vfs), after: trees(&vfs), ops: lines, notes })
}

/// " Did you mean …?" for a missing path whose file name exists elsewhere
/// (models often drop the folder: "a.jpg" for "photos/a.jpg").
fn did_you_mean(roots: &AllowedRoots, missing: &Path) -> String {
    let Some(name) = missing.file_name() else { return String::new() };
    let mut hits = Vec::new();
    let mut queue: Vec<(PathBuf, usize)> = roots.roots().iter().map(|r| (r.clone(), 0)).collect();
    let mut seen = 0usize;
    while let Some((d, depth)) = queue.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            seen += 1;
            let p = e.path();
            if e.file_name().eq_ignore_ascii_case(name) && p != missing {
                hits.push(roots.display(&p));
            }
            if depth < 4 && e.file_type().is_ok_and(|t| t.is_dir()) {
                queue.push((p, depth + 1));
            }
        }
        if seen > 5000 || hits.len() >= 3 {
            break;
        }
    }
    if hits.is_empty() {
        String::new()
    } else {
        hits.sort();
        format!(". Paths are relative to the workspace; did you mean {}?", hits.join(" or "))
    }
}

fn do_step(s: &Step) -> std::io::Result<()> {
    if std::fs::symlink_metadata(&s.dst).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} appeared since the plan was checked", s.dst.display())));
    }
    match s.op {
        "mkdir" => std::fs::create_dir(&s.dst),
        "copy" => copy_recursive(s.src.as_ref().unwrap(), &s.dst),
        "move" => move_entry(s.src.as_ref().unwrap(), &s.dst),
        _ => unreachable!(),
    }
}

#[cfg(test)]
thread_local! {
    /// Makes step N fail, to test rollback.
    static FAIL_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Carries out a validated plan under the journal; rolls back on failure.
fn apply(ctx: &ToolCtx, summary: &str, steps: &[Step]) -> Result<String, String> {
    let store = ctx.store.as_deref().ok_or("organize needs the store (for undo)")?;
    let err = |e: anyhow::Error| format!("journal: {e:#}");
    let mut rec = Recorder::start(store, "organize", &ctx.session_id, &ctx.run_id, &ctx.call_id, summary).map_err(err)?;
    for (i, s) in steps.iter().enumerate() {
        let seq = rec.intend(s.op, s.src.as_deref(), &s.dst, None).map_err(err)?;
        #[cfg(test)]
        let r = if FAIL_AT.with(|f| f.get()) == Some(i) { Err(std::io::Error::other("injected failure")) } else { do_step(s) };
        #[cfg(not(test))]
        let r = do_step(s);
        if let Err(e) = r {
            let what = format!("step {} ({} {}) failed: {e}", i + 1, s.op, ctx.roots.display(&s.dst));
            let rb = undo_plan(store, &ctx.roots, &rec.plan_id);
            let _ = rec.finish("rolled_back");
            return Err(match rb {
                Ok(_) => format!("{what}. The {i} steps already done were rolled back; nothing changed."),
                Err(e2) => format!("{what}. Rolling back the {i} steps already done also failed: {e2}. Plan {} is partly applied.", rec.plan_id),
            });
        }
        let after = if s.op == "copy" { fingerprint_tag(&s.dst).ok() } else { None };
        rec.done(seq, after.as_deref()).map_err(err)?;
    }
    rec.finish("applied").map_err(err)?;
    Ok(rec.plan_id)
}

fn tier_for_paths<'a>(ctx: &ToolCtx, paths: impl Iterator<Item = &'a str>) -> RiskTier {
    let ws = ctx.roots.workspace();
    for p in paths {
        if let Ok(r) = ctx.roots.resolve_new(p)
            && !r.starts_with(ws)
        {
            return RiskTier::Dangerous;
        }
    }
    RiskTier::Write
}

pub struct FsOrganize;

#[async_trait]
impl Tool for FsOrganize {
    fn name(&self) -> &'static str {
        "fs_organize"
    }
    fn description(&self) -> &'static str {
        "Create folders and move, rename or copy files and folders as one plan. The user sees the folder tree before and after and approves once; the whole plan can be undone. Never overwrites or deletes: to delete files use fs_trash, not a move to /dev/null or NUL."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsOrganizeArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Write
    }
    fn risk_for(&self, args: &Value, ctx: &ToolCtx) -> RiskTier {
        let Ok(a) = serde_json::from_value::<FsOrganizeArgs>(args.clone()) else { return RiskTier::Write };
        tier_for_paths(ctx, a.ops.iter().flat_map(|o| o.from.as_deref().into_iter().chain(std::iter::once(o.to.as_str()))))
    }
    async fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<Preview> {
        let a: FsOrganizeArgs = serde_json::from_value(args.clone()).ok()?;
        let roots = ctx.roots.clone();
        let p = tokio::task::spawn_blocking(move || plan(&roots, &a.ops)).await.ok()?;
        Some(match p {
            Ok(p) => {
                let mut ops = p.ops;
                ops.extend(p.notes);
                Preview::Tree { before: p.before, after: p.after, ops }
            }
            Err(reason) => Preview::Invalid { reason },
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsOrganizeArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let ctx2 = ctx.clone();
        tokio::task::spawn_blocking(move || {
            // Checked again: files may have changed while the user looked at the preview.
            let p = match plan(&ctx2.roots, &a.ops) {
                Ok(p) => p,
                Err(e) => return ToolResult::err(e),
            };
            let n_moves = p.steps.iter().filter(|s| s.op == "move").count();
            let n_copies = p.steps.iter().filter(|s| s.op == "copy").count();
            let n_dirs = p.steps.iter().filter(|s| s.op == "mkdir").count();
            let summary = format!("{n_moves} moved, {n_copies} copied, {n_dirs} folders created");
            match apply(&ctx2, &summary, &p.steps) {
                Ok(plan_id) => {
                    let mut body = format!("Done: {summary}.\n{}\n\nResulting tree:\n{}", p.ops.join("\n"), p.after);
                    if !p.notes.is_empty() {
                        body.push_str(&format!("\n\nNotes:\n{}", p.notes.join("\n")));
                    }
                    ToolResult::ok(body, summary).with_plan(Some(plan_id))
                }
                Err(e) => ToolResult::err(e),
            }
        })
        .await
        .unwrap_or_else(|e| ToolResult::err(format!("fs_organize panicked: {e}")))
    }
}

// ---------------------------------------------------------------- fs_trash

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FsTrashArgs {
    /// Files or folders to move to the Recycle Bin.
    pub paths: Vec<String>,
}

pub struct FsTrash;

fn trash_targets(roots: &AllowedRoots, paths: &[String]) -> Result<Vec<PathBuf>, String> {
    if paths.is_empty() {
        return Err("paths is empty".into());
    }
    let mut out = Vec::new();
    for p in paths {
        let r = roots.resolve_existing(p).map_err(|e| e.to_string())?;
        if roots.roots().contains(&r) || r.parent().is_none() {
            return Err(format!("{p} is a root folder; it cannot be trashed"));
        }
        out.push(r);
    }
    Ok(out)
}

#[async_trait]
impl Tool for FsTrash {
    fn name(&self) -> &'static str {
        "fs_trash"
    }
    fn description(&self) -> &'static str {
        "Move files or folders to the Windows Recycle Bin (never a permanent delete). Needs approval; the user restores from the Recycle Bin if needed."
    }
    fn parameters(&self) -> Value {
        schema_of::<FsTrashArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Dangerous
    }
    async fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<Preview> {
        let a: FsTrashArgs = serde_json::from_value(args.clone()).ok()?;
        Some(match trash_targets(&ctx.roots, &a.paths) {
            Ok(t) => Preview::Tree {
                before: String::new(),
                after: String::new(),
                ops: t.iter().map(|p| format!("trash {}{}", ctx.roots.display(p), if p.is_dir() { "/ (folder and everything in it)" } else { "" })).collect(),
            },
            Err(reason) => Preview::Invalid { reason },
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: FsTrashArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let roots = ctx.roots.clone();
        tokio::task::spawn_blocking(move || {
            let targets = match trash_targets(&roots, &a.paths) {
                Ok(t) => t,
                Err(e) => return ToolResult::err(e),
            };
            match trash::delete_all(&targets) {
                Ok(()) => {
                    let names: Vec<String> = targets.iter().map(|p| roots.display(p)).collect();
                    ToolResult::ok(format!("Moved to the Recycle Bin: {}", names.join(", ")), format!("{} item(s) to the Recycle Bin", names.len()))
                }
                Err(e) => ToolResult::err(format!("could not move to the Recycle Bin: {e}")),
            }
        })
        .await
        .unwrap_or_else(|e| ToolResult::err(format!("fs_trash panicked: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxConfig;
    use serde_json::json;
    use std::sync::Arc;

    fn setup() -> (tempfile::TempDir, ToolCtx, Arc<store::Store>) {
        let t = tempfile::tempdir().unwrap();
        let ws = t.path().join("ws");
        for f in ["inbox/a.pdf", "inbox/b.pdf", "inbox/notes.txt", "inbox/pics/c.jpg", "keep.txt"] {
            let p = ws.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, f).unwrap();
        }
        let st = Arc::new(store::Store::open_in_memory(&t.path().join("art")).unwrap());
        let roots = Arc::new(AllowedRoots::new(&ws, &[], "/workspace").unwrap());
        let ctx = ToolCtx { store: Some(st.clone()), ..ToolCtx::new(roots, SandboxConfig::default()) };
        (t, ctx, st)
    }

    fn snapshot(root: &Path) -> Vec<String> {
        let mut v: Vec<String> = walk(root).into_iter().map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")).collect();
        v.sort();
        v
    }
    fn walk(d: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        for e in std::fs::read_dir(d).unwrap().flatten() {
            out.push(e.path());
            if e.path().is_dir() {
                out.extend(walk(&e.path()));
            }
        }
        out
    }

    fn sort_ops() -> Value {
        json!({"ops": [
            {"op":"mkdir","to":"sorted/docs"},
            {"op":"move","from":"inbox/a.pdf","to":"sorted/docs"},
            {"op":"move","from":"inbox/b.pdf","to":"sorted/docs/b-renamed.pdf"},
            {"op":"move","from":"inbox/pics","to":"sorted/images"},
            {"op":"rename","from":"sorted/images/c.jpg","to":"sorted/images/cat.jpg"},
            {"op":"copy","from":"inbox/notes.txt","to":"sorted"}
        ]})
    }

    #[tokio::test]
    async fn plan_preview_apply_and_undo_restore_the_exact_tree() {
        let (_t, ctx, st) = setup();
        let ws = ctx.roots.workspace().to_path_buf();
        let original = snapshot(&ws);

        let p = FsOrganize.preview(&sort_ops(), &ctx).await.unwrap();
        let Preview::Tree { before, after, ops } = p else { panic!("{p:?}") };
        assert!(before.contains("inbox/") && before.contains("a.pdf") && before.contains("c.jpg") && !before.contains("sorted"), "{before}");
        assert!(after.contains("sorted/") && after.contains("docs/") && after.contains("b-renamed.pdf") && after.contains("cat.jpg"), "{after}");
        assert_eq!(ops.len(), 6, "{ops:?}");
        assert_eq!(snapshot(&ws), original, "preview changes nothing");

        let r = FsOrganize.execute(sort_ops(), &ctx).await;
        assert!(r.ok, "{}", r.content);
        assert!(ws.join("sorted/docs/a.pdf").exists() && ws.join("sorted/docs/b-renamed.pdf").exists());
        assert!(ws.join("sorted/images/cat.jpg").exists() && !ws.join("inbox/pics").exists());
        assert!(ws.join("sorted/notes.txt").exists() && ws.join("inbox/notes.txt").exists());

        undo_plan(&st, &ctx.roots, r.plan_id.as_deref().unwrap()).unwrap();
        assert_eq!(snapshot(&ws), original, "undo restores the exact tree");
    }

    #[tokio::test]
    async fn conflicts_are_caught_before_anything_moves() {
        let (_t, ctx, _st) = setup();
        let ws = ctx.roots.workspace().to_path_buf();
        let original = snapshot(&ws);
        let cases = [
            (json!({"ops":[{"op":"move","from":"inbox/a.pdf","to":"keep.txt"}]}), "already exists"),
            (json!({"ops":[{"op":"move","from":"inbox/a.pdf","to":"x/"},{"op":"move","from":"inbox/a.pdf","to":"y/"}]}), "does not exist"),
            (json!({"ops":[{"op":"rename","from":"notes.txt","to":"n.txt"}]}), "did you mean inbox/notes.txt?"),
            (json!({"ops":[{"op":"move","from":"inbox/a.pdf","to":"/dev/null"}]}), "use fs_trash"),
            (json!({"ops":[{"op":"move","from":"inbox","to":"inbox/sub"}]}), "inside itself"),
            (json!({"ops":[{"op":"move","from":"../outside","to":"x"}]}), "op 1"),
            (json!({"ops":[{"op":"delete","to":"keep.txt"}]}), "unknown op"),
            (json!({"ops":[{"op":"mkdir","to":"inbox"}]}), "nothing to do"),
        ];
        for (args, want) in cases {
            let r = FsOrganize.execute(args.clone(), &ctx).await;
            assert!(!r.ok && r.content.contains(want), "{args}: {}", r.content);
        }
        assert_eq!(snapshot(&ws), original);
    }

    #[tokio::test]
    async fn a_failure_mid_plan_rolls_back() {
        let (_t, ctx, st) = setup();
        let ws = ctx.roots.workspace().to_path_buf();
        let original = snapshot(&ws);
        FAIL_AT.with(|f| f.set(Some(4)));
        // spawn_blocking runs on another thread, so apply directly here
        let p = plan(&ctx.roots, &serde_json::from_value::<FsOrganizeArgs>(sort_ops()).unwrap().ops).unwrap();
        let e = apply(&ctx, "test", &p.steps).unwrap_err();
        FAIL_AT.with(|f| f.set(None));
        assert!(e.contains("rolled back"), "{e}");
        assert_eq!(snapshot(&ws), original);
        let plans = st.conn().query_row("SELECT status FROM plans", [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(plans, "rolled_back");
    }

    #[tokio::test]
    async fn undo_copy_refuses_when_copied_dir_changed() {
        let (_t, ctx, st) = setup();
        let ws = ctx.roots.workspace();
        let r = FsOrganize.execute(json!({"ops":[{"op":"copy","from":"inbox","to":"backup"}]}), &ctx).await;
        assert!(r.ok, "{}", r.content);
        let plan_id = r.plan_id.unwrap();
        std::fs::write(ws.join("backup/notes.txt"), "edited by user").unwrap();
        let err = undo_plan(&st, &ctx.roots, &plan_id).unwrap_err();
        assert!(err.contains("changed after"), "{err}");
        assert_eq!(std::fs::read_to_string(ws.join("backup/notes.txt")).unwrap(), "edited by user");
    }

    #[tokio::test]
    async fn trash_refuses_roots_and_missing_paths() {
        let (_t, ctx, _st) = setup();
        assert!(!FsTrash.execute(json!({"paths":["."]}), &ctx).await.ok);
        assert!(!FsTrash.execute(json!({"paths":["nope.txt"]}), &ctx).await.ok);
        assert!(matches!(FsTrash.preview(&json!({"paths":["keep.txt"]}), &ctx).await, Some(Preview::Tree { .. })));
    }

    #[tokio::test]
    async fn renaming_to_a_bare_name_keeps_the_folder() {
        let (_t, ctx, _st) = setup();
        let ws = ctx.roots.workspace().to_path_buf();
        let r = FsOrganize.execute(json!({"ops":[{"op":"rename","from":"inbox/notes.txt","to":"Notes.md"},{"op":"move","from":"inbox/a.pdf","to":"a.pdf"}]}), &ctx).await;
        assert!(r.ok, "{}", r.content);
        assert!(ws.join("inbox/Notes.md").is_file() && !ws.join("Notes.md").exists(), "rename stays in inbox/");
        assert!(ws.join("a.pdf").is_file(), "move still means the path as given");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn moving_a_file_in_use_fails_cleanly() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_t, ctx, st) = setup();
        let ws = ctx.roots.workspace().to_path_buf();
        // Readers allowed but not rename/delete, as many programs hold an open file:
        // a copy would succeed, the rename and the delete fail.
        const FILE_SHARE_READ: u32 = 1;
        let lock = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(ws.join("inbox/a.pdf")).unwrap();
        let r = FsOrganize.execute(json!({"ops":[{"op":"move","from":"inbox/a.pdf","to":"inbox/pics/"}]}), &ctx).await;
        drop(lock);
        assert!(!r.ok, "{}", r.content);
        assert!(ws.join("inbox/a.pdf").exists(), "source must stay");
        assert!(!ws.join("inbox/pics/a.pdf").exists(), "no copy may be left behind");
        let _ = st;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn copy_refuses_junctions() {
        let (t, ctx, _st) = setup();
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "nope").unwrap();
        let link = ctx.roots.workspace().join("inbox/link");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", link.to_str().unwrap(), outside.to_str().unwrap()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("mklink /J unavailable; skipping");
            return;
        }
        let r = FsOrganize.execute(json!({"ops":[{"op":"copy","from":"inbox","to":"copied"}]}), &ctx).await;
        assert!(!r.ok && r.content.contains("junction"), "{}", r.content);
        assert!(!ctx.roots.workspace().join("copied/link/secret.txt").exists());
    }
}
