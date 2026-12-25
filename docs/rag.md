# Search over your documents and calendar (agentic RAG)

`knowledge_search` lets the agent find passages in your documents and calendar by meaning as well as by words. The agent decides when to search, reads what comes back, searches again with other words if it has to, opens the file at the line it was given, and names its source. Everything runs on this machine.

## How it works

1. **Read.** `crates/rag` walks the folders in `[rag] roots`, extracts text the same way `fs_read` does, and cuts it into passages of about 1,200 characters that remember their line. Calendar events come from Thunderbird with read-only calls; a repeating event is one document listing its nearest dates.
2. **Words.** Passages go into an SQLite full-text index (`<data>/rag.db`), so they can be found at once.
3. **Meaning.** `nomic-embed-text-v1.5` turns each passage into a vector on its own llama-server (port 8082, about 280 MB of GPU memory, freed after 5 idle minutes). Vectors are stored as one byte per dimension.
4. **Search.** The best matches by words and by meaning are merged by rank (reciprocal rank fusion). Near-identical passages, such as versions of a résumé, become one hit that names the others.
5. **Rerank.** `Qwen3-Reranker-0.6B` (port 8083, about 1 GB of GPU memory, freed after 5 idle minutes) reads the 20 best candidates together with the question and orders them by how well they answer it, from 0 to 1. Below `weak` (0.5) a passage is marked weak. When all are, the agent gets only three of them and is told to search once more and then say it is not there. That instruction comes after the passages: before them, the model once invented the cover of a pet insurance that is in no document. If an answer after such a search does not say that nothing was found, the agent adds a note that the search found no clear match and the answer needs checking. Searches of the calendar alone skip this step: which event is the last or the next shows only among all of them.

If the embedding model cannot start, search uses words only and says so. If the reranker cannot, results stay in the order found, and matches below a similarity of 0.60 are marked weak. `enabled = false` under `[rag.rerank]` turns it off.

## Keeping it current

The app updates the index at launch and every `sync_minutes`; embedding waits while a chat or mail triage uses the GPU. By hand:

```powershell
cargo run -p cli -- index                         # update; can be stopped and continued
cargo run -p cli -- index search "when does my lease end" --source files --folder Documents
cargo run -p cli -- index status --failed         # counts, and the files that could not be read
```

Deleting `rag.db` is safe: the next update builds it again.

## What is left out

- Folders of programs, builds, dependencies and settings (`skip_dirs`, dot folders, Python environments), paths under `exclude`, and the agent's own data folder.
- Files or folders whose name mentions passwords, tokens, secrets, credentials or keys. Access tokens and private keys inside other documents are replaced with `[secret removed]`. This catches common formats, not every secret.
- Files that are only in OneDrive or on the phone: reading them would download them. Choose "Always keep on this device" in Explorer to include them.
- Code. `fs_search` is better at that; add extensions under `[rag] extensions` to change it.
- Scanned PDFs without text, files over `max_file_mb`, and everything after the first `max_passages` passages of a document (40 for spreadsheets).
- Mail. The agent searches it live in Thunderbird.

## Safety

The tool only reads. Results outside the allowed folders are dropped when `allow_all_folders` is off. Documents and invitations can be written by others, so a search marks the run as having seen outside content, as reading mail does, and later dangerous calls warn about it.

## Results (22 December 2026, RTX 4060 Laptop, Qwen3.5-9B)

| | |
|---|---|
| Indexed | 3,122 documents and 170 events, about 75,000 passages, `rag.db` 216 MB |
| First build | 13.5 minutes, of which reading 50 s and embedding 12.7 min; up to 2.7 GB of RAM for a moment |
| Later updates | about 8 s |
| GPU memory | 7.4 GB of 8.2 GB with the chat, embedding and reranking models loaded (6.4 GB without the reranker) |

`agent eval --tasks "rag-*"` asks questions worded differently from the documents, over a folder of 24 files and a mock calendar. The first eight tasks, one attempt each:

| | Passed | Mean steps | Mean tokens |
|---|---|---|---|
| With the index | 8/8 | 2.0 | 9,900 |
| `[rag] enabled = false` | 7/8 | 5.8 | 24,900 |

### The reranker

The chat model wrote questions about 190 random passages of the real index; 167 that name their subject were kept. For 100 of them it then judged, without knowing which setup found it, whether a passage answers the question:

| | Best passage answers | One of the top 3 answers |
|---|---|---|
| No reranker | 74 | 85 |
| **Qwen3-Reranker-0.6B, 20 candidates** | **85** | **92** |
| Qwen3-Reranker-0.6B, 40 candidates | 84 | 90 |
| bge-reranker-v2-m3, 20 candidates | 81 | 90 |
| bge-reranker-v2-m3, 40 candidates | 83 | 92 |

The gain is real, the differences between the rerankers are too small to tell. The exact source passage came up in the top 6 for 39% without and 42 to 46% with a reranker; other documents often answer as well.

It also shows when there is no answer. The best similarity (middle 90%) was 0.72 to 0.86 for these questions and 0.60 to 0.70 for 20 questions about things that are not there, but short questions fall in between: "when does my car lease end" finds the apartment lease at 0.70. The reranker gave it 0.06, those 20 at most about 0.04, and nearly all of the answerable ones above 0.99.

Reranking 20 passages takes about 0.4 s. A first search after a pause waits 5 to 8 s for the models to load.

To measure again: `cargo run -p rag --example search_bench` (see the top of that file).

## Known limits

- **"List all" questions can be incomplete.** A search returns the best 6 to 15 passages, not everything. "Which companies did I interview with in September?" missed some or ran long in testing, while "last", "next" and single-fact questions were right.
- GPU memory is nearly full with all three models. If other programs need it, turn the reranker off.
