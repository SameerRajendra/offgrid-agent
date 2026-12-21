//! `shell` (Dangerous tier): runs a bash command in the dedicated WSL2 distro
//! (`agent-sandbox`), which sees only the workspace at `/workspace`.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::{Preview, RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    pub wsl_exe: String,
    pub distro: String,
    /// Where the workspace is mounted inside the distro.
    pub mount: String,
    pub default_timeout_secs: u64,
    pub max_timeout_secs: u64,
    /// Cap per stream (stdout, stderr) kept from a command.
    pub max_output_bytes: usize,
    /// When false (the default), commands run in their own network namespace
    /// with no interfaces up, so they cannot reach the network.
    pub network: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            wsl_exe: "wsl.exe".into(),
            distro: "agent-sandbox".into(),
            mount: "/workspace".into(),
            default_timeout_secs: 30,
            max_timeout_secs: 300,
            max_output_bytes: 64 * 1024,
            network: false,
        }
    }
}

impl SandboxConfig {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.wsl_exe);
        c.arg("-d").arg(&self.distro).arg("--cd").arg(&self.mount).arg("--exec").args(args);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(windows)]
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash from the GUI app
        c
    }

    /// True when the distro is registered with WSL.
    pub async fn is_available(&self) -> bool {
        let mut c = Command::new(&self.wsl_exe);
        c.args(["-l", "-q"]).stdout(Stdio::piped()).stderr(Stdio::null()).stdin(Stdio::null());
        #[cfg(windows)]
        c.creation_flags(0x0800_0000);
        let Ok(out) = c.output().await else { return false };
        // wsl.exe -l prints UTF-16LE.
        let text = if out.stdout.len() >= 2 && out.stdout.iter().skip(1).step_by(2).take(8).all(|&b| b == 0) {
            let u16s: Vec<u16> = out.stdout.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&u16s)
        } else {
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        text.lines().any(|l| l.trim().trim_matches('\0') == self.distro)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellArgs {
    /// Bash command to run. The workspace is the current directory (/workspace).
    pub command: String,
    /// Timeout in seconds (default 30, max 300).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

pub struct Shell;

async fn read_capped<R: AsyncRead + Unpin>(mut r: R, cap: usize) -> (Vec<u8>, usize) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut total = 0;
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                total += n;
                if buf.len() < cap {
                    let take = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    (buf, total)
}

enum Outcome {
    Exited(Option<i32>),
    TimedOut,
    Cancelled,
    Failed(String),
}

fn section(name: &str, (bytes, total): &(Vec<u8>, usize)) -> String {
    if *total == 0 {
        return String::new();
    }
    let mut s = format!("--- {name} ---\n{}", String::from_utf8_lossy(bytes));
    if !s.ends_with('\n') {
        s.push('\n');
    }
    if *total > bytes.len() {
        s.push_str(&format!("… [{} more bytes not kept]\n", total - bytes.len()));
    }
    s
}

/// Runs `argv` in the sandbox under `timeout`, without network unless allowed,
/// and formats the result for the model. `label` is the first line of the output.
pub async fn run_in_sandbox(sb: &SandboxConfig, label: &str, argv: &[&str], secs: u64, cancel: &tokio_util::sync::CancellationToken) -> ToolResult {
    let secs_s = secs.to_string();
    // `timeout` inside the distro kills the command's process group; the
    // outer timer and kill_on_drop are the backstop on the Windows side.
    let mut full: Vec<&str> = vec!["timeout", "-k", "2", &secs_s];
    if !sb.network {
        full.extend(["unshare", "--net", "--map-current-user"]);
    }
    full.extend_from_slice(argv);
    let mut cmd = sb.command(&full);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return ToolResult::err(format!("cannot start {}: {e}", sb.wsl_exe)),
    };
    let out_task = tokio::spawn(read_capped(child.stdout.take().unwrap(), sb.max_output_bytes));
    let err_task = tokio::spawn(read_capped(child.stderr.take().unwrap(), sb.max_output_bytes));

    let outcome = tokio::select! {
        s = child.wait() => match s {
            Ok(st) => Outcome::Exited(st.code()),
            Err(e) => Outcome::Failed(e.to_string()),
        },
        _ = tokio::time::sleep(Duration::from_secs(secs + 5)) => {
            let _ = child.kill().await;
            Outcome::TimedOut
        }
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            Outcome::Cancelled
        }
    };
    let grace = Duration::from_secs(3);
    let stdout = tokio::time::timeout(grace, out_task).await.ok().and_then(Result::ok).unwrap_or_default();
    let stderr = tokio::time::timeout(grace, err_task).await.ok().and_then(Result::ok).unwrap_or_default();

    let (ok, status_line, summary) = match outcome {
        Outcome::Exited(Some(124)) | Outcome::TimedOut => (false, format!("timed out after {secs}s"), format!("timed out after {secs}s")),
        Outcome::Exited(Some(0)) => (true, "exit code: 0".into(), "exit 0".into()),
        Outcome::Exited(Some(c)) => (false, format!("exit code: {c}"), format!("exit {c}")),
        Outcome::Exited(None) => (false, "killed by signal".into(), "killed".into()),
        Outcome::Cancelled => (false, "cancelled by user".into(), "cancelled".into()),
        Outcome::Failed(e) => return ToolResult::err(format!("sandbox failed: {e}")),
    };
    let lines = String::from_utf8_lossy(&stdout.0).lines().count();
    let content = format!("{label}\n{status_line}\n{}{}", section("stdout", &stdout), section("stderr", &stderr));
    ToolResult { ok, content, summary: format!("{summary} · {lines} lines of output"), plan_id: None }
}

#[async_trait]
impl Tool for Shell {
    fn name(&self) -> &'static str {
        "shell"
    }
    fn description(&self) -> &'static str {
        "Run a bash command in an isolated Linux sandbox with no network. Only the workspace is visible, at /workspace (the current directory). Needs user approval."
    }
    fn parameters(&self) -> Value {
        schema_of::<ShellArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Dangerous
    }
    async fn preview(&self, args: &Value, _ctx: &ToolCtx) -> Option<Preview> {
        let cmd = args.get("command")?.as_str()?;
        Some(Preview::Command { language: "bash".into(), text: cmd.to_string() })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: ShellArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        if a.command.trim().is_empty() {
            return ToolResult::err("empty command");
        }
        let sb = &ctx.sandbox;
        let secs = a.timeout_secs.unwrap_or(sb.default_timeout_secs).clamp(1, sb.max_timeout_secs);
        run_in_sandbox(sb, &format!("$ {}", a.command), &["bash", "-lc", &a.command], secs, &ctx.cancel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AllowedRoots;
    use serde_json::json;
    use std::sync::Arc;

    async fn sandbox_ctx() -> Option<(tempfile::TempDir, ToolCtx)> {
        let sb = SandboxConfig { max_output_bytes: 1000, ..Default::default() };
        if !sb.is_available().await {
            eprintln!("agent-sandbox distro not installed; skipping");
            return None;
        }
        let t = tempfile::tempdir().unwrap();
        let roots = Arc::new(AllowedRoots::new(t.path(), &[], "/workspace").unwrap());
        Some((t, ToolCtx::new(roots, sb)))
    }

    #[tokio::test]
    async fn runs_in_workspace() {
        let Some((_t, c)) = sandbox_ctx().await else { return };
        let r = Shell.execute(json!({"command":"pwd; echo oops >&2; exit 3"}), &c).await;
        assert!(!r.ok);
        assert!(r.content.contains("/workspace"), "{}", r.content);
        assert!(r.content.contains("exit code: 3"));
        assert!(r.content.contains("--- stderr ---\noops"));
    }

    #[tokio::test]
    async fn times_out() {
        let Some((_t, c)) = sandbox_ctx().await else { return };
        let r = Shell.execute(json!({"command":"sleep 20","timeout_secs":1}), &c).await;
        assert!(!r.ok);
        assert!(r.summary.contains("timed out"), "{}", r.content);
    }

    #[tokio::test]
    async fn output_is_capped() {
        let Some((_t, c)) = sandbox_ctx().await else { return };
        let r = Shell.execute(json!({"command":"head -c 5000 /dev/zero | tr '\\0' a"}), &c).await;
        assert!(r.ok, "{}", r.content);
        assert!(r.content.contains("4000 more bytes not kept"), "{}", r.content);
    }

    #[tokio::test]
    async fn windows_drives_are_not_visible() {
        let Some((_t, c)) = sandbox_ctx().await else { return };
        let r = Shell.execute(json!({"command":"ls /mnt/c 2>&1 || echo NO_C_DRIVE; command -v cmd.exe || echo NO_INTEROP"}), &c).await;
        assert!(r.content.contains("NO_C_DRIVE") || !r.content.contains("Windows"), "{}", r.content);
        assert!(r.content.contains("NO_INTEROP"), "{}", r.content);
    }

    #[tokio::test]
    async fn no_network_and_still_the_agent_user() {
        let Some((_t, c)) = sandbox_ctx().await else { return };
        let r = Shell
            .execute(json!({"command":"id -un; python3 -c 'import socket; s=socket.socket(); s.settimeout(3); s.connect((\"1.1.1.1\", 80))' 2>&1 | tail -1"}), &c)
            .await;
        assert!(r.content.contains("agent"), "{}", r.content);
        assert!(r.content.contains("Network is unreachable"), "{}", r.content);
    }
}
