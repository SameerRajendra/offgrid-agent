//! Undo journal: every file change is recorded in the store before it is
//! made, grouped in a plan, so the whole plan can be reverted later.

use std::path::{Path, PathBuf};

use store::{JournalEntry, Store};

use crate::AllowedRoots;

/// Records one plan's steps as they are carried out.
pub struct Recorder<'a> {
    store: &'a Store,
    pub plan_id: String,
    seq: u32,
}

impl<'a> Recorder<'a> {
    pub fn start(store: &'a Store, kind: &str, session_id: &str, run_id: &str, call_id: &str, summary: &str) -> anyhow::Result<Self> {
        let plan_id = store.create_plan(kind, session_id, run_id, call_id, summary)?;
        Ok(Self { store, plan_id, seq: 0 })
    }

    /// Writes the intent before acting; returns its sequence number.
    pub fn intend(&mut self, op: &str, src: Option<&Path>, dst: &Path, backup: Option<String>) -> anyhow::Result<u32> {
        let seq = self.seq;
        self.seq += 1;
        self.store.add_journal(
            &self.plan_id,
            &JournalEntry { seq, op: op.into(), src: src.map(|p| p.display().to_string()), dst: dst.display().to_string(), backup, after: None, done: false },
        )?;
        Ok(seq)
    }

    pub fn done(&self, seq: u32, after: Option<&str>) -> anyhow::Result<()> {
        self.store.mark_journal_done(&self.plan_id, seq, after)
    }

    pub fn finish(&self, status: &str) -> anyhow::Result<()> {
        self.store.set_plan_status(&self.plan_id, status)
    }
}

/// Records a single file write (with the folders it created) as an "edit" plan.
/// Returns the plan id. `old` is the previous content when the file existed.
#[allow(clippy::too_many_arguments)]
pub fn write_with_journal(
    store: Option<&Store>,
    ids: (&str, &str, &str),
    summary: &str,
    path: &Path,
    old: Option<&[u8]>,
    new: &[u8],
) -> Result<Option<String>, String> {
    let created_dirs = missing_parents(path);
    let Some(store) = store else {
        for d in created_dirs.iter().rev() {
            std::fs::create_dir(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
        }
        return std::fs::write(path, new).map(|_| None).map_err(|e| format!("cannot write {}: {e}", path.display()));
    };
    let err = |e: anyhow::Error| format!("journal: {e:#}");
    let mut rec = Recorder::start(store, "edit", ids.0, ids.1, ids.2, summary).map_err(err)?;
    for d in created_dirs.iter().rev() {
        let seq = rec.intend("mkdir", None, d, None).map_err(err)?;
        std::fs::create_dir(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
        rec.done(seq, None).map_err(err)?;
    }
    let backup = match old {
        Some(b) => Some(store.artifacts().put_bytes(b).map_err(err)?),
        None => None,
    };
    let seq = rec.intend("write", None, path, backup).map_err(err)?;
    std::fs::write(path, new).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let after = store.artifacts().put_bytes(new).map_err(err)?;
    rec.done(seq, Some(&after)).map_err(err)?;
    rec.finish("applied").map_err(err)?;
    Ok(Some(rec.plan_id))
}

/// Parent folders of `path` that do not exist yet, nearest first.
fn missing_parents(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut p = path.parent();
    while let Some(d) = p {
        if d.as_os_str().is_empty() || d.exists() {
            break;
        }
        out.push(d.to_path_buf());
        p = d.parent();
    }
    out
}

/// Reverts a plan's completed steps in reverse order. Every step is checked
/// first (the file still holds what the agent wrote, a moved item is still
/// where it was moved), and nothing is changed unless all checks pass.
pub fn undo_plan(store: &Store, roots: &AllowedRoots, plan_id: &str) -> Result<String, String> {
    let plan = store.get_plan(plan_id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no plan {plan_id}"))?;
    if plan.status == "undone" {
        return Err(format!("{plan_id} was already undone"));
    }
    let steps: Vec<JournalEntry> = store.journal(plan_id).map_err(|e| e.to_string())?.into_iter().filter(|e| e.done).rev().collect();
    let inside = |s: &str| -> Result<PathBuf, String> { roots.resolve_new(s).map_err(|e| e.to_string()) };

    // Check everything first.
    for e in &steps {
        let dst = inside(&e.dst)?;
        match e.op.as_str() {
            "write" => {
                let now = std::fs::read(&dst).map_err(|_| format!("{} no longer exists; not undoing", e.dst))?;
                if let Some(after) = &e.after {
                    let wrote = store.artifacts().get_bytes(after).map_err(|e| e.to_string())?;
                    if now != wrote {
                        return Err(format!("{} was changed after the agent wrote it; not undoing", e.dst));
                    }
                }
            }
            "mkdir" => {}
            "move" => {
                let src = inside(e.src.as_deref().unwrap_or_default())?;
                if !dst.exists() {
                    return Err(format!("{} is no longer there; not undoing", e.dst));
                }
                if src.exists() {
                    return Err(format!("{} exists again; not undoing", src.display()));
                }
            }
            "copy" => {
                if !dst.exists() {
                    return Err(format!("{} is no longer there; not undoing", e.dst));
                }
            }
            other => return Err(format!("unknown journal op {other}")),
        }
    }

    let mut done = Vec::new();
    for e in &steps {
        let dst = inside(&e.dst)?;
        let shown = roots.display(&dst);
        match e.op.as_str() {
            "write" => match &e.backup {
                Some(h) => {
                    let old = store.artifacts().get_bytes(h).map_err(|e| e.to_string())?;
                    std::fs::write(&dst, old).map_err(|err| format!("restoring {shown}: {err}"))?;
                    done.push(format!("restored {shown}"));
                }
                None => {
                    std::fs::remove_file(&dst).map_err(|err| format!("removing {shown}: {err}"))?;
                    done.push(format!("removed {shown} (it was new)"));
                }
            },
            "mkdir" => {
                // Only an empty folder is removed; anything put there since stays.
                if std::fs::remove_dir(&dst).is_ok() {
                    done.push(format!("removed folder {shown}"));
                } else if dst.exists() {
                    done.push(format!("kept folder {shown} (not empty)"));
                }
            }
            "move" => {
                let src = inside(e.src.as_deref().unwrap_or_default())?;
                if let Some(parent) = src.parent() {
                    std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
                }
                std::fs::rename(&dst, &src).map_err(|err| format!("moving {shown} back: {err}"))?;
                done.push(format!("moved {shown} back to {}", roots.display(&src)));
            }
            "copy" => {
                let r = if dst.is_dir() { std::fs::remove_dir_all(&dst) } else { std::fs::remove_file(&dst) };
                r.map_err(|err| format!("removing copy {shown}: {err}"))?;
                done.push(format!("removed copy {shown}"));
            }
            _ => {}
        }
    }
    store.set_plan_status(plan_id, "undone").map_err(|e| e.to_string())?;
    Ok(format!("undid {plan_id} ({}): {}", plan.summary, done.join("; ")))
}
