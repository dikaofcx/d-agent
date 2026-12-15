use crate::message::{Message, Role, ToolCall};
use crate::util::{new_id, now_rfc3339};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub parent_id: Option<String>,
    pub model: String,
    pub provider: String,
    pub cwd: String,
    pub platform: String,
    pub summary: Option<String>,
    pub compacted_through: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GcReport {
    pub sessions: usize,
    pub messages: usize,
    pub events: usize,
    pub dry_run: bool,
}

fn insert_message_tx(
    tx: &rusqlite::Transaction<'_>,
    fts: bool,
    session_id: &str,
    msg: &Message,
    now: &str,
) -> Result<i64> {
    let tool_calls = msg
        .tool_calls
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    tx.execute(
        "INSERT INTO messages (session_id,role,content,tool_calls,tool_call_id,name,reasoning,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            session_id,
            msg.role.as_str(),
            msg.content,
            tool_calls,
            msg.tool_call_id,
            msg.name,
            msg.reasoning,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    if !msg.content.trim().is_empty() {
        if fts {
            tx.execute(
                "INSERT INTO messages_fts (content,message_id,session_id) VALUES (?1,?2,?3)",
                params![msg.content, id, session_id],
            )?;
        } else {
            tx.execute(
                "INSERT INTO messages_plain_search (content,message_id,session_id) VALUES (?1,?2,?3)",
                params![msg.content, id, session_id],
            )?;
        }
    }
    tx.execute(
        "UPDATE sessions SET updated_at=?2 WHERE id=?1",
        params![session_id, now],
    )?;
    Ok(id)
}

fn delete_session_rows(tx: &rusqlite::Transaction<'_>, fts: bool, session_id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM messages_fts WHERE session_id=?1",
        params![session_id],
    )
    .ok();
    if !fts {
        tx.execute(
            "DELETE FROM messages_plain_search WHERE session_id=?1",
            params![session_id],
        )
        .ok();
    }
    tx.execute(
        "DELETE FROM messages WHERE session_id=?1",
        params![session_id],
    )?;
    tx.execute(
        "DELETE FROM turn_metrics WHERE session_id=?1",
        params![session_id],
    )?;
    tx.execute(
        "DELETE FROM learning_events WHERE session_id=?1",
        params![session_id],
    )?;
    tx.execute("DELETE FROM todos WHERE session_id=?1", params![session_id])?;
    tx.execute(
        "DELETE FROM learning_state WHERE session_id=?1",
        params![session_id],
    )?;
    tx.execute(
        "UPDATE sessions SET parent_id=NULL WHERE parent_id=?1",
        params![session_id],
    )?;
    tx.execute("DELETE FROM sessions WHERE id=?1", params![session_id])?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ActiveHistory {
    pub summary: Option<String>,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub session_id: String,
    pub title: String,
    pub role: String,
    pub snippet: String,
    pub message_id: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageTotals {
    pub turns: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tool_calls: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnMetric {
    pub session_id: String,
    pub turn: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tool_calls: u64,
    pub duration_ms: u64,
    pub model: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningEvent {
    pub id: i64,
    pub session_id: Option<String>,
    pub kind: String,
    pub summary: String,
    pub detail: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LearningState {
    pub last_review_turn: usize,
    pub reviews: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillStat {
    pub name: String,
    pub uses: u64,
    pub successes: u64,
    pub failures: u64,
    pub last_used: Option<String>,
    pub created_at: Option<String>,
}

impl SkillStat {
    /// Ranking combines Bayesian reliability, reuse and freshness. A few uses
    /// therefore do not outweigh a long, consistently successful record.
    pub fn score(&self) -> f64 {
        let attempts = (self.successes + self.failures) as f64;
        let reliability = (self.successes as f64 + 1.0) / (attempts + 2.0);
        let reuse = (self.uses as f64).ln_1p() * 0.03;

        let freshness = match self.last_used.as_deref() {
            Some(raw) => match DateTime::parse_from_rfc3339(raw) {
                Ok(last) => {
                    let age_days = (Utc::now() - last.with_timezone(&Utc)).num_seconds().max(0)
                        as f64
                        / 86_400.0;
                    0.12 * (-age_days / 30.0).exp()
                }
                Err(_) => 0.0,
            },
            None => 0.0,
        };
        // Explicit confidence decay: every recorded failure multiplies the
        // score down, so a skill that keeps failing sinks below fresh peers
        // instead of coasting on its Bayesian reliability alone.
        let failure_decay = (-(self.failures as f64) / 3.0).exp();
        ((reliability * 0.85 + reuse + freshness) * failure_decay).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Insights {
    pub sessions: u64,
    pub messages: u64,
    pub turns: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tool_calls: u64,
    pub reviews: u64,
    pub facts_saved: u64,
    pub skills_created: u64,
    pub skills_patched: u64,
    pub skill_uses: u64,
    /// Tokens spent by learning reviews, split out from real turns.
    pub review_prompt_tokens: u64,
    pub review_completion_tokens: u64,
}

pub struct SessionStore {
    conn: Mutex<Connection>,
    fts: bool,
}

impl SessionStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening session database {}", path.display()))?;
        let store = Self::from_connection(conn)?;
        // Finish any turn interrupted by a previous crash before callers read
        // history, so an orphaned user message never loads into a prompt.
        store.recover_incomplete_turns()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                parent_id TEXT,
                model TEXT NOT NULL,
                provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                platform TEXT NOT NULL DEFAULT 'cli',
                summary TEXT,
                compacted_through INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC);

            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                role TEXT NOT NULL,
                content TEXT NOT NULL DEFAULT '',
                tool_calls TEXT,
                tool_call_id TEXT,
                name TEXT,
                reasoning TEXT,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, id);

            CREATE TABLE IF NOT EXISTS turn_metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                turn INTEGER NOT NULL,
                prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0,
                tool_calls INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                model TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS learning_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT,
                kind TEXT NOT NULL,
                summary TEXT NOT NULL,
                detail TEXT,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_learning_created ON learning_events(created_at);

            CREATE TABLE IF NOT EXISTS learning_state (
                session_id TEXT PRIMARY KEY,
                last_review_turn INTEGER NOT NULL DEFAULT 0,
                reviews INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS todos (
                session_id TEXT NOT NULL,
                todo_id TEXT NOT NULL,
                content TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                position INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (session_id, todo_id)
            );

            CREATE TABLE IF NOT EXISTS turn_journal (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                turn_id TEXT NOT NULL,
                first_message_id INTEGER NOT NULL,
                started_at TEXT NOT NULL,
                completed_at TEXT,
                UNIQUE(session_id, turn_id)
            );
            CREATE INDEX IF NOT EXISTS idx_turn_journal_open ON turn_journal(completed_at);

            CREATE TABLE IF NOT EXISTS skill_usage (
                name TEXT PRIMARY KEY,
                uses INTEGER NOT NULL DEFAULT 0,
                successes INTEGER NOT NULL DEFAULT 0,
                failures INTEGER NOT NULL DEFAULT 0,
                last_used TEXT,
                created_at TEXT
            );
            "#,
        )?;

        let fts = conn
            .execute_batch(
                r#"
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    content,
                    message_id UNINDEXED,
                    session_id UNINDEXED,
                    tokenize='porter unicode61'
                );
                "#,
            )
            .is_ok();
        if !fts {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS messages_plain_search (
                    content TEXT NOT NULL,
                    message_id INTEGER NOT NULL,
                    session_id TEXT NOT NULL
                );",
            )?;
        }
        let store = Self {
            conn: Mutex::new(conn),
            fts,
        };
        store.ensure_meta()?;
        Ok(store)
    }

    fn ensure_meta(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        Ok(())
    }

    pub fn fts_enabled(&self) -> bool {
        self.fts
    }

    pub fn create_session(
        &self,
        title: &str,
        model: &str,
        provider: &str,
        cwd: &Path,
        platform: &str,
        parent_id: Option<&str>,
    ) -> Result<Session> {
        let now = now_rfc3339();
        let session = Session {
            id: new_id("ses"),
            title: if title.trim().is_empty() {
                "New session".into()
            } else {
                title.to_string()
            },
            created_at: now.clone(),
            updated_at: now,
            parent_id: parent_id.map(str::to_string),
            model: model.to_string(),
            provider: provider.to_string(),
            cwd: cwd.display().to_string(),
            platform: platform.to_string(),
            summary: None,
            compacted_through: None,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (id,title,created_at,updated_at,parent_id,model,provider,cwd,platform)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                session.id,
                session.title,
                session.created_at,
                session.updated_at,
                session.parent_id,
                session.model,
                session.provider,
                session.cwd,
                session.platform
            ],
        )?;
        Ok(session)
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id,title,created_at,updated_at,parent_id,model,provider,cwd,platform,summary,compacted_through
             FROM sessions WHERE id=?1",
            params![id],
            row_to_session,
        )
        .optional()
        .context("loading session")
    }

    pub fn latest_session(&self) -> Result<Option<Session>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id,title,created_at,updated_at,parent_id,model,provider,cwd,platform,summary,compacted_through
             FROM sessions WHERE platform NOT IN ('review') ORDER BY updated_at DESC LIMIT 1",
            [],
            row_to_session,
        )
        .optional()
        .context("loading latest session")
    }

    pub fn list_sessions(&self, limit: usize, include_reviews: bool) -> Result<Vec<Session>> {
        let conn = self.conn.lock().unwrap();
        let sql = if include_reviews {
            "SELECT id,title,created_at,updated_at,parent_id,model,provider,cwd,platform,summary,compacted_through
             FROM sessions ORDER BY updated_at DESC LIMIT ?1"
        } else {
            "SELECT id,title,created_at,updated_at,parent_id,model,provider,cwd,platform,summary,compacted_through
             FROM sessions WHERE platform NOT IN ('review') ORDER BY updated_at DESC LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![limit as i64], row_to_session)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Copies a session into a new child so a different model or prompt can be
    /// tried from the same point. `at` keeps the first N messages (all when
    /// `None`); the child records `parent_id` and platform `fork`.
    pub fn fork_session(
        &self,
        parent_id: &str,
        at: Option<usize>,
        title: Option<&str>,
    ) -> Result<Session> {
        let parent = self
            .get_session(parent_id)?
            .ok_or_else(|| anyhow!("session '{parent_id}' not found"))?;
        let messages = self.session_messages_all(parent_id)?;
        let keep = match at {
            Some(0) => return Err(anyhow!("--at must be at least 1")),
            Some(n) => n.min(messages.len()),
            None => messages.len(),
        };
        let child_title = match title.map(str::trim).filter(|t| !t.is_empty()) {
            Some(title) => title.to_string(),
            None => format!("Fork of {}", parent.title),
        };
        let child = self.create_session(
            &child_title,
            &parent.model,
            &parent.provider,
            Path::new(&parent.cwd),
            "fork",
            Some(parent_id),
        )?;
        for message in messages.iter().take(keep) {
            self.append_message(&child.id, message)?;
        }
        Ok(child)
    }

    pub fn set_title(&self, session_id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET title=?2, updated_at=?3 WHERE id=?1",
            params![session_id, title, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Reclaims free pages and refreshes planner stats (`doctor --fix`).
    pub fn vacuum(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("PRAGMA optimize; VACUUM;")?;
        Ok(())
    }

    /// Deletes every message after the first `keep` stored messages
    /// (a rewind). Returns how many messages were removed.
    pub fn truncate_after(&self, session_id: &str, keep: usize) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let cut_id: i64 = if keep == 0 {
            0
        } else {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT id FROM messages WHERE session_id=?1 ORDER BY id LIMIT 1 OFFSET ?2",
                    params![session_id, keep as i64 - 1],
                    |row| row.get(0),
                )
                .optional()?;
            match found {
                Some(id) => id,
                None => return Ok(0), // keep >= message count: nothing to rewind
            }
        };
        let first_deleted_at: Option<String> = conn
            .query_row(
                "SELECT created_at FROM messages WHERE session_id=?1 AND id>?2 ORDER BY id LIMIT 1",
                params![session_id, cut_id],
                |row| row.get(0),
            )
            .optional()?;
        let _ = conn.execute(
            "DELETE FROM messages_plain_search WHERE session_id=?1 AND message_id>?2",
            params![session_id, cut_id],
        );
        let removed = conn.execute(
            "DELETE FROM messages WHERE session_id=?1 AND id>?2",
            params![session_id, cut_id],
        )?;
        if let Some(at) = first_deleted_at {
            let _ = conn.execute(
                "DELETE FROM turn_metrics WHERE session_id=?1 AND created_at>=?2",
                params![session_id, at],
            );
        }
        Ok(removed)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        delete_session_rows(&tx, self.fts, session_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Prune sessions older than `older_than_days`, always keeping the newest
    /// `keep_last`. Returns what was removed (or would be, with `dry_run`).
    /// Fork children of pruned sessions survive with `parent_id` cleared.
    pub fn gc(&self, older_than_days: u32, keep_last: usize, dry_run: bool) -> Result<GcReport> {
        // `days = 0` means "no age floor": prune everything not protected by
        // keep_last, which is what tests and manual cleanups want.
        let cutoff = if older_than_days == 0 {
            "9999-12-31T23:59:59Z".to_string()
        } else {
            (Utc::now() - chrono::Duration::days(older_than_days as i64))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        };
        let mut conn = self.conn.lock().unwrap();
        let ids: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM sessions
                 WHERE updated_at < ?1
                   AND id NOT IN (
                       SELECT id FROM sessions ORDER BY updated_at DESC LIMIT ?2
                   )
                 ORDER BY updated_at ASC",
            )?;
            let rows = stmt.query_map(params![cutoff, keep_last as i64], |row| row.get(0))?;
            rows.collect::<std::result::Result<Vec<String>, _>>()?
        };
        let count = |sql: &str, id: &str| -> Result<usize> {
            let total: i64 = conn.query_row(sql, params![id], |row| row.get(0))?;
            Ok(total.max(0) as usize)
        };
        let mut report = GcReport {
            dry_run,
            sessions: ids.len(),
            ..GcReport::default()
        };
        for id in &ids {
            report.messages += count("SELECT COUNT(*) FROM messages WHERE session_id=?1", id)?;
            report.events += count(
                "SELECT COUNT(*) FROM learning_events WHERE session_id=?1",
                id,
            )?;
        }
        if dry_run || ids.is_empty() {
            return Ok(report);
        }
        let tx = conn.transaction()?;
        for id in &ids {
            delete_session_rows(&tx, self.fts, id)?;
        }
        tx.commit()?;
        Ok(report)
    }

    pub fn append_message(&self, session_id: &str, msg: &Message) -> Result<i64> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let id = insert_message_tx(&tx, self.fts, session_id, msg, &now)?;
        tx.commit()?;
        Ok(id)
    }

    /// Opens a turn: the first message and its journal marker commit together.
    /// `complete_turn` writes the metric, learning events and the completion
    /// marker in one transaction; a crash in between leaves a running marker
    /// that [`Self::recover_incomplete_turns`] rolls back on the next open.
    pub fn begin_turn(&self, session_id: &str, turn_id: &str, msg: &Message) -> Result<i64> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let id = insert_message_tx(&tx, self.fts, session_id, msg, &now)?;
        tx.execute(
            "INSERT INTO turn_journal (session_id,turn_id,first_message_id,started_at)
             VALUES (?1,?2,?3,?4)",
            params![session_id, turn_id, id, now],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn complete_turn(
        &self,
        session_id: &str,
        turn_id: &str,
        metric: Option<&TurnMetric>,
        events: &[(String, String, Option<String>)],
    ) -> Result<()> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        if let Some(metric) = metric {
            tx.execute(
                "INSERT INTO turn_metrics
                 (session_id,turn,prompt_tokens,completion_tokens,tool_calls,duration_ms,model,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    metric.session_id,
                    metric.turn as i64,
                    metric.prompt_tokens as i64,
                    metric.completion_tokens as i64,
                    metric.tool_calls as i64,
                    metric.duration_ms as i64,
                    metric.model,
                    metric.created_at
                ],
            )?;
        }
        for (kind, summary, detail) in events {
            tx.execute(
                "INSERT INTO learning_events (session_id,kind,summary,detail,created_at)
                 VALUES (?1,?2,?3,?4,?5)",
                params![session_id, kind, summary, detail, now],
            )?;
        }
        tx.execute(
            "UPDATE turn_journal SET completed_at=?3 WHERE session_id=?1 AND turn_id=?2",
            params![session_id, turn_id, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Rolls back turns that never completed. Only the newest open turn of a
    /// session has its messages removed; older stale markers are just closed,
    /// so a marker left behind by a recovered process cannot delete later work.
    pub fn recover_incomplete_turns(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let open: Vec<(i64, String, String, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT id,session_id,turn_id,first_message_id FROM turn_journal
                 WHERE completed_at IS NULL ORDER BY id",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut recovered = 0usize;
        for (journal_id, session_id, _turn_id, first_message_id) in open {
            let later: i64 = conn.query_row(
                "SELECT COUNT(*) FROM turn_journal WHERE session_id=?1 AND id>?2",
                params![session_id, journal_id],
                |row| row.get(0),
            )?;
            if later == 0 {
                conn.execute(
                    "DELETE FROM messages WHERE session_id=?1 AND id>=?2",
                    params![session_id, first_message_id],
                )?;
                conn.execute("DELETE FROM turn_journal WHERE id=?1", params![journal_id])?;
                recovered += 1;
            } else {
                conn.execute(
                    "UPDATE turn_journal SET completed_at=?2 WHERE id=?1",
                    params![journal_id, now_rfc3339()],
                )?;
            }
        }
        Ok(recovered)
    }

    pub fn message_count(&self, session_id: &str) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id=?1",
            params![session_id],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    pub fn count_user_turns(&self, session_id: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id=?1 AND role='user'",
            params![session_id],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    /// Loads the live window: a compaction summary (if any) plus every message
    /// after the compaction cutoff. The full transcript remains in the DB for
    /// `session_search`.
    pub fn load_active_history(&self, session_id: &str) -> Result<ActiveHistory> {
        let conn = self.conn.lock().unwrap();
        let (summary, cutoff): (Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT summary, compacted_through FROM sessions WHERE id=?1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((None, None));
        let mut stmt = conn.prepare(
            "SELECT role,content,tool_calls,tool_call_id,name,reasoning
             FROM messages WHERE session_id=?1 AND id > ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![session_id, cutoff.unwrap_or(0)], row_to_message)?;
        let messages = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ActiveHistory { summary, messages })
    }

    pub fn session_messages(&self, session_id: &str, limit: usize) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT role,content,tool_calls,tool_call_id,name,reasoning
             FROM messages WHERE session_id=?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![session_id, limit as i64], row_to_message)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every message in order, oldest first. Uses SQLite's "negative LIMIT
    /// means unlimited" behavior, so very long sessions export completely.
    pub fn session_messages_all(&self, session_id: &str) -> Result<Vec<Message>> {
        self.session_messages(session_id, usize::MAX)
    }

    pub fn session_tail_messages(&self, session_id: &str, limit: usize) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT role,content,tool_calls,tool_call_id,name,reasoning FROM (
                SELECT * FROM messages WHERE session_id=?1 ORDER BY id DESC LIMIT ?2
             ) ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id, limit as i64], row_to_message)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn commit_compaction(
        &self,
        session_id: &str,
        summary: &str,
        keep_last_n: usize,
    ) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id FROM messages WHERE session_id=?1 ORDER BY id")?;
        let ids = stmt
            .query_map(params![session_id], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ids.len() <= keep_last_n {
            return Ok(None);
        }
        let cutoff = ids[ids.len() - keep_last_n - 1];
        conn.execute(
            "UPDATE sessions SET summary=?2, compacted_through=?3, updated_at=?4 WHERE id=?1",
            params![session_id, summary, cutoff, now_rfc3339()],
        )?;
        Ok(Some(cutoff))
    }

    pub fn record_turn(&self, metric: &TurnMetric) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO turn_metrics
             (session_id,turn,prompt_tokens,completion_tokens,tool_calls,duration_ms,model,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                metric.session_id,
                metric.turn as i64,
                metric.prompt_tokens as i64,
                metric.completion_tokens as i64,
                metric.tool_calls as i64,
                metric.duration_ms as i64,
                metric.model,
                metric.created_at
            ],
        )?;
        Ok(())
    }

    pub fn usage_totals(&self, session_id: &str) -> Result<UsageTotals> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(prompt_tokens),0), COALESCE(SUM(completion_tokens),0),
                    COALESCE(SUM(tool_calls),0)
             FROM turn_metrics WHERE session_id=?1",
            params![session_id],
            |row| {
                Ok(UsageTotals {
                    turns: row.get::<_, i64>(0)? as u64,
                    prompt_tokens: row.get::<_, i64>(1)? as u64,
                    completion_tokens: row.get::<_, i64>(2)? as u64,
                    tool_calls: row.get::<_, i64>(3)? as u64,
                })
            },
        )
        .context("loading usage")
    }

    pub fn learning_state(&self, session_id: &str) -> Result<LearningState> {
        let conn = self.conn.lock().unwrap();
        let state = conn
            .query_row(
                "SELECT last_review_turn, reviews FROM learning_state WHERE session_id=?1",
                params![session_id],
                |row| {
                    Ok(LearningState {
                        last_review_turn: row.get::<_, i64>(0)? as usize,
                        reviews: row.get::<_, i64>(1)? as usize,
                    })
                },
            )
            .optional()?;
        Ok(state.unwrap_or_default())
    }

    pub fn set_learning_state(&self, session_id: &str, state: &LearningState) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO learning_state (session_id,last_review_turn,reviews) VALUES (?1,?2,?3)
             ON CONFLICT(session_id) DO UPDATE SET last_review_turn=excluded.last_review_turn,
             reviews=excluded.reviews",
            params![
                session_id,
                state.last_review_turn as i64,
                state.reviews as i64
            ],
        )?;
        Ok(())
    }

    pub fn record_learning_event(
        &self,
        session_id: Option<&str>,
        kind: &str,
        summary: &str,
        detail: Option<&str>,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO learning_events (session_id,kind,summary,detail,created_at)
             VALUES (?1,?2,?3,?4,?5)",
            params![session_id, kind, summary, detail, now_rfc3339()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn learning_events(
        &self,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<LearningEvent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = if session_id.is_some() {
            conn.prepare(
                "SELECT id,session_id,kind,summary,detail,created_at FROM learning_events
                 WHERE session_id=?1 ORDER BY id DESC LIMIT ?2",
            )?
        } else {
            conn.prepare(
                "SELECT id,session_id,kind,summary,detail,created_at FROM learning_events
                 ORDER BY id DESC LIMIT ?1",
            )?
        };
        let map = |row: &rusqlite::Row<'_>| -> rusqlite::Result<LearningEvent> {
            Ok(LearningEvent {
                id: row.get(0)?,
                session_id: row.get(1)?,
                kind: row.get(2)?,
                summary: row.get(3)?,
                detail: row.get(4)?,
                created_at: row.get(5)?,
            })
        };
        let rows = if let Some(session_id) = session_id {
            stmt.query_map(params![session_id, limit as i64], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map(params![limit as i64], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    pub fn insights(&self) -> Result<Insights> {
        self.insights_since(None)
    }

    /// Aggregates, optionally restricted to the last `days` days
    /// (`None`/`0` = all time). Cutoff compares RFC3339 strings
    /// lexicographically, which matches their chronological order.
    pub fn insights_since(&self, days: Option<u32>) -> Result<Insights> {
        let cutoff = match days {
            Some(days) if days > 0 => (Utc::now() - chrono::Duration::days(days as i64))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            _ => String::new(),
        };
        let conn = self.conn.lock().unwrap();
        let scalar_since = |sql: &str| -> Result<i64> {
            Ok(conn.query_row(sql, params![cutoff], |row| row.get(0))?)
        };
        let sessions = scalar_since(
            "SELECT COUNT(*) FROM sessions WHERE platform NOT IN ('review') AND created_at >= ?1",
        )? as u64;
        let messages = scalar_since("SELECT COUNT(*) FROM messages WHERE created_at >= ?1")? as u64;
        let (turns, prompt, completion, tools): (i64, i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(prompt_tokens),0), COALESCE(SUM(completion_tokens),0),
                    COALESCE(SUM(tool_calls),0) FROM turn_metrics WHERE created_at >= ?1",
            params![cutoff],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        // Aggregate in SQLite instead of parsing every review detail in Rust.
        // json_extract is part of bundled SQLite; a NULL entry sums as 0.
        let (review_prompt_tokens, review_completion_tokens): (i64, i64) = conn.query_row(
            "SELECT COALESCE(SUM(json_extract(detail,'$.prompt_tokens')),0),
                    COALESCE(SUM(json_extract(detail,'$.completion_tokens')),0)
             FROM learning_events WHERE kind='review' AND detail IS NOT NULL AND created_at >= ?1",
            params![cutoff],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let review_prompt_tokens = review_prompt_tokens.max(0) as u64;
        let review_completion_tokens = review_completion_tokens.max(0) as u64;
        Ok(Insights {
            sessions,
            messages,
            turns: turns as u64,
            prompt_tokens: prompt as u64,
            completion_tokens: completion as u64,
            tool_calls: tools as u64,
            reviews: scalar_since(
                "SELECT COUNT(*) FROM learning_events WHERE kind='review' AND created_at >= ?1",
            )? as u64,
            facts_saved: scalar_since(
                "SELECT COUNT(*) FROM learning_events WHERE kind LIKE 'memory_%' AND created_at >= ?1",
            )? as u64,
            skills_created: scalar_since(
                "SELECT COUNT(*) FROM learning_events WHERE kind='skill_create' AND created_at >= ?1",
            )? as u64,
            skills_patched: scalar_since(
                "SELECT COUNT(*) FROM learning_events WHERE kind IN ('skill_patch','skill_update') AND created_at >= ?1",
            )? as u64,
            skill_uses: scalar_since(
                "SELECT COALESCE(SUM(uses),0) FROM skill_usage WHERE last_used >= ?1",
            )? as u64,
            review_prompt_tokens,
            review_completion_tokens,
        })
    }

    /// Deletes the most recent user exchange (the last user message and
    /// everything after it) plus its turn metric. Returns messages removed.
    pub fn delete_last_exchange(&self, session_id: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let cut: Option<i64> = conn
            .query_row(
                "SELECT id FROM messages WHERE session_id=?1 AND role='user' ORDER BY id DESC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(cut) = cut else {
            return Ok(0);
        };
        let _ = conn.execute(
            "DELETE FROM messages_plain_search WHERE session_id=?1 AND message_id>=?2",
            params![session_id, cut],
        );
        let removed = conn.execute(
            "DELETE FROM messages WHERE session_id=?1 AND id>=?2",
            params![session_id, cut],
        )?;
        let _ = conn.execute(
            "DELETE FROM turn_metrics WHERE id = (SELECT id FROM turn_metrics WHERE session_id=?1 ORDER BY id DESC LIMIT 1)",
            params![session_id],
        );
        Ok(removed)
    }

    pub fn bump_skill_view(&self, name: &str) -> Result<()> {
        let now = now_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO skill_usage (name,uses,last_used,created_at) VALUES (?1,1,?2,?2)
             ON CONFLICT(name) DO UPDATE SET uses=uses+1,last_used=excluded.last_used",
            params![name, now],
        )?;
        Ok(())
    }

    pub fn record_skill_outcome(&self, name: &str, success: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let sql = if success {
            "INSERT INTO skill_usage (name,successes,last_used,created_at) VALUES (?1,1,?2,?2)
             ON CONFLICT(name) DO UPDATE SET successes=successes+1"
        } else {
            "INSERT INTO skill_usage (name,failures,last_used,created_at) VALUES (?1,1,?2,?2)
             ON CONFLICT(name) DO UPDATE SET failures=failures+1"
        };
        conn.execute(sql, params![name, now_rfc3339()])?;
        Ok(())
    }

    pub fn skill_stat(&self, name: &str) -> Result<Option<SkillStat>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT name,uses,successes,failures,last_used,created_at FROM skill_usage WHERE name=?1",
            params![name],
            row_to_skill_stat,
        )
        .optional()
        .context("loading skill stat")
    }

    pub fn all_skill_stats(&self) -> Result<Vec<SkillStat>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name,uses,successes,failures,last_used,created_at FROM skill_usage ORDER BY name",
        )?;
        let rows = stmt.query_map([], row_to_skill_stat)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn set_todos(&self, session_id: &str, todos: &[TodoItem]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM todos WHERE session_id=?1", params![session_id])?;
        for (idx, todo) in todos.iter().enumerate() {
            tx.execute(
                "INSERT INTO todos (session_id,todo_id,content,status,position) VALUES (?1,?2,?3,?4,?5)",
                params![session_id, todo.id, todo.content, todo.status, idx as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn todos(&self, session_id: &str) -> Result<Vec<TodoItem>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT todo_id,content,status FROM todos WHERE session_id=?1 ORDER BY position",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(TodoItem {
                id: row.get(0)?,
                content: row.get(1)?,
                status: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        if self.fts {
            let fts_query = build_fts_query(query);
            if !fts_query.is_empty() {
                let mut stmt = conn.prepare(
                    "SELECT messages_fts.session_id, s.title, m.role,
                            snippet(messages_fts,0,'[',']','…',16), messages_fts.message_id, s.updated_at
                     FROM messages_fts
                     JOIN messages m ON m.id = messages_fts.message_id
                     JOIN sessions s ON s.id = messages_fts.session_id
                     WHERE messages_fts MATCH ?1 AND s.platform NOT IN ('review')
                     ORDER BY bm25(messages_fts) LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![fts_query, limit as i64], |row| {
                    Ok(SearchHit {
                        session_id: row.get(0)?,
                        title: row.get(1)?,
                        role: row.get(2)?,
                        snippet: row.get(3)?,
                        message_id: row.get(4)?,
                        updated_at: row.get(5)?,
                    })
                });
                if let Ok(rows) = rows {
                    let hits = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                    if !hits.is_empty() {
                        return Ok(hits);
                    }
                }
            }
        }
        // Fallback: substring search, also used when FTS5 is unavailable or the
        // query is entirely punctuation.
        let like = format!("%{}%", query);
        let mut stmt = conn.prepare(
            "SELECT m.session_id, s.title, m.role, m.content, m.id, s.updated_at
             FROM messages m JOIN sessions s ON s.id=m.session_id
             WHERE m.content LIKE ?1 AND s.platform NOT IN ('review')
             ORDER BY m.id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![like, limit as i64], |row| {
            let content: String = row.get(3)?;
            Ok(SearchHit {
                session_id: row.get(0)?,
                title: row.get(1)?,
                role: row.get(2)?,
                snippet: make_snippet(&content, query),
                message_id: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn build_fts_query(query: &str) -> String {
    let mut terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| !t.is_empty())
        .take(12)
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect();
    terms.dedup();
    terms.join(" OR ")
}

fn make_snippet(content: &str, query: &str) -> String {
    let lower = content.to_lowercase();
    let needle = query.to_lowercase();
    // Lowercasing can change byte length for some Unicode characters, so only
    // trust an offset that is also a valid boundary in the original string.
    let start = lower
        .find(&needle)
        .filter(|idx| content.is_char_boundary(*idx))
        .unwrap_or(0);
    let char_start = content[..start.min(content.len())]
        .chars()
        .count()
        .saturating_sub(80);
    let snippet: String = content.chars().skip(char_start).take(320).collect();
    format!("…{}…", snippet.trim())
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        title: row.get(1)?,
        created_at: row.get(2)?,
        updated_at: row.get(3)?,
        parent_id: row.get(4)?,
        model: row.get(5)?,
        provider: row.get(6)?,
        cwd: row.get(7)?,
        platform: row.get(8)?,
        summary: row.get(9)?,
        compacted_through: row.get(10)?,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    let role: String = row.get(0)?;
    let role = match role.as_str() {
        "system" => Role::System,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::User,
    };
    let tool_calls: Option<String> = row.get(2)?;
    let tool_calls: Option<Vec<ToolCall>> = tool_calls
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    Ok(Message {
        role,
        content: row.get(1)?,
        tool_calls,
        tool_call_id: row.get(3)?,
        name: row.get(4)?,
        reasoning: row.get(5)?,
    })
}

fn row_to_skill_stat(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillStat> {
    Ok(SkillStat {
        name: row.get(0)?,
        uses: row.get::<_, i64>(1)? as u64,
        successes: row.get::<_, i64>(2)? as u64,
        failures: row.get::<_, i64>(3)? as u64,
        last_used: row.get(4)?,
        created_at: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> SessionStore {
        SessionStore::open_in_memory().unwrap()
    }

    #[test]
    fn messages_roundtrip_and_search() {
        let store = store();
        let session = store
            .create_session("Test", "model", "provider", Path::new("/tmp"), "cli", None)
            .unwrap();
        store
            .append_message(
                &session.id,
                &Message::user("The staging server uses port 2222"),
            )
            .unwrap();
        store
            .append_message(&session.id, &Message::assistant("Noted."))
            .unwrap();
        let hits = store.search("staging server", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.contains("staging"));
        let history = store.load_active_history(&session.id).unwrap();
        assert_eq!(history.messages.len(), 2);
    }

    #[test]
    fn compaction_keeps_tail_and_summary() {
        let store = store();
        let session = store
            .create_session("Test", "model", "provider", Path::new("/tmp"), "cli", None)
            .unwrap();
        for i in 0..10 {
            store
                .append_message(&session.id, &Message::user(format!("message {i}")))
                .unwrap();
        }
        let cutoff = store
            .commit_compaction(&session.id, "earlier stuff", 3)
            .unwrap();
        assert!(cutoff.is_some());
        let history = store.load_active_history(&session.id).unwrap();
        assert_eq!(history.messages.len(), 3);
        assert_eq!(history.summary.as_deref(), Some("earlier stuff"));
    }

    #[test]
    fn skill_stats_rank_reliability() {
        let store = store();
        for _ in 0..2 {
            store.bump_skill_view("alpha").unwrap();
        }
        store.record_skill_outcome("alpha", true).unwrap();
        store.record_skill_outcome("alpha", false).unwrap();
        let stat = store.skill_stat("alpha").unwrap().unwrap();
        assert_eq!(stat.uses, 2);
        assert_eq!(stat.successes, 1);
        assert_eq!(stat.failures, 1);
        assert!(stat.score() >= 0.35, "decayed score: {}", stat.score());
        assert!(
            stat.score() < 0.5,
            "one failure must decay below the fresh baseline"
        );
    }

    #[test]
    fn todos_are_session_scoped() {
        let store = store();
        let session = store
            .create_session("Test", "model", "provider", Path::new("/tmp"), "cli", None)
            .unwrap();
        store
            .set_todos(
                &session.id,
                &[TodoItem {
                    id: "1".into(),
                    content: "do it".into(),
                    status: "pending".into(),
                }],
            )
            .unwrap();
        assert_eq!(store.todos(&session.id).unwrap().len(), 1);
    }

    #[test]
    fn usage_and_insights() {
        let store = store();
        let session = store
            .create_session("Test", "model", "provider", Path::new("/tmp"), "cli", None)
            .unwrap();
        store
            .record_turn(&TurnMetric {
                session_id: session.id.clone(),
                turn: 1,
                prompt_tokens: 100,
                completion_tokens: 50,
                tool_calls: 2,
                duration_ms: 10,
                model: "model".into(),
                created_at: now_rfc3339(),
            })
            .unwrap();
        let usage = store.usage_totals(&session.id).unwrap();
        assert_eq!(usage.turns, 1);
        assert_eq!(usage.prompt_tokens, 100);
        let insights = store.insights().unwrap();
        assert_eq!(insights.tool_calls, 2);
    }

    #[test]
    fn insights_sum_review_tokens_from_events() {
        let store = store();
        store
            .record_learning_event(
                None,
                "review",
                "review — 1 change(s)",
                Some(r#"{"prompt_tokens":10,"completion_tokens":4}"#),
            )
            .unwrap();
        store
            .record_learning_event(None, "review_error", "failed", None)
            .unwrap();
        let insights = store.insights().unwrap();
        assert_eq!(insights.reviews, 1);
        assert_eq!(insights.review_prompt_tokens, 10);
        assert_eq!(insights.review_completion_tokens, 4);
    }

    #[test]
    fn fork_copies_a_message_prefix_into_a_child_session() {
        let store = store();
        let parent = store
            .create_session(
                "Parent",
                "model",
                "provider",
                Path::new("/tmp"),
                "cli",
                None,
            )
            .unwrap();
        for text in ["one", "two", "three"] {
            store
                .append_message(&parent.id, &Message::user(text))
                .unwrap();
        }
        let child = store.fork_session(&parent.id, Some(2), None).unwrap();
        assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(child.platform, "fork");
        assert_eq!(child.title, "Fork of Parent");
        let copied = store.session_messages_all(&child.id).unwrap();
        assert_eq!(copied.len(), 2);
        assert_eq!(copied[0].content, "one");
        assert_eq!(copied[1].content, "two");
        assert_eq!(store.session_messages_all(&parent.id).unwrap().len(), 3);

        let whole = store
            .fork_session(&parent.id, None, Some("Alt model"))
            .unwrap();
        assert_eq!(whole.title, "Alt model");
        assert_eq!(store.session_messages_all(&whole.id).unwrap().len(), 3);
        assert!(store.fork_session(&parent.id, Some(0), None).is_err());
    }

    #[test]
    fn gc_prunes_sessions_but_keeps_the_newest() {
        let store = SessionStore::open_in_memory().unwrap();
        let cwd = Path::new("/tmp");
        for title in ["a", "b", "c"] {
            let session = store
                .create_session(title, "m", "p", cwd, "cli", None)
                .unwrap();
            store
                .append_message(&session.id, &Message::user("hi"))
                .unwrap();
        }
        let dry = store.gc(0, 1, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.sessions, 2);
        assert_eq!(dry.messages, 2);
        assert_eq!(store.list_sessions(10, true).unwrap().len(), 3);

        let report = store.gc(0, 1, false).unwrap();
        assert_eq!(report.sessions, 2);
        let remaining = store.list_sessions(10, true).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(store.message_count(&remaining[0].id).unwrap(), 1);
    }

    #[test]
    fn recovery_removes_an_interrupted_turn() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        let session_id = {
            let store = SessionStore::open(&path).unwrap();
            let session = store
                .create_session("Crash", "m", "p", Path::new("/tmp"), "cli", None)
                .unwrap();
            store
                .begin_turn(&session.id, "turn_1", &Message::user("half a turn"))
                .unwrap();
            store
                .append_message(&session.id, &Message::assistant("partial answer"))
                .unwrap();
            // No complete_turn: this is the crash point.
            session.id
        };

        let store = SessionStore::open(&path).unwrap();
        assert_eq!(store.session_messages(&session_id, 10).unwrap().len(), 0);
        assert_eq!(store.count_user_turns(&session_id).unwrap(), 0);
    }

    #[test]
    fn complete_turn_writes_metric_events_and_marker_together() {
        let store = store();
        let session = store
            .create_session("Turn", "m", "p", Path::new("/tmp"), "cli", None)
            .unwrap();
        store
            .begin_turn(&session.id, "turn_1", &Message::user("do the thing"))
            .unwrap();
        store
            .append_message(&session.id, &Message::assistant("done"))
            .unwrap();
        store
            .complete_turn(
                &session.id,
                "turn_1",
                Some(&TurnMetric {
                    session_id: session.id.clone(),
                    turn: 1,
                    prompt_tokens: 30,
                    completion_tokens: 7,
                    tool_calls: 2,
                    duration_ms: 120,
                    model: "m".into(),
                    created_at: now_rfc3339(),
                }),
                &[("note".into(), "saved one fact".into(), None)],
            )
            .unwrap();

        let totals = store.usage_totals(&session.id).unwrap();
        assert_eq!(totals.turns, 1);
        assert_eq!(totals.prompt_tokens, 30);
        assert_eq!(
            store.learning_events(10, Some(&session.id)).unwrap().len(),
            1
        );
        // A completed turn has nothing to recover and keeps its messages.
        assert_eq!(store.recover_incomplete_turns().unwrap(), 0);
        assert_eq!(store.session_messages(&session.id, 10).unwrap().len(), 2);
    }

    #[test]
    fn stale_open_marker_does_not_delete_later_turns() {
        let store = store();
        let session = store
            .create_session("Stale", "m", "p", Path::new("/tmp"), "cli", None)
            .unwrap();
        store
            .begin_turn(&session.id, "turn_1", &Message::user("first"))
            .unwrap();
        // A newer turn exists, so turn_1 is stale rather than the crash point.
        store
            .begin_turn(&session.id, "turn_2", &Message::user("second"))
            .unwrap();
        store
            .complete_turn(&session.id, "turn_2", None, &[])
            .unwrap();
        assert_eq!(store.recover_incomplete_turns().unwrap(), 0);
        let messages = store.session_messages(&session.id, 10).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "first");
        assert_eq!(messages[1].content, "second");
    }
}
