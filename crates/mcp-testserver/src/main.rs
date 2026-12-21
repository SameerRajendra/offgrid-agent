//! A small MCP server over stdio: a notes store with read-only, additive and
//! destructive tools, so the agent's MCP client and tier mapping can be tested.
//!
//! `mcp-testserver [--file notes.json]`: without --file the notes live in memory.
//! `mcp-testserver --mail mailbox.json --tools tools.json`: a test mailbox that
//! stands in for the Thunderbird MCP bridge (see `mail`).

mod mail;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Note {
    id: u32,
    title: String,
    body: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct IdArgs {
    /// The note's id, from notes_list.
    id: u32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AddArgs {
    title: String,
    #[serde(default)]
    body: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SearchArgs {
    /// Text to look for in titles and bodies (case-insensitive).
    query: String,
}

#[derive(Clone)]
struct Notes {
    notes: Arc<Mutex<Vec<Note>>>,
    file: Option<PathBuf>,
    tool_router: ToolRouter<Self>,
}

impl Notes {
    fn new(file: Option<PathBuf>) -> Self {
        let notes = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| {
                vec![
                    Note { id: 1, title: "Groceries".into(), body: "milk, eggs, coffee".into() },
                    Note { id: 2, title: "Project ideas".into(), body: "offline agent; garden sensor".into() },
                ]
            });
        Self { notes: Arc::new(Mutex::new(notes)), file, tool_router: Self::tool_router() }
    }

    fn save(&self, notes: &[Note]) -> Result<(), String> {
        match &self.file {
            Some(f) => std::fs::write(f, serde_json::to_string_pretty(notes).unwrap()).map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }
}

#[tool_router]
impl Notes {
    /// List all notes (id and title).
    #[tool(annotations(read_only_hint = true))]
    fn notes_list(&self) -> String {
        let n = self.notes.lock().unwrap();
        if n.is_empty() {
            return "no notes".into();
        }
        n.iter().map(|n| format!("{}: {}", n.id, n.title)).collect::<Vec<_>>().join("\n")
    }

    /// Read one note.
    #[tool(annotations(read_only_hint = true))]
    fn notes_get(&self, Parameters(IdArgs { id }): Parameters<IdArgs>) -> Result<String, String> {
        let n = self.notes.lock().unwrap();
        n.iter().find(|n| n.id == id).map(|n| format!("# {}\n{}", n.title, n.body)).ok_or_else(|| format!("no note {id}"))
    }

    /// Find notes whose title or body contains the query.
    #[tool(annotations(read_only_hint = true))]
    fn notes_search(&self, Parameters(SearchArgs { query }): Parameters<SearchArgs>) -> String {
        let q = query.to_lowercase();
        let n = self.notes.lock().unwrap();
        let hits: Vec<String> =
            n.iter().filter(|n| n.title.to_lowercase().contains(&q) || n.body.to_lowercase().contains(&q)).map(|n| format!("{}: {}", n.id, n.title)).collect();
        if hits.is_empty() { format!("no notes match {query:?}") } else { hits.join("\n") }
    }

    /// Add a note. Returns its id.
    #[tool(annotations(read_only_hint = false, destructive_hint = false))]
    fn notes_add(&self, Parameters(AddArgs { title, body }): Parameters<AddArgs>) -> Result<String, String> {
        let mut n = self.notes.lock().unwrap();
        let id = n.iter().map(|n| n.id).max().unwrap_or(0) + 1;
        n.push(Note { id, title, body });
        self.save(&n)?;
        Ok(format!("added note {id}"))
    }

    /// Delete a note permanently.
    #[tool(annotations(read_only_hint = false, destructive_hint = true))]
    fn notes_delete(&self, Parameters(IdArgs { id }): Parameters<IdArgs>) -> Result<String, String> {
        let mut n = self.notes.lock().unwrap();
        let before = n.len();
        n.retain(|n| n.id != id);
        if n.len() == before {
            return Err(format!("no note {id}"));
        }
        self.save(&n)?;
        Ok(format!("deleted note {id}"))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Notes {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions("A small notes store.")
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let (mut file, mut mailbox, mut tools) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--file" => file = args.next().map(PathBuf::from),
            "--mail" => mailbox = args.next().map(PathBuf::from),
            "--tools" => tools = args.next().map(PathBuf::from),
            _ => {}
        }
    }
    if let Some(mb) = mailbox {
        let tools = tools.ok_or_else(|| anyhow::anyhow!("--mail needs --tools <tools.json>"))?;
        let service = mail::MailServer::new(mb, tools)?.serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        return Ok(());
    }
    let service = Notes::new(file).serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
