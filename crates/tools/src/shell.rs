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
    /// When true, Windows drives are automounted at /mnt/<drive> inside the
    /// sandbox distro (interop remains off).
    pub mount_windows_drives: bool,
    /// Runtime only (set by unattended runs such as evals): each command runs in
    /// its own mount and PID namespace where `/mnt` (Windows drives) and
    /// `/mounts` (extra folders) are covered by empty read-only folders, so only
    /// the workspace is reachable even when the distro mounts the drives.
    #[serde(skip)]
    pub hide_host_mounts: bool,
}

/// Runs inside the new namespaces as their root: covers the host mounts, then
/// drops back to the normal user (uid/gid 1000) in a nested user namespace, where
/// the covers are locked and cannot be removed, with no capabilities and
/// no_new_privs. `set -e` makes a failed mount stop the command instead of
/// running it unhidden.
const HIDE_HOST_MOUNTS: &str = "set -e; mount -t tmpfs -o ro,size=16k,mode=755 none /mnt; \
    if [ -d /mounts ]; then mount -t tmpfs -o ro,size=16k,mode=755 none /mounts; fi; \
    exec unshare --user --map-user=1000 --map-group=1000 -- setpriv --no-new-privs -- \"$@\"";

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
            mount_windows_drives: false,
            hide_host_mounts: false,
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

/// An extra allowed folder mounted inside the WSL sandbox at `/mounts/<mount_name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxMount {
    pub host_path: String,
    pub mount_name: String,
    pub readonly: bool,
}

pub const SANDBOX_MOUNTS_DIR: &str = "/mounts";
const FSTAB_MARKER: &str = "# local-agent-mount";

/// True when `name` is a safe single path segment for `/mounts/<name>`.
pub fn valid_mount_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Converts a folder path's basename into a safe lowercase slug for `/mounts/<slug>`.
pub fn slugify_mount_name(path: &std::path::Path) -> String {
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("folder");
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in base.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
            slug.push(c);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches(['-', '_']).chars().take(40).collect::<String>();
    if valid_mount_name(&slug) { slug } else { "folder".into() }
}

/// Escapes a Windows path for `/etc/fstab` (`\`, space, tab). Rejects control chars.
pub fn fstab_escape(path: &str) -> Result<String, String> {
    if path.is_empty() || path.contains(['\0', '\r', '\n']) {
        return Err(format!("invalid mount path: {path:?}"));
    }
    Ok(path.replace('\\', "\\134").replace(' ', "\\040").replace('\t', "\\011"))
}

/// Builds the root bash script that updates `/etc/wsl.conf` (automount toggle)
/// and `/etc/fstab` managed mount lines inside `agent-sandbox`, preserving
/// `/workspace` and keeping Windows interop off.
pub fn build_wsl_sync_script(mount_windows_drives: bool, mounts: &[SandboxMount]) -> Result<String, String> {
    let automount_enabled = if mount_windows_drives { "true" } else { "false" };
    let mut s = format!(
        "set -eu\n\
         UID_A=$(id -u agent); GID_A=$(id -g agent)\n\
         cat > /etc/wsl.conf <<EOF\n\
[boot]\n\
systemd = false\n\
\n\
[automount]\n\
enabled = {automount_enabled}\n\
mountFsTab = true\n\
options = \"metadata\"\n\
\n\
[interop]\n\
enabled = false\n\
appendWindowsPath = false\n\
\n\
[user]\n\
default = agent\n\
EOF\n\
         mkdir -p /mounts\n\
         find /mounts -mindepth 1 -maxdepth 1 -type d -empty -delete 2>/dev/null || true\n\
         grep -v ' # local-agent-mount$' /etc/fstab | grep -v ' /mounts/' > /etc/fstab.new 2>/dev/null || true\n"
    );
    for m in mounts {
        if !valid_mount_name(&m.mount_name) {
            return Err(format!("invalid mount name {:?}", m.mount_name));
        }
        let esc = fstab_escape(&m.host_path)?.replace('\'', "'\\''");
        let ro = if m.readonly { ",ro" } else { "" };
        s.push_str(&format!(
            "mkdir -p {SANDBOX_MOUNTS_DIR}/{name}\n\
             printf '%s\\n' '{esc} {SANDBOX_MOUNTS_DIR}/{name} drvfs metadata,uid='\"$UID_A\"',gid='\"$GID_A\"'{ro} 0 0 {FSTAB_MARKER}' >> /etc/fstab.new\n",
            name = m.mount_name,
        ));
    }
    s.push_str("mv /etc/fstab.new /etc/fstab\n");
    Ok(s)
}

/// Builds the root bash script that updates `/etc/fstab` managed mount lines
/// inside `agent-sandbox`, preserving `/workspace` and all non-managed entries.
pub fn build_fstab_script(mounts: &[SandboxMount]) -> Result<String, String> {
    build_wsl_sync_script(false, mounts)
}

/// Rewrites `/etc/wsl.conf` and managed `/mounts/*` entries in `agent-sandbox`
/// and terminates the distro so the next `shell`/`python` call applies them.
pub async fn sync_sandbox_mounts(sb: &SandboxConfig, mounts: &[SandboxMount]) -> Result<(), String> {
    if !sb.is_available().await {
        return Err(format!("WSL distro {:?} is not installed", sb.distro));
    }
    let script = build_wsl_sync_script(sb.mount_windows_drives, mounts)?;
    let mut c = Command::new(&sb.wsl_exe);
    c.args(["-d", &sb.distro, "-u", "root", "--exec", "bash", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000);
    let mut child = c.spawn().map_err(|e| format!("cannot start {}: {e}", sb.wsl_exe))?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(script.as_bytes()).await.map_err(|e| format!("sending fstab script: {e}"))?;
        drop(stdin);
    }
    let out = child.wait_with_output().await.map_err(|e| format!("updating sandbox mounts: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("failed to update /etc/fstab in {}: {err}", sb.distro));
    }
    // Terminate so WSL remounts /etc/fstab on the next shell/python call.
    let mut term = Command::new(&sb.wsl_exe);
    term.args(["--terminate", &sb.distro]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    term.creation_flags(0x0800_0000);
    let tout = term.output().await.map_err(|e| format!("terminating {}: {e}", sb.distro))?;
    if !tout.status.success() {
        let err = String::from_utf8_lossy(&tout.stderr).trim().to_string();
        tracing::warn!(distro = %sb.distro, "wsl --terminate returned non-zero: {err}");
    }
    Ok(())
}

/// Ensures `/etc/wsl.conf` in `agent-sandbox` matches `sb.mount_windows_drives`.
/// Does nothing (and does not restart WSL) when it already matches.
pub async fn ensure_sandbox_automount(sb: &SandboxConfig, mounts: &[SandboxMount]) -> Result<bool, String> {
    if !sb.is_available().await {
        return Ok(false);
    }
    let mut c = Command::new(&sb.wsl_exe);
    c.args(["-d", &sb.distro, "--exec", "cat", "/etc/wsl.conf"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    c.creation_flags(0x0800_0000);
    let out = c.output().await.map_err(|e| format!("reading /etc/wsl.conf: {e}"))?;
    let conf = String::from_utf8_lossy(&out.stdout);
    let want_line = if sb.mount_windows_drives { "enabled = true" } else { "enabled = false" };
    // Check inside the [automount] section specifically so [interop] enabled = false doesn't confuse it.
    let mut in_automount = false;
    let mut matches = false;
    for line in conf.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_automount = t == "[automount]";
        } else if in_automount && t.starts_with("enabled") {
            matches = t == want_line;
        }
    }
    if matches {
        return Ok(false);
    }
    sync_sandbox_mounts(sb, mounts).await?;
    Ok(true)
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
    if sb.hide_host_mounts {
        // A new PID namespace with its own /proc, so /proc/<pid>/root of a
        // process outside can't be used to reach the uncovered mounts.
        full.extend(["unshare", "--user", "--map-root-user", "--mount", "--pid", "--fork", "--kill-child", "--mount-proc"]);
        if !sb.network {
            full.push("--net");
        }
        full.extend(["--", "sh", "-c", HIDE_HOST_MOUNTS, "sh"]);
    } else if !sb.network {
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
    ToolResult { ok, content, summary: format!("{summary} · {lines} lines of output"), plan_id: None, no_match: false }
}

#[async_trait]
impl Tool for Shell {
    fn name(&self) -> &'static str {
        "shell"
    }
    fn description(&self) -> &'static str {
        "Run a bash command in the Linux sandbox with no network. The workspace is /workspace (cwd); any mounted folders or Windows drives (/mnt/c, etc.) listed in the prompt are accessible too. Always needs user approval."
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
        let conf = Shell.execute(json!({"command":"awk '/^\\[automount\\]/{f=1;next} /^\\[/{f=0} f && /enabled *= *true/{print \"AUTOMOUNT_ON\"}' /etc/wsl.conf 2>/dev/null || true"}), &c).await;
        if conf.content.contains("AUTOMOUNT_ON") {
            eprintln!("agent-sandbox has automount enabled (mount_windows_drives = true); skipping isolation check");
            return;
        }
        let r = Shell.execute(json!({"command":"ls /mnt/c 2>&1 || echo NO_C_DRIVE; command -v cmd.exe || echo NO_INTEROP"}), &c).await;
        assert!(r.content.contains("NO_C_DRIVE") || !r.content.contains("Windows"), "{}", r.content);
        assert!(r.content.contains("NO_INTEROP"), "{}", r.content);
    }

    #[tokio::test]
    async fn hidden_host_mounts_leave_only_the_workspace() {
        let Some((_t, mut c)) = sandbox_ctx().await else { return };
        c.sandbox.hide_host_mounts = true;
        let cmd = "id -u; ls -A /mnt /mounts 2>/dev/null | tr -d '\\n'; echo; touch .hide_probe && rm .hide_probe && echo WS_OK; \
                   python3 -c 'import os; os.unshare(os.CLONE_NEWUSER|os.CLONE_NEWNS); print(\"nested:\", os.listdir(\"/mnt\"))'; \
                   for p in /proc/[0-9]*; do ls $p/root/mnt/c >/dev/null 2>&1 && echo LEAK $p; done; \
                   python3 -c 'import socket; socket.create_connection((\"1.1.1.1\", 80), timeout=3)' 2>&1 | tail -1";
        let r = Shell.execute(json!({ "command": cmd }), &c).await;
        assert!(r.ok, "{}", r.content);
        let lines: Vec<&str> = r.content.lines().collect();
        assert!(lines.contains(&"1000"), "{}", r.content);
        assert!(lines.contains(&"/mnt:/mounts:") || lines.contains(&"/mnt:"), "host mounts visible: {}", r.content);
        assert!(lines.contains(&"WS_OK"), "workspace not writable: {}", r.content);
        assert!(r.content.contains("nested: []"), "{}", r.content);
        assert!(!lines.iter().any(|l| l.starts_with("LEAK ")), "{}", r.content);
        assert!(r.content.contains("Network is unreachable"), "{}", r.content);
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

    #[test]
    fn fstab_script_and_mount_slugs() {
        assert_eq!(slugify_mount_name(std::path::Path::new(r"C:\Users\you\My Downloads!")), "my-downloads");
        assert_eq!(slugify_mount_name(std::path::Path::new(r"D:\")), "folder");
        assert!(!valid_mount_name("../escape"));
        assert!(fstab_escape("C:\\a\nb").is_err());
        let script = build_fstab_script(&[
            SandboxMount { host_path: r"C:\Users\O'Brien\My Docs".into(), mount_name: "my-docs".into(), readonly: true },
            SandboxMount { host_path: r"D:\Work".into(), mount_name: "work".into(), readonly: false },
        ])
        .unwrap();
        assert!(script.contains(r"C:\134Users\134O'\''Brien\134My\040Docs /mounts/my-docs drvfs metadata,uid="), "{script}");
        assert!(script.contains(",ro 0 0 # local-agent-mount"), "{script}");
        assert!(script.contains(r"D:\134Work /mounts/work drvfs metadata,uid="), "{script}");
        assert!(script.contains("mkdir -p /mounts/work"), "{script}");
    }
}
