//! Indexes documents under the configured folders: finds new, changed and
//! deleted ones, and reads their text the way fs_read does.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use anyhow::Result;
use ignore::WalkBuilder;

use crate::RagConfig;
use crate::chunk;
use crate::index::{Doc, RagIndex, Source};

/// Part of every file's stamp: raise it when passages are cut differently, to index again.
const VERSION: u32 = 1;
const WORKERS: usize = 4;
/// Some broken PDFs keep the extractor busy forever.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Rows of numbers: enough to find the file by its headers.
const MAX_TABLE_PASSAGES: usize = 40;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileReport {
    pub found: usize,
    pub indexed: usize,
    pub failed: usize,
    pub removed: usize,
    /// Only in the cloud or on the phone; reading them would download them.
    pub online_only: usize,
    pub too_big: usize,
    /// Names that say they hold passwords or keys.
    pub secret: usize,
    /// Configured folders that are not there now (an unplugged drive).
    pub missing_roots: Vec<PathBuf>,
}

struct Found {
    path: PathBuf,
    stamp: String,
    date: String,
}

fn ext(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

fn is_online_only(m: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // OFFLINE, RECALL_ON_OPEN, RECALL_ON_DATA_ACCESS.
        m.file_attributes() & (0x1000 | 0x4_0000 | 0x40_0000) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = m;
        false
    }
}

fn walk(cfg: &RagConfig, data_dir: &Path, rep: &mut FileReport) -> Vec<Found> {
    // In the name of the file or of any folder above it, up to the root.
    let secret = regex::Regex::new(r"(?i)(^|[^a-z])(passwords?|passwd|credentials?|secrets?|tokens?|(recovery|backup)[ _-]?codes?|(api|private|ssh)[ _-]?keys?)([^a-z]|$)").expect("valid");
    let max = cfg.max_file_mb * 1024 * 1024;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in &cfg.roots {
        if !root.is_dir() {
            rep.missing_roots.push(root.clone());
            continue;
        }
        let skip: Vec<String> = cfg.skip_dirs.iter().map(|s| s.to_lowercase()).collect();
        let plain = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
        let exclude: Vec<String> = cfg.exclude.iter().map(PathBuf::as_path).chain([data_dir]).map(plain).collect();
        let walker = WalkBuilder::new(root)
            .standard_filters(false)
            .follow_links(false)
            .filter_entry(move |e| {
                if e.depth() == 0 || !e.file_type().is_some_and(|t| t.is_dir()) {
                    return true;
                }
                let name = e.file_name().to_string_lossy().to_lowercase();
                // Dot folders hold settings and caches; a pyvenv.cfg marks a Python environment.
                !(name.starts_with('.') || name.starts_with('$') || skip.contains(&name) || exclude.contains(&plain(e.path())) || e.path().join("pyvenv.cfg").is_file())
            })
            .build();
        for e in walker.flatten() {
            let p = e.path();
            if !e.file_type().is_some_and(|t| t.is_file()) || !cfg.extensions.contains(&ext(p)) {
                continue;
            }
            let name = e.file_name().to_string_lossy();
            // "~$" is Office's lock file; CMakeLists and requirements are code.
            if name.starts_with("~$") || name.starts_with('.') || cfg.skip_files.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            if !seen.insert(p.to_path_buf()) {
                continue;
            }
            rep.found += 1;
            if secret.is_match(&p.strip_prefix(root).unwrap_or(p).to_string_lossy()) {
                rep.secret += 1;
            } else if is_online_only(&m) {
                rep.online_only += 1;
            } else if m.len() > max {
                rep.too_big += 1;
            } else {
                let t: chrono::DateTime<chrono::Local> = m.modified().unwrap_or(std::time::UNIX_EPOCH).into();
                out.push(Found { path: p.to_path_buf(), stamp: format!("{}:{}:{VERSION}", t.timestamp_millis(), m.len()), date: t.format("%Y-%m-%d").to_string() });
            }
        }
    }
    out
}

/// Folder and file name: what a person calls the file, and often its subject.
fn title(p: &Path) -> String {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match p.parent().map(name).filter(|n| !n.is_empty()) {
        Some(folder) => format!("{folder}/{}", name(p)),
        None => name(p),
    }
}

fn read_text(p: &Path) -> Result<String, String> {
    let bytes = std::fs::read(p).map_err(|e| e.to_string())?;
    if tools::extract::is_document(p) {
        return tools::extract::extract(p, &bytes);
    }
    if tools::util::looks_binary(&bytes) {
        return Err("not a text file".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Access tokens and private keys inside a document are not stored.
fn without_secrets(text: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY-----|\z)",
            r"|\b(hf_[A-Za-z0-9]{20,}|sk-[A-Za-z0-9_-]{20,}|(AKIA|ASIA)[A-Z0-9]{16}|gh[opsu]_[A-Za-z0-9]{30,}|github_pat_\w{30,}|AIza[\w-]{30,}|xox[abpr]-[\w-]{10,}|eyJ[\w-]{15,}\.eyJ[\w-]{15,}\.[\w-]*)"
        ))
        .expect("valid")
    });
    // Line numbers must still match fs_read's.
    RE.replace_all(text, |c: &regex::Captures| format!("[secret removed]{}", "\n".repeat(c[0].matches('\n').count()))).into_owned()
}

/// `read_text` on its own thread: the PDF extractor can panic, recurse deeply or never end.
fn read_guarded(p: &Path) -> Result<String, String> {
    let (tx, rx) = mpsc::channel();
    let path = p.to_path_buf();
    std::thread::Builder::new()
        .name("rag-read".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let _ = tx.send(read_text(&path));
        })
        .map_err(|e| e.to_string())?;
    match rx.recv_timeout(READ_TIMEOUT) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("reading took more than {} s", READ_TIMEOUT.as_secs())),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("the text extractor crashed on it".into()),
    }
}

/// One pass over the folders. Blocking; the caller holds the indexing lock.
/// `progress` gets (done, to do).
pub fn sync(ix: &RagIndex, cfg: &RagConfig, data_dir: &Path, stop: &AtomicBool, progress: &(dyn Fn(usize, usize) + Sync)) -> Result<FileReport> {
    let mut rep = FileReport::default();
    ix.fail_interrupted()?;
    let found = walk(cfg, data_dir, &mut rep);
    let have = ix.stamps(Source::File)?;

    let present: HashSet<String> = found.iter().map(|f| f.path.to_string_lossy().into_owned()).collect();
    // A folder that is not there now keeps its documents.
    let gone: Vec<String> = have.keys().filter(|k| !present.contains(*k) && !rep.missing_roots.iter().any(|r| Path::new(k).starts_with(r))).cloned().collect();
    rep.removed = ix.remove(Source::File, &gone)?;

    let todo: Vec<&Found> = found.iter().filter(|f| have.get(f.path.to_string_lossy().as_ref()) != Some(&f.stamp)).collect();
    let (next, done, indexed, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..WORKERS.min(todo.len()) {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) && error.lock().unwrap().is_none() {
                    let Some(f) = todo.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                    match index_one(ix, cfg, f) {
                        Ok(true) => indexed.fetch_add(1, Ordering::Relaxed),
                        Ok(false) => failed.fetch_add(1, Ordering::Relaxed),
                        Err(e) => {
                            *error.lock().unwrap() = Some(e);
                            break;
                        }
                    };
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1, todo.len());
                }
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }
    (rep.indexed, rep.failed) = (indexed.into_inner(), failed.into_inner());
    Ok(rep)
}

/// False when the file could not be read (recorded); Err when the index could not be written.
fn index_one(ix: &RagIndex, cfg: &RagConfig, f: &Found) -> Result<bool> {
    let key = f.path.to_string_lossy().into_owned();
    let title = title(&f.path);
    ix.begin(Source::File, &key, &title, &f.stamp)?;
    match read_guarded(&f.path) {
        Ok(text) => {
            let table = matches!(ext(&f.path).as_str(), "xlsx" | "xlsm" | "xls" | "ods" | "csv" | "tsv");
            let max = if table { cfg.max_passages.min(MAX_TABLE_PASSAGES) } else { cfg.max_passages };
            let (passages, cut) = chunk::split(&without_secrets(&text), max);
            ix.put(&Doc { source: Source::File, key, title, stamp: f.stamp.clone(), date: f.date.clone(), passages, cut })?;
            Ok(true)
        }
        Err(why) => {
            ix.fail(Source::File, &key, &title, &f.stamp, &tools::util::first_line(&why, 200))?;
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::SearchOpts;
    use std::fs;

    #[test]
    fn follows_new_changed_and_deleted_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let data = root.join("agentdata");
        for d in ["node_modules", ".hidden", "agentdata", "venv2", "taxes", "samples"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("venv2/pyvenv.cfg"), "").unwrap();
        for d in ["node_modules", ".hidden", "agentdata", "venv2", "samples"] {
            fs::write(root.join(d).join("x.md"), "a skipped walrus in a folder nobody wants").unwrap();
        }
        fs::write(root.join("taxes/2025.md"), "The refund for the walrus sanctuary was 1200 dollars").unwrap();
        fs::write(root.join("my passwords.txt"), "walrus walrus walrus walrus walrus").unwrap();
        fs::write(root.join("main.rs"), "fn walrus_walrus_walrus_walrus() {}").unwrap();
        fs::write(root.join("bad.pdf"), "not a pdf").unwrap();

        let cfg = RagConfig { roots: vec![root.clone(), tmp.path().join("unplugged")], exclude: vec![root.join("Samples/")], ..Default::default() };
        let ix = RagIndex::open_in_memory().unwrap();
        let go = || sync(&ix, &cfg, &data, &AtomicBool::new(false), &|_, _| {}).unwrap();
        let r = go();
        assert_eq!((r.found, r.indexed, r.failed, r.secret, r.missing_roots.len()), (3, 1, 1, 1, 1), "{r:?}");
        let o = SearchOpts { limit: 9, ..Default::default() };
        let h = ix.search("walrus", None, &o).unwrap();
        assert_eq!(h.len(), 1);
        assert!(h[0].key.ends_with("2025.md") && h[0].title == "taxes/2025.md");

        // Nothing changed: nothing is read again, not even the broken file.
        assert_eq!((go().indexed, go().failed), (0, 0));
        fs::write(root.join("taxes/2025.md"), "Now it is about the penguin exhibit and nothing else").unwrap();
        assert_eq!(go().indexed, 1);
        assert!(ix.search("walrus", None, &o).unwrap().is_empty());
        fs::remove_file(root.join("taxes/2025.md")).unwrap();
        assert_eq!(go().removed, 1);
        assert!(ix.is_empty());
    }

    #[test]
    fn secrets_are_neither_read_nor_stored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        fs::create_dir_all(root.join("hugging face tokens")).unwrap();
        fs::write(root.join("hugging face tokens/a.txt"), "the walrus token is written in this file").unwrap();
        fs::write(root.join("tokenizer notes.md"), format!("The walrus notes use hf_{} for the download\n-----BEGIN RSA PRIVATE KEY-----\nabc\ndef\n-----END RSA PRIVATE KEY-----\nafter the key", "a1B2".repeat(8))).unwrap();
        let ix = RagIndex::open_in_memory().unwrap();
        let cfg = RagConfig { roots: vec![root], ..Default::default() };
        let r = sync(&ix, &cfg, tmp.path(), &AtomicBool::new(false), &|_, _| {}).unwrap();
        assert_eq!((r.secret, r.indexed), (1, 1));
        let h = ix.search("walrus", None, &SearchOpts { limit: 5, ..Default::default() }).unwrap();
        assert_eq!(h.len(), 1);
        assert!(!h[0].text.contains("a1B2") && !h[0].text.contains("abc") && h[0].text.contains("[secret removed]"));
        assert_eq!(without_secrets("a\n-----BEGIN PRIVATE KEY-----\nx\n-----END PRIVATE KEY-----\nb").lines().nth(4), Some("b"));
    }

    #[test]
    fn an_unplugged_folder_keeps_its_documents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("usb");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.md"), "Notes about the lighthouse keeper").unwrap();
        let cfg = RagConfig { roots: vec![root.clone()], ..Default::default() };
        let ix = RagIndex::open_in_memory().unwrap();
        let go = || sync(&ix, &cfg, tmp.path(), &AtomicBool::new(false), &|_, _| {}).unwrap();
        go();
        fs::rename(&root, tmp.path().join("away")).unwrap();
        assert_eq!(go().removed, 0);
        assert!(!ix.is_empty());
    }
}
