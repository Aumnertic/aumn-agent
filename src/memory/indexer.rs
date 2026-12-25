use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail, ensure};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::store::{MIGRATION_0002, Store, now_ms};

use super::MemoryRepo;
use super::markdown::HeadingScanner;

const CHUNK_CHARS: usize = 1600;
const INDEX_STATE: &str = "memory.index_state";

#[derive(Debug, Clone)]
pub struct MarkdownChunk {
    pub heading_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub raw_markdown: String,
}

pub fn chunk_markdown(rel: &str, document: &str) -> Vec<MarkdownChunk> {
    let lines: Vec<_> = document.split_inclusive('\n').collect();
    let mut chunks = Vec::new();
    let mut scanner = HeadingScanner::default();
    let mut h1 = None;
    let mut heading = rel.to_owned();
    let mut start = 0;
    for (index, line) in lines.iter().enumerate() {
        if let Some((level, title)) = scanner.heading(line) {
            split_section(&mut chunks, &lines[start..index], start, &heading);
            heading = rel.to_owned();
            if level == 1 {
                h1 = Some(title);
            }
            if let Some(parent) = h1 {
                heading.push_str(&format!(" > # {parent}"));
            }
            if level == 2 {
                heading.push_str(&format!(" > ## {title}"));
            }
            start = index;
        }
    }
    split_section(&mut chunks, &lines[start..], start, &heading);
    chunks
}

fn split_section(output: &mut Vec<MarkdownChunk>, lines: &[&str], base: usize, heading: &str) {
    let lengths: Vec<_> = lines.iter().map(|line| line.chars().count()).collect();
    let mut start = 0;
    let mut emit = |raw_markdown: String, start: usize, end: usize| {
        if !raw_markdown.trim().is_empty() {
            output.push(MarkdownChunk {
                heading_path: heading.to_owned(),
                start_line: base + start + 1,
                end_line: base + end,
                raw_markdown,
            });
        }
    };
    while start < lines.len() {
        let mut chars = 0;
        let mut end = start;
        let mut paragraph_end = None;
        while end < lines.len() && chars + lengths[end] <= CHUNK_CHARS {
            chars += lengths[end];
            if lines[end].trim().is_empty() {
                paragraph_end = Some(end + 1);
            }
            end += 1;
        }
        if end == start {
            let mut remainder = lines[start];
            while remainder.chars().count() > CHUNK_CHARS {
                let offset =
                    crate::reliability::utf8::find_semantic_split_offset(remainder, CHUNK_CHARS, None);
                if offset == 0 || offset >= remainder.len() {
                    break;
                }
                let (piece, rest) = remainder.split_at(offset);
                emit(piece.to_owned(), start, start + 1);
                remainder = rest;
            }
            emit(remainder.to_owned(), start, start + 1);
            start += 1;
        } else {
            if end < lines.len()
                && let Some(last_paragraph) = paragraph_end
            {
                end = last_paragraph;
            }
            emit(lines[start..end].concat(), start, end);
            start = end;
        }
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    static JIEBA: OnceLock<jieba_rs::Jieba> = OnceLock::new();
    JIEBA
        .get_or_init(jieba_rs::Jieba::new)
        .cut_for_search(text, true)
        .into_iter()
        .flat_map(|token| token.word.split(|ch: char| !ch.is_alphanumeric()))
        .filter(|word| !word.is_empty())
}

fn tokenize(text: &str) -> String {
    words(text).collect::<Vec<_>>().join(" ")
}

fn match_expression(query: &str) -> String {
    let mut seen = BTreeSet::new();
    words(query)
        .filter(|word| seen.insert(*word))
        .take(64)
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncStats {
    pub scanned_files: usize,
    pub changed_files: usize,
    pub removed_files: usize,
    pub indexed_chunks: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub rel_path: String,
    pub heading_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub score: f64,
    pub snippet: String,
}

#[derive(Clone, Copy, Default)]
pub enum SearchScope {
    #[default]
    All,
    Daily,
    People,
    Projects,
    Core,
}

impl SearchScope {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "all" => Ok(Self::All),
            "daily" => Ok(Self::Daily),
            "people" => Ok(Self::People),
            "projects" => Ok(Self::Projects),
            "core" => Ok(Self::Core),
            _ => bail!("unknown memory search scope: {name}"),
        }
    }

    fn includes(self, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::Daily => path.starts_with("memory/"),
            Self::People => path.starts_with("people/"),
            Self::Projects => path.starts_with("projects/"),
            Self::Core => super::CORE_FILES.iter().any(|(name, _)| *name == path),
        }
    }
}

struct IndexedFile {
    mtime_ns: i64,
    hash: String,
}

struct FileUpdate {
    path: String,
    mtime_ns: i64,
    hash: String,
    doc_date: Option<String>,
    chunks: Option<Vec<PreparedChunk>>,
}

struct PreparedChunk {
    source: MarkdownChunk,
    heading: String,
    body: String,
}

pub struct MemoryIndexer {
    repo: MemoryRepo,
    store: Store,
    index_connection: Mutex<Option<Store>>,
}

impl MemoryIndexer {
    pub fn new(repo: MemoryRepo, store: Store) -> Self {
        Self {
            repo,
            store,
            index_connection: Mutex::default(),
        }
    }

    fn connection(&self) -> Result<Store> {
        let mut connection = self
            .index_connection
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(conn) = connection.as_ref() {
            return Ok(conn.clone());
        }
        let store = self.store.isolated_connection()?;
        *connection = Some(store.clone());
        Ok(store)
    }

    pub fn sync_incremental(&self) -> Result<SyncStats> {
        self.sync(false)
    }

    pub fn rebuild_all(&self) -> Result<SyncStats> {
        self.sync(true)
    }

    fn sync(&self, rebuild: bool) -> Result<SyncStats> {
        ensure!(self.repo.config().enabled, "memory is disabled");
        let store = self.connection()?;
        if rebuild {
            store.lock().execute_batch(MIGRATION_0002)?;
        }
        let root = self
            .repo
            .path()
            .canonicalize()
            .context("memory repository is not initialized")?;
        let repo_key = root.to_str().context("memory path is not UTF-8")?;

        for _ in 0..3 {
            let (state, mut known, reset) = {
                let mut conn = store.lock();
                let tx = conn.transaction()?;
                let state = index_state(&tx)?;
                let reset = rebuild || state.as_ref().is_none_or(|(path, _)| path != repo_key);
                let known = if reset {
                    BTreeMap::new()
                } else {
                    indexed_files(&tx)?
                };
                (state, known, reset)
            };

            let mut files = Vec::new();
            scan_markdown(&root, &mut files)?;
            let mut stats = SyncStats {
                scanned_files: files.len(),
                ..SyncStats::default()
            };
            let mut updates = Vec::new();
            for path in files {
                let relative = path
                    .strip_prefix(&root)?
                    .to_str()
                    .context("non-UTF-8 memory filename")?;
                let previous = known.remove(relative);
                if let Some(update) = prepare_file(relative, &path, previous)? {
                    stats.indexed_chunks += update.chunks.as_ref().map_or(0, Vec::len);
                    updates.push(update);
                }
            }
            stats.changed_files = updates.len();
            stats.removed_files = known.len();
            if !reset && updates.is_empty() && known.is_empty() {
                return Ok(stats);
            }

            let mut conn = store.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if index_state(&tx)? != state {
                continue;
            }
            if reset {
                tx.execute_batch("DELETE FROM memory_chunks_fts; DELETE FROM memory_chunks; DELETE FROM memory_files;")?;
            }
            for removed in known.keys() {
                remove_chunks(&tx, removed)?;
                tx.execute("DELETE FROM memory_files WHERE rel_path = ?1", [removed])?;
            }
            for update in updates {
                index_update(&tx, update)?;
            }
            let generation = state.map_or(1, |(_, count)| count.saturating_add(1));
            tx.execute(
                "INSERT INTO runtime_kv(key, value_json, updated_at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at_ms=excluded.updated_at_ms",
                params![INDEX_STATE, serde_json::to_string(&(repo_key, generation))?, now_ms()],
            )?;
            tx.commit()?;
            return Ok(stats);
        }
        bail!("memory index changed during sync, retry the request")
    }

    pub fn search(
        &self,
        query: &str,
        scope: SearchScope,
        limit: Option<usize>,
    ) -> Result<Vec<SearchHit>> {
        self.sync_incremental()?;
        let expression = match_expression(query);
        let limit = limit.unwrap_or(self.repo.config().search_top_k).min(100);
        if expression.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let store = self.connection()?;
        let now = Timestamp::now().as_millisecond();
        let conn = store.lock();
        let mut stmt = conn.prepare(
            "SELECT c.rel_path, c.heading_path, c.start_line, c.end_line, c.mtime_ms, c.doc_date,
                    substr(c.raw_markdown, 1, 480), bm25(memory_chunks_fts, 0.0, 5.0, 3.0, 1.0)
             FROM memory_chunks_fts JOIN memory_chunks c ON c.chunk_id = memory_chunks_fts.chunk_id
             WHERE memory_chunks_fts MATCH ?1",
        )?;
        let rows = stmt.query_map([&expression], |row| {
            let date: Option<String> = row.get(5)?;
            let modified: i64 = row.get(4)?;
            let days_ago = date
                .as_deref()
                .and_then(parse_daily_date)
                .and_then(|date| date.at(0, 0, 0, 0).to_zoned(TimeZone::UTC).ok())
                .map_or_else(
                    || now.saturating_sub(modified).max(0) as f64 / 86_400_000.0,
                    |date| {
                        (now.div_euclid(86_400_000)
                            - date.timestamp().as_millisecond().div_euclid(86_400_000))
                        .max(0) as f64
                    },
                );
            let base_rel = -row.get::<_, f64>(7)?;
            let raw_snippet: String = row.get(6)?;
            let snippet =
                crate::reliability::utf8::clean_torn_grapheme_tail(&raw_snippet).to_owned();
            Ok(SearchHit {
                rel_path: row.get(0)?,
                heading_path: row.get(1)?,
                start_line: row.get(2)?,
                end_line: row.get(3)?,
                snippet,
                score: base_rel * (1.0 + 0.35 * (-days_ago / 30.0).exp()),
            })
        })?;
        let mut hits: Vec<_> = rows
            .filter(|row| match row {
                Ok(hit) => scope.includes(&hit.rel_path),
                Err(_) => true,
            })
            .collect::<rusqlite::Result<_>>()?;
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then(a.rel_path.cmp(&b.rel_path))
                .then(a.start_line.cmp(&b.start_line))
        });
        hits.truncate(limit);
        Ok(hits)
    }
}

fn indexed_files(conn: &Connection) -> Result<BTreeMap<String, IndexedFile>> {
    let mut stmt = conn.prepare("SELECT rel_path, mtime_ns, content_sha256 FROM memory_files")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get(0)?,
            IndexedFile {
                mtime_ns: row.get(1)?,
                hash: row.get(2)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn index_state(conn: &Connection) -> Result<Option<(String, u64)>> {
    let state: Option<String> = conn
        .query_row(
            "SELECT value_json FROM runtime_kv WHERE key = ?1",
            [INDEX_STATE],
            |row| row.get(0),
        )
        .optional()?;
    Ok(state
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok()))
}

fn scan_markdown(dir: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            scan_markdown(&path, paths)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            paths.push(path);
        }
    }
    Ok(())
}

fn prepare_file(
    relative: &str,
    path: &Path,
    previous: Option<IndexedFile>,
) -> Result<Option<FileUpdate>> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_file(), "memory file changed during scan");
    let modified = metadata.modified()?;
    let mtime_ns = match modified.duration_since(UNIX_EPOCH) {
        Ok(delta) => i64::try_from(delta.as_nanos()).unwrap_or(i64::MAX),
        Err(err) => -i64::try_from(err.duration().as_nanos()).unwrap_or(i64::MAX),
    };
    if previous
        .as_ref()
        .is_some_and(|stamp| stamp.mtime_ns == mtime_ns)
    {
        return Ok(None);
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("reading memory document {relative}"))?;
    let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    let chunks = if previous.as_ref().is_some_and(|file| file.hash == hash) {
        None
    } else {
        Some(
            chunk_markdown(relative, &text)
                .into_iter()
                .map(|source| PreparedChunk {
                    heading: tokenize(&source.heading_path),
                    body: tokenize(&source.raw_markdown),
                    source,
                })
                .collect(),
        )
    };
    let doc_date = relative
        .strip_prefix("memory/")
        .and_then(|name| name.strip_suffix(".md"))
        .and_then(parse_daily_date)
        .map(|date| date.to_string());
    Ok(Some(FileUpdate {
        path: relative.to_owned(),
        mtime_ns,
        hash,
        doc_date,
        chunks,
    }))
}

pub(super) fn parse_daily_date(text: &str) -> Option<Date> {
    let date: Date = text.parse().ok()?;
    (text.len() == 10 && date.to_string() == text).then_some(date)
}

fn remove_chunks(conn: &Connection, path: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM memory_chunks_fts WHERE chunk_id IN (SELECT chunk_id FROM memory_chunks WHERE rel_path = ?1)",
        [path],
    )?;
    conn.execute("DELETE FROM memory_chunks WHERE rel_path = ?1", [path])?;
    Ok(())
}

fn index_update(conn: &Connection, update: FileUpdate) -> Result<()> {
    let mtime_ms = update.mtime_ns.div_euclid(1_000_000);
    conn.execute(
        "INSERT INTO memory_files (rel_path, mtime_ms, mtime_ns, content_sha256, doc_date, indexed_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(rel_path) DO UPDATE SET
           mtime_ms=excluded.mtime_ms, mtime_ns=excluded.mtime_ns,
           content_sha256=excluded.content_sha256, doc_date=excluded.doc_date, indexed_at_ms=excluded.indexed_at_ms",
        params![update.path, mtime_ms, update.mtime_ns, update.hash, update.doc_date, now_ms()],
    )?;
    if let Some(chunks) = update.chunks {
        remove_chunks(conn, &update.path)?;
        let path_token = tokenize(&update.path);
        let mut insert_chunk = conn.prepare_cached(
            "INSERT INTO memory_chunks (rel_path, heading_path, start_line, end_line, raw_markdown, mtime_ms, doc_date)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut insert_fts = conn.prepare_cached(
            "INSERT INTO memory_chunks_fts (chunk_id, rel_path_tok, heading_tok, body_tok) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for chunk in chunks {
            let c = chunk.source;
            insert_chunk.execute(params![
                update.path,
                c.heading_path,
                c.start_line,
                c.end_line,
                c.raw_markdown,
                mtime_ms,
                update.doc_date
            ])?;
            insert_fts.execute(params![
                conn.last_insert_rowid(),
                path_token,
                chunk.heading,
                chunk.body
            ])?;
        }
    } else {
        conn.execute(
            "UPDATE memory_chunks SET mtime_ms = ?2 WHERE rel_path = ?1",
            params![update.path, mtime_ms],
        )?;
    }
    Ok(())
}
