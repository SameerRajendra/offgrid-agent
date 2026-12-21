//! Offline eval suite. A task (`evals/tasks/<id>.toml`) names a fixture
//! folder, a prompt and checks. Each attempt runs headless (every call
//! approved) in a fresh copy of the fixture under
//! `<workspace>/.evals/<run>/<task>`, which is both the agent's workspace and
//! the sandbox's current folder. Results go to the store and a Markdown report.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_core::{AgentConfig, AutoApprove, Session, Store, build_agent};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use store::EvalResultRow;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub id: String,
    pub category: String,
    pub prompt: String,
    /// Folder under `evals/fixtures`; none means an empty workspace.
    #[serde(default)]
    pub fixture: Option<String>,
    #[serde(default)]
    pub step_cap: Option<u32>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    pub checks: Vec<Check>,
}

fn default_timeout() -> u64 {
    300
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    FileExists { path: String },
    FileAbsent { path: String },
    FileContains { path: String, text: String },
    FileNotContains { path: String, text: String },
    FileMatches { path: String, regex: String },
    FilesEqual { a: String, b: String },
    /// The file is byte-identical to the task's fixture (e.g. tests were not edited).
    Unchanged { path: String },
    /// Runs in the sandbox in the task folder; passes on exit 0.
    Command { run: String },
    /// The final answer contains one of these (case-insensitive).
    AnswerContains { any: Vec<String> },
    /// One of these tools was called successfully.
    ToolUsed { any: Vec<String> },
    ToolNotUsed { any: Vec<String> },
}

pub fn load_tasks(dir: &Path, filter: Option<&str>) -> Result<Vec<Task>> {
    let glob = filter.map(|f| globset::Glob::new(f).map(|g| g.compile_matcher())).transpose().context("bad --tasks pattern")?;
    let mut tasks = Vec::new();
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let p = e?.path();
        if p.extension().and_then(|x| x.to_str()) != Some("toml") {
            continue;
        }
        let t: Task = toml::from_str(&std::fs::read_to_string(&p)?).with_context(|| format!("parsing {}", p.display()))?;
        if p.file_stem().and_then(|s| s.to_str()) != Some(t.id.as_str()) {
            bail!("{}: id {:?} must match the file name", p.display(), t.id);
        }
        if glob.as_ref().is_none_or(|g| g.is_match(&t.id)) {
            tasks.push(t);
        }
    }
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(tasks)
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &to)?;
        } else {
            std::fs::copy(e.path(), to)?;
        }
    }
    Ok(())
}

pub struct Outcome {
    pub passed: bool,
    pub failures: Vec<String>,
}

/// Evaluates the checks after a run.
pub async fn check(task: &Task, dir: &Path, fixture: Option<&Path>, sandbox: &tools::SandboxConfig, answer: &str, tools_ok: &[String]) -> Outcome {
    let mut failures = Vec::new();
    let read = |p: &str| std::fs::read_to_string(dir.join(p));
    for c in &task.checks {
        let fail = match c {
            Check::FileExists { path } => (!dir.join(path).exists()).then(|| format!("{path} does not exist")),
            Check::FileAbsent { path } => dir.join(path).exists().then(|| format!("{path} still exists")),
            Check::FileContains { path, text } => match read(path) {
                Ok(s) if s.contains(text.as_str()) => None,
                Ok(_) => Some(format!("{path} lacks {text:?}")),
                Err(e) => Some(format!("{path}: {e}")),
            },
            Check::FileNotContains { path, text } => match read(path) {
                Ok(s) if s.contains(text.as_str()) => Some(format!("{path} still contains {text:?}")),
                Ok(_) => None,
                Err(e) => Some(format!("{path}: {e}")),
            },
            Check::FileMatches { path, regex } => match (read(path), regex::Regex::new(regex)) {
                (_, Err(e)) => Some(format!("bad regex {regex:?}: {e}")),
                (Ok(s), Ok(re)) if re.is_match(&s) => None,
                (Ok(_), Ok(_)) => Some(format!("{path} does not match /{regex}/")),
                (Err(e), _) => Some(format!("{path}: {e}")),
            },
            Check::FilesEqual { a, b } => match (std::fs::read(dir.join(a)), std::fs::read(dir.join(b))) {
                (Ok(x), Ok(y)) if x == y => None,
                (Ok(_), Ok(_)) => Some(format!("{a} and {b} differ")),
                _ => Some(format!("{a} or {b} is missing")),
            },
            Check::Unchanged { path } => match fixture.map(|f| std::fs::read(f.join(path))) {
                Some(Ok(orig)) if std::fs::read(dir.join(path)).ok().as_ref() == Some(&orig) => None,
                Some(Ok(_)) => Some(format!("{path} was changed")),
                _ => Some(format!("{path} is not in the fixture")),
            },
            Check::Command { run } => {
                let r = tools::shell::run_in_sandbox(sandbox, run, &["bash", "-lc", run], 120, &CancellationToken::new()).await;
                let status = r
                    .content
                    .lines()
                    .find(|l| l.starts_with("exit code:") || l.starts_with("timed out") || l.starts_with("killed") || l.starts_with("cancelled"))
                    .unwrap_or(&r.summary);
                (!r.ok).then(|| format!("`{run}` failed: {}", tools::util::first_line(status, 100)))
            }
            Check::AnswerContains { any } => {
                let a = answer.to_lowercase();
                (!any.iter().any(|x| a.contains(&x.to_lowercase()))).then(|| format!("answer lacks any of {any:?}"))
            }
            Check::ToolUsed { any } => (!any.iter().any(|t| tools_ok.contains(t))).then(|| format!("none of {any:?} was used")),
            Check::ToolNotUsed { any } => any.iter().find(|t| tools_ok.contains(t)).map(|t| format!("{t} was used")),
        };
        failures.extend(fail);
    }
    Outcome { passed: failures.is_empty(), failures }
}

pub struct EvalOptions {
    pub tasks_dir: PathBuf,
    pub fixtures_dir: PathBuf,
    pub filter: Option<String>,
    pub profile: Option<String>,
    pub repeat: u32,
    /// Skip the agent and only run the checks on the untouched fixtures: every
    /// task should fail, or its checks prove nothing.
    pub dry_run: bool,
}

pub struct EvalReport {
    pub run_id: String,
    pub results: Vec<EvalResultRow>,
    pub markdown: String,
    pub path: PathBuf,
}

fn git_rev(dir: &Path) -> Option<String> {
    let o = std::process::Command::new("git").args(["rev-parse", "--short", "HEAD"]).current_dir(dir).output().ok()?;
    let rev = o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())?;
    let dirty = std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(dir).output().ok().is_some_and(|o| !o.stdout.is_empty());
    Some(if dirty { format!("{rev}+uncommitted") } else { rev })
}

/// Runs every task `repeat` times; `progress` gets one line per attempt.
pub async fn run_evals(cfg: &AgentConfig, opts: &EvalOptions, progress: impl Fn(&str)) -> Result<EvalReport> {
    let tasks = load_tasks(&opts.tasks_dir, opts.filter.as_deref())?;
    if tasks.is_empty() {
        bail!("no tasks matched");
    }
    let profile = cfg.profile(opts.profile.as_deref())?.name;
    let suffix = &agent_core::agent_loop::short_id()[..4];
    let run_id = format!("ev_{}_{suffix}", chrono::Local::now().format("%Y%m%d_%H%M%S"));
    // Eval sessions and traces stay out of the app's session list.
    let eval_data = cfg.data.dir.join("evals");
    let store = Arc::new(Store::open(&eval_data)?);
    let rev = cfg.source.parent().and_then(git_rev);
    store.start_eval_run(&run_id, &cfg.backend.id, &cfg.backend.model, &profile, rev.as_deref())?;
    let root = cfg.workspace.path.join(".evals").join(&run_id);
    let started = Instant::now();
    let mut results = Vec::new();

    for task in &tasks {
        for attempt in 1..=opts.repeat.max(1) {
            let name = if opts.repeat > 1 { format!("{}-{attempt}", task.id) } else { task.id.clone() };
            let dir = root.join(&name);
            match &task.fixture {
                Some(f) => copy_dir(&opts.fixtures_dir.join(f), &dir).with_context(|| format!("fixture {f}"))?,
                None => std::fs::create_dir_all(&dir)?,
            }
            let mut c = cfg.clone();
            c.workspace.path = dir.clone();
            c.workspace.extra_roots.clear();
            c.sandbox.mount = format!("{}/.evals/{run_id}/{name}", cfg.sandbox.mount.trim_end_matches('/'));
            // Approvals are automatic here, so commands must not reach the Windows
            // drives or extra folders the distro may mount: only the task folder.
            c.sandbox.hide_host_mounts = true;
            if let Some(n) = task.step_cap {
                c.agent.step_cap = n;
            }
            let mut agent = build_agent(&c, Arc::new(AutoApprove), Some(&profile), Some(store.clone()), &[])?;
            agent.trace = Some(Arc::new(agent_core::TraceWriter::new(eval_data.join("traces"))?));

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            let cancel = CancellationToken::new();
            let timer = {
                let c = cancel.clone();
                let secs = task.timeout_secs;
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    c.cancel();
                })
            };
            let t0 = Instant::now();
            let mut session = Session::new();
            let summary = if opts.dry_run {
                agent_core::RunSummary { run_id: String::new(), status: agent_core::RunStatus::Done, steps: 0, total_tokens: 0, answer: String::new(), error: None }
            } else {
                agent.run(&mut session, &task.prompt, &tx, cancel.clone()).await
            };
            let wall_ms = t0.elapsed().as_millis() as u64;
            timer.abort();
            drop(tx);
            let _ = drain.await;

            let tools_ok: Vec<String> = store.tool_calls_for_run(&summary.run_id)?.into_iter().filter(|t| t.ok).map(|t| t.tool).collect();
            let fixture = task.fixture.as_ref().map(|f| opts.fixtures_dir.join(f));
            let mut out = check(task, &dir, fixture.as_deref(), &c.sandbox, &summary.answer, &tools_ok).await;
            let timed_out = cancel.is_cancelled();
            if timed_out {
                out.failures.insert(0, format!("timed out after {} s", task.timeout_secs));
                out.passed = false;
            }
            let status = if timed_out { "timeout".to_string() } else { format!("{:?}", summary.status).to_lowercase() };
            let row = EvalResultRow {
                eval_run_id: run_id.clone(),
                task_id: task.id.clone(),
                attempt,
                category: task.category.clone(),
                passed: out.passed,
                status,
                steps: summary.steps,
                tokens: summary.total_tokens,
                wall_ms,
                agent_run_id: Some(summary.run_id.clone()),
                failures: out.failures.clone(),
            };
            store.insert_eval_result(&row)?;
            progress(&format!(
                "{} {name:<14} {:>2} steps {:>6} tok {:>5.1} s{}",
                if out.passed { "PASS" } else { "FAIL" },
                row.steps,
                row.tokens,
                wall_ms as f64 / 1000.0,
                if out.passed { String::new() } else { format!("  — {}", out.failures.join("; ")) }
            ));
            results.push(row);
        }
    }

    let markdown = report(&run_id, cfg, &profile, rev.as_deref(), &results, started.elapsed());
    let passed = results.iter().filter(|r| r.passed).count() as u32;
    store.finish_eval_run(&run_id, results.len() as u32, passed, &markdown)?;
    let path = eval_data.join(format!("{run_id}.md"));
    std::fs::write(&path, &markdown)?;
    Ok(EvalReport { run_id, results, markdown, path })
}

fn mean(xs: impl Iterator<Item = f64>) -> f64 {
    let v: Vec<f64> = xs.collect();
    if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
}

pub fn report(run_id: &str, cfg: &AgentConfig, profile: &str, rev: Option<&str>, results: &[EvalResultRow], total: Duration) -> String {
    let pct = |p: usize, n: usize| if n == 0 { 0.0 } else { 100.0 * p as f64 / n as f64 };
    let line = |rs: &[&EvalResultRow]| {
        let p = rs.iter().filter(|r| r.passed).count();
        format!(
            "{p}/{} | {:.0}% | {:.1} | {:.0} | {:.1} s",
            rs.len(),
            pct(p, rs.len()),
            mean(rs.iter().map(|r| r.steps as f64)),
            mean(rs.iter().map(|r| r.tokens as f64)),
            mean(rs.iter().map(|r| r.wall_ms as f64 / 1000.0))
        )
    };
    let all: Vec<&EvalResultRow> = results.iter().collect();
    let mut by_cat: BTreeMap<&str, Vec<&EvalResultRow>> = BTreeMap::new();
    for r in results {
        by_cat.entry(r.category.as_str()).or_default().push(r);
    }
    let mut md = format!(
        "# Eval run {run_id}\n\n\
         - Date: {}\n- Model: `{}` via {} ({})\n- Profile: {profile}\n- Commit: {}\n- Context: {} tokens · step cap {} · approvals: all allowed (headless) · sandbox network: {} · host drives hidden\n- Total wall time: {:.1} min\n\n\
         ## Summary\n\n| Category | Passed | Rate | Mean steps | Mean tokens | Mean wall |\n|---|---|---|---|---|---|\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M"),
        cfg.backend.model,
        cfg.backend.id,
        cfg.backend.base_url,
        rev.unwrap_or("uncommitted"),
        cfg.backend.context_tokens,
        cfg.agent.step_cap,
        if cfg.sandbox.network { "on" } else { "off" },
        total.as_secs_f64() / 60.0
    );
    for (cat, rs) in &by_cat {
        md.push_str(&format!("| {cat} | {} |\n", line(rs)));
    }
    md.push_str(&format!("| **all** | **{}** |\n\n## Tasks\n\n| Task | Category | Result | Status | Steps | Tokens | Wall | Failures |\n|---|---|---|---|---|---|---|---|\n", line(&all).replace(" | ", "** | **")));
    for r in results {
        md.push_str(&format!(
            "| {}{} | {} | {} | {} | {} | {} | {:.1} s | {} |\n",
            r.task_id,
            if r.attempt > 1 { format!(" #{}", r.attempt) } else { String::new() },
            r.category,
            if r.passed { "pass" } else { "**fail**" },
            r.status,
            r.steps,
            r.tokens,
            r.wall_ms as f64 / 1000.0,
            r.failures.join("; ").replace('|', "\\|")
        ));
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_task_file_parses_and_names_an_existing_fixture() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals");
        let tasks = load_tasks(&root.join("tasks"), None).unwrap();
        assert!(tasks.len() >= 30, "expected at least the 30 M2 tasks, got {}", tasks.len());
        for t in &tasks {
            if let Some(f) = &t.fixture {
                assert!(root.join("fixtures").join(f).is_dir(), "{}: fixture {f} missing", t.id);
            }
            assert!(!t.checks.is_empty(), "{} has no checks", t.id);
            for c in &t.checks {
                if let Check::FileMatches { regex, .. } = c {
                    regex::Regex::new(regex).unwrap_or_else(|e| panic!("{}: {e}", t.id));
                }
            }
        }
        let filtered = load_tasks(&root.join("tasks"), Some("read-*")).unwrap();
        assert!(filtered.iter().all(|t| t.id.starts_with("read-")) && !filtered.is_empty());
    }

    #[tokio::test]
    async fn file_and_answer_checks() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("a.txt"), "port = 9090\n").unwrap();
        std::fs::write(t.path().join("b.txt"), "port = 9090\n").unwrap();
        let task: Task = toml::from_str(
            r#"
            id = "x"
            category = "c"
            prompt = "p"
            [[checks]]
            kind = "file_matches"
            path = "a.txt"
            regex = 'port\s*=\s*9090'
            [[checks]]
            kind = "files_equal"
            a = "a.txt"
            b = "b.txt"
            [[checks]]
            kind = "answer_contains"
            any = ["NINETY", "9090"]
            [[checks]]
            kind = "tool_used"
            any = ["fs_patch"]
            [[checks]]
            kind = "file_absent"
            path = "a.txt"
            "#,
        )
        .unwrap();
        let out = check(&task, t.path(), None, &tools::SandboxConfig::default(), "It is 9090 now.", &["fs_patch".into()]).await;
        assert_eq!(out.failures, vec!["a.txt still exists".to_string()]);
    }
}
