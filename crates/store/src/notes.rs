//! The agent's working notes: one short text file per chat, in `<data>/notes`,
//! kept word for word while the conversation itself is shortened.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::Store;

impl Store {
    fn notes_path(&self, session: &str) -> Result<PathBuf> {
        if session.is_empty() || !session.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) {
            bail!("invalid session id {session:?}");
        }
        Ok(self.artifacts().dir().with_file_name("notes").join(format!("{session}.md")))
    }

    /// The notes of a chat; empty when there are none.
    pub fn notes(&self, session: &str) -> Result<String> {
        let p = self.notes_path(session)?;
        match std::fs::read_to_string(&p) {
            Ok(s) => Ok(s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
        }
    }

    pub fn set_notes(&self, session: &str, text: &str) -> Result<()> {
        let p = self.notes_path(session)?;
        if text.is_empty() {
            return match std::fs::remove_file(&p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", p.display())),
                _ => Ok(()),
            };
        }
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        std::fs::write(&p, text).with_context(|| format!("writing {}", p.display()))
    }
}
