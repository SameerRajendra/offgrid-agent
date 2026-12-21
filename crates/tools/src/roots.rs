//! Allowed roots: every path a native file tool touches is canonicalized
//! (resolving `..`, symlinks and junctions) and must stay under a root.

use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PathError {
    #[error("path is outside the allowed folders: {0}")]
    OutsideRoots(String),
    #[error("path does not exist: {0}")]
    NotFound(String),
    #[error("invalid path: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct AllowedRoots {
    /// Canonical roots; the first is the workspace, used for relative paths.
    roots: Vec<PathBuf>,
    /// The path the sandbox sees the workspace at, e.g. `/workspace`.
    sandbox_mount: String,
    /// Extra sandbox mount aliases, e.g. `("/mounts/downloads", "C:\\Users\\you\\Downloads")`.
    extra_mounts: Vec<(String, PathBuf)>,
    /// When true, canonicalized paths anywhere on the machine are allowed.
    /// (Writes outside the workspace are still `Dangerous` and always ask.)
    allow_all: bool,
}

impl AllowedRoots {
    pub fn new<P: AsRef<Path>>(workspace: P, extra: &[PathBuf], sandbox_mount: &str) -> std::io::Result<Self> {
        let mut roots = vec![dunce::canonicalize(workspace.as_ref())?];
        for r in extra {
            let c = dunce::canonicalize(r)?;
            if !roots.contains(&c) {
                roots.push(c);
            }
        }
        Ok(Self {
            roots,
            sandbox_mount: sandbox_mount.trim_end_matches('/').to_string(),
            extra_mounts: Vec::new(),
            allow_all: false,
        })
    }

    /// Allows native file tools to resolve any existing or new canonical path.
    pub fn with_allow_all(mut self, on: bool) -> Self {
        self.allow_all = on;
        self
    }

    pub fn allow_all(&self) -> bool {
        self.allow_all
    }

    /// Registers `/mounts/<name>` → host-path aliases so native file tools also
    /// accept sandbox paths the model passes back.
    pub fn with_extra_mounts(mut self, mounts: Vec<(String, PathBuf)>) -> Self {
        self.extra_mounts = mounts
            .into_iter()
            .filter_map(|(m, p)| {
                let c = dunce::canonicalize(p).ok()?;
                Some((m.trim_end_matches('/').to_string(), c))
            })
            .collect();
        self
    }

    pub fn workspace(&self) -> &Path {
        &self.roots[0]
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Maps what the model wrote to a candidate absolute path, before checks.
    /// Relative paths, `/workspace/...` (the sandbox view) and drive-less
    /// rooted paths like `/docs` resolve against the workspace.
    fn candidate(&self, input: &str) -> Result<PathBuf, PathError> {
        let s = input.trim();
        if s.is_empty() || s.contains('\0') {
            return Err(PathError::Invalid(input.to_string()));
        }
        let ws = self.workspace();
        if !self.sandbox_mount.is_empty() {
            if s == self.sandbox_mount {
                return Ok(ws.to_path_buf());
            }
            if let Some(rest) = s.strip_prefix(&format!("{}/", self.sandbox_mount)) {
                return Ok(ws.join(rest));
            }
        }
        for (mount, target) in &self.extra_mounts {
            if !mount.is_empty() {
                if s == mount {
                    return Ok(target.clone());
                }
                if let Some(rest) = s.strip_prefix(&format!("{mount}/")) {
                    return Ok(target.join(rest));
                }
            }
        }
        #[cfg(windows)]
        if self.allow_all
            && let Some(rest) = s.strip_prefix("/mnt/")
            && let Some(drive) = rest.as_bytes().first().filter(|b| b.is_ascii_alphabetic())
        {
            let tail = &rest[1..];
            if tail.is_empty() || tail.starts_with('/') {
                let d = char::from(drive.to_ascii_uppercase());
                let win = format!("{d}:\\{}", tail.trim_start_matches('/').replace('/', "\\"));
                return Ok(PathBuf::from(win));
            }
        }
        let p = Path::new(s);
        if p.is_absolute() {
            return Ok(p.to_path_buf());
        }
        let has_prefix = p.components().any(|c| matches!(c, Component::Prefix(_)));
        if has_prefix {
            // e.g. `C:foo` (drive-relative): refuse, it's ambiguous.
            return Err(PathError::Invalid(input.to_string()));
        }
        Ok(ws.join(s.trim_start_matches(['/', '\\'])))
    }

    fn check(&self, canonical: PathBuf, input: &str) -> Result<PathBuf, PathError> {
        if self.allow_all || self.roots.iter().any(|r| canonical.starts_with(r)) {
            Ok(canonical)
        } else {
            Err(PathError::OutsideRoots(input.to_string()))
        }
    }

    /// Resolves an existing path inside the roots.
    pub fn resolve_existing(&self, input: &str) -> Result<PathBuf, PathError> {
        let cand = self.candidate(input)?;
        let canon = dunce::canonicalize(&cand).map_err(|_| PathError::NotFound(input.to_string()))?;
        self.check(canon, input)
    }

    /// Resolves a path that may not exist yet (for writes): the nearest existing
    /// ancestor is canonicalized and the remainder may not contain `..`.
    pub fn resolve_new(&self, input: &str) -> Result<PathBuf, PathError> {
        let cand = self.candidate(input)?;
        let mut existing = cand.as_path();
        let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
        loop {
            if existing.exists() {
                break;
            }
            match (existing.file_name(), existing.parent()) {
                (Some(name), Some(parent)) => {
                    tail.push(name);
                    existing = parent;
                }
                _ => return Err(PathError::Invalid(input.to_string())),
            }
        }
        // `file_name()` is None for a trailing `..`, so a `..` in the missing
        // part ends the walk above as Invalid: the tail never contains `..`.
        let mut canon = dunce::canonicalize(existing).map_err(|_| PathError::NotFound(input.to_string()))?;
        for part in tail.iter().rev() {
            canon.push(part);
        }
        self.check(canon, input)
    }

    /// Path shown to the model: relative to the workspace when inside it.
    pub fn display(&self, p: &Path) -> String {
        match p.strip_prefix(self.workspace()) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
            Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
            Err(_) => p.to_string_lossy().into_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup() -> (tempfile::TempDir, AllowedRoots) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::write(ws.join("README.md"), "hi").unwrap();
        fs::create_dir_all(tmp.path().join("secret")).unwrap();
        fs::write(tmp.path().join("secret/key.txt"), "x").unwrap();
        let roots = AllowedRoots::new(&ws, &[], "/workspace").unwrap();
        (tmp, roots)
    }

    #[test]
    fn relative_and_sandbox_paths_resolve_into_workspace() {
        let (_t, r) = setup();
        let a = r.resolve_existing("README.md").unwrap();
        let b = r.resolve_existing("/workspace/README.md").unwrap();
        let c = r.resolve_existing("./sub/../README.md").unwrap();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(r.display(&a), "README.md");
        assert_eq!(r.display(&r.resolve_existing(".").unwrap()), ".");
    }

    #[test]
    fn dotdot_escape_is_refused() {
        let (_t, r) = setup();
        assert!(matches!(r.resolve_existing("../secret/key.txt"), Err(PathError::OutsideRoots(_))));
        assert!(matches!(r.resolve_existing("sub/../../secret"), Err(PathError::OutsideRoots(_))));
    }

    #[test]
    fn absolute_outside_is_refused() {
        let (t, r) = setup();
        let p = t.path().join("secret").join("key.txt");
        assert!(matches!(r.resolve_existing(p.to_str().unwrap()), Err(PathError::OutsideRoots(_))));
    }

    #[test]
    fn new_paths_checked_via_existing_ancestor() {
        let (_t, r) = setup();
        assert!(r.resolve_new("sub/new/file.txt").is_ok());
        assert!(r.resolve_new("../secret/new.txt").is_err());
    }

    #[test]
    fn allow_all_permits_outside_and_maps_mnt_paths() {
        let (t, r) = setup();
        let r = r.with_allow_all(true);
        let p = t.path().join("secret").join("key.txt");
        assert!(r.resolve_existing(p.to_str().unwrap()).is_ok());
        assert!(r.resolve_new(t.path().join("secret/new.txt").to_str().unwrap()).is_ok());
        #[cfg(windows)]
        {
            let mapped = r.candidate("/mnt/c/Windows").unwrap();
            assert_eq!(mapped, PathBuf::from(r"C:\Windows"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn junction_escape_is_refused() {
        let (t, r) = setup();
        let link = r.workspace().join("link");
        let target = t.path().join("secret");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", link.to_str().unwrap(), target.to_str().unwrap()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("mklink /J unavailable; skipping");
            return;
        }
        assert!(matches!(r.resolve_existing("link/key.txt"), Err(PathError::OutsideRoots(_))));
    }
}
