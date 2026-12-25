//! Artifact store: large tool outputs, diffs and file backups as plain files
//! under `<data>/artifacts`, referenced by a short handle (`a_xxxxxxxx`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct ArtifactStore {
    dir: PathBuf,
}

/// A slice of an artifact, by line.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactSlice {
    pub text: String,
    pub start_line: usize,
    pub end_line: usize,
    pub total_lines: usize,
}

impl ArtifactStore {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, handle: &str) -> Result<PathBuf> {
        let ok = handle.len() == 10 && handle.starts_with("a_") && handle[2..].chars().all(|c| c.is_ascii_hexdigit());
        if !ok {
            bail!("{handle:?} is not an artifact handle (a_ and 8 hex digits). Only a result that ends with \"output truncated\" has one; every other result is complete as shown. To read more of a file use fs_read with start_line");
        }
        Ok(self.dir.join(format!("{handle}.txt")))
    }

    /// Stores bytes and returns their handle.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<String> {
        let handle = format!("a_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let p = self.path(&handle)?;
        std::fs::write(&p, bytes).with_context(|| format!("writing {}", p.display()))?;
        Ok(handle)
    }

    pub fn put(&self, text: &str) -> Result<String> {
        self.put_bytes(text.as_bytes())
    }

    pub fn get_bytes(&self, handle: &str) -> Result<Vec<u8>> {
        let p = self.path(handle)?;
        std::fs::read(&p).with_context(|| format!("no artifact {handle}"))
    }

    pub fn get(&self, handle: &str) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.get_bytes(handle)?).into_owned())
    }

    /// Lines `start_line..start_line+max_lines` (1-based).
    pub fn read_lines(&self, handle: &str, start_line: usize, max_lines: usize) -> Result<ArtifactSlice> {
        let text = self.get(handle)?;
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let start = start_line.max(1);
        if start > total.max(1) {
            bail!("start_line {start} is past the end ({total} lines)");
        }
        let end = (start - 1 + max_lines.max(1)).min(total);
        Ok(ArtifactSlice { text: lines[start - 1..end].join("\n"), start_line: start, end_line: end, total_lines: total })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_and_slice() {
        let tmp = tempfile::tempdir().unwrap();
        let a = ArtifactStore::new(tmp.path()).unwrap();
        let text: String = (1..=10).map(|i| format!("line {i}\n")).collect();
        let h = a.put(&text).unwrap();
        assert!(h.starts_with("a_") && h.len() == 10);
        assert_eq!(a.get(&h).unwrap(), text);
        let s = a.read_lines(&h, 4, 3).unwrap();
        assert_eq!(s.text, "line 4\nline 5\nline 6");
        assert_eq!((s.start_line, s.end_line, s.total_lines), (4, 6, 10));
        assert!(a.read_lines(&h, 11, 3).is_err());
        assert!(a.get("../etc").is_err());
        assert!(a.get("a_zzzzzzzz").is_err());
    }
}
