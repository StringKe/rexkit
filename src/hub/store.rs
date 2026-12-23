use crate::hub::discovery::{ConversationState, ConversationSummary};
use crate::hub::sessions::UserIntervention;
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubEvent {
    #[serde(default)]
    pub id: i64,
    pub timestamp: String,
    pub event_type: String,
    pub session_id: Option<String>,
    pub block_id: Option<String>,
    pub label: Option<String>,
    pub old_state: Option<String>,
    pub new_state: Option<String>,
    pub payload: Value,
}

pub struct HubStore {
    conn: Connection,
}

impl HubStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create hub db dir: {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open hub sqlite db: {}", path.display()))?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    fn init_schema(&self) -> Result<()> {
        self.conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS conversations (
                block_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                session_label TEXT NOT NULL,
                window_id TEXT NOT NULL,
                window_label TEXT NOT NULL,
                label TEXT NOT NULL,
                engine TEXT NOT NULL,
                state TEXT NOT NULL,
                state_reason TEXT NOT NULL,
                cwd TEXT,
                session_file TEXT,
                summary_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp TEXT NOT NULL,
                event_type TEXT NOT NULL,
                session_id TEXT,
                block_id TEXT,
                label TEXT,
                old_state TEXT,
                new_state TEXT,
                payload_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp);
            CREATE INDEX IF NOT EXISTS idx_events_block ON events(block_id);

            CREATE TABLE IF NOT EXISTS intervention_cursors (
                consumer TEXT PRIMARY KEY,
                last_timestamp TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS seen_interventions (
                consumer TEXT NOT NULL,
                intervention_id TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                PRIMARY KEY (consumer, intervention_id)
            );

            -- Phase 1: Orca-grade orchestration tables
            CREATE TABLE IF NOT EXISTS orch_runs (
                id TEXT PRIMARY KEY,
                objective TEXT NOT NULL,
                status TEXT NOT NULL,
                coordinator_block_id TEXT,
                coordinator_session_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS orch_tasks (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL,
                title TEXT NOT NULL,
                spec TEXT NOT NULL,
                status TEXT NOT NULL,
                depends_on_json TEXT NOT NULL DEFAULT '[]',
                note TEXT,
                result_json TEXT,
                active_dispatch_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_orch_tasks_run ON orch_tasks(run_id);

            CREATE TABLE IF NOT EXISTS orch_dispatches (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                agent TEXT NOT NULL,
                model TEXT,
                label TEXT NOT NULL,
                session_id TEXT,
                block_id TEXT,
                worktree_path TEXT,
                branch TEXT,
                status TEXT NOT NULL,
                preamble TEXT NOT NULL,
                outcome TEXT,
                result_body TEXT,
                files_modified_json TEXT NOT NULL DEFAULT '[]',
                archive_output TEXT,
                created_at TEXT NOT NULL,
                finished_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_orch_dispatches_task ON orch_dispatches(task_id);
            CREATE INDEX IF NOT EXISTS idx_orch_dispatches_run ON orch_dispatches(run_id);

            CREATE TABLE IF NOT EXISTS orch_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id TEXT,
                msg_type TEXT NOT NULL,
                from_addr TEXT NOT NULL,
                to_addr TEXT NOT NULL,
                subject TEXT NOT NULL,
                body TEXT NOT NULL,
                task_id TEXT,
                dispatch_id TEXT,
                created_at TEXT NOT NULL,
                acked_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_orch_messages_to ON orch_messages(to_addr, acked_at);
            CREATE INDEX IF NOT EXISTS idx_orch_messages_run ON orch_messages(run_id, acked_at);

            CREATE TABLE IF NOT EXISTS orch_gates (
                id TEXT PRIMARY KEY,
                run_id TEXT,
                task_id TEXT,
                dispatch_id TEXT,
                question TEXT NOT NULL,
                options_json TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL,
                resolution TEXT,
                resolved_by TEXT,
                created_at TEXT NOT NULL,
                resolved_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_orch_gates_run ON orch_gates(run_id, status);
            CREATE INDEX IF NOT EXISTS idx_orch_gates_task ON orch_gates(task_id, status);

            -- Phase 2: Worktree checkpoints
            CREATE TABLE IF NOT EXISTS worktree_checkpoints (
                worktree_path TEXT PRIMARY KEY,
                comment TEXT NOT NULL,
                card_status TEXT NOT NULL,
                updated_by TEXT,
                updated_at TEXT NOT NULL
            );

            -- Phase 2: Cross-engine session history + FTS5 index
            CREATE TABLE IF NOT EXISTS session_history (
                session_id TEXT PRIMARY KEY,
                engine TEXT NOT NULL,
                file_path TEXT NOT NULL UNIQUE,
                file_mtime INTEGER NOT NULL,
                file_size INTEGER NOT NULL,
                cwd TEXT,
                branch TEXT,
                model TEXT,
                first_prompt TEXT NOT NULL,
                body_text TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL,
                resume_command TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_session_history_updated ON session_history(updated_at DESC);

            CREATE VIRTUAL TABLE IF NOT EXISTS session_history_fts USING fts5(
                session_id UNINDEXED,
                engine,
                cwd,
                branch,
                first_prompt,
                body_text,
                tokenize='unicode61'
            );

            -- Phase 3: AI Diff line-level annotations
            CREATE TABLE IF NOT EXISTS diff_annotations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo_root TEXT NOT NULL,
                file_path TEXT NOT NULL,
                start_line INTEGER NOT NULL,
                end_line INTEGER NOT NULL,
                comment TEXT NOT NULL,
                resolved INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_diff_annotations_repo ON diff_annotations(repo_root, resolved);

            -- Approval audit logs & fingerprint wake deduplication
            CREATE TABLE IF NOT EXISTS approval_audit_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                block_id TEXT NOT NULL,
                label TEXT NOT NULL,
                engine TEXT NOT NULL,
                command TEXT NOT NULL,
                reason TEXT,
                safety_level TEXT NOT NULL,
                decision TEXT NOT NULL,
                actor TEXT NOT NULL,
                note TEXT,
                fingerprint TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_approval_audit_created ON approval_audit_logs(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_approval_audit_fp ON approval_audit_logs(block_id, fingerprint);

            CREATE TABLE IF NOT EXISTS approval_notified_fingerprints (
                block_id TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                notified_at TEXT NOT NULL,
                PRIMARY KEY (block_id, fingerprint)
            );
            ",
        )?;
        self.migrate_schema()?;
        Ok(())
    }

    fn migrate_schema(&self) -> Result<()> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(orch_runs)")?;
        let cols: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .collect();
        if !cols.contains("coordinator_block_id") {
            self.conn.execute(
                "ALTER TABLE orch_runs ADD COLUMN coordinator_block_id TEXT",
                [],
            )?;
        }
        if !cols.contains("coordinator_session_id") {
            self.conn.execute(
                "ALTER TABLE orch_runs ADD COLUMN coordinator_session_id TEXT",
                [],
            )?;
        }
        Ok(())
    }

    /// Upsert current conversation snapshots, returning any newly detected state transitions.
    /// When `prune_missing` is true (full global refresh), removes stale rows not in `items`.
    pub fn upsert_conversations(
        &mut self,
        items: &[ConversationSummary],
        prune_missing: bool,
    ) -> Result<Vec<HubEvent>> {
        let now = Utc::now().to_rfc3339();
        let prev_states: HashMap<String, String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT block_id, state FROM conversations")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut map = HashMap::new();
            for row in rows {
                let (k, v) = row?;
                map.insert(k, v);
            }
            map
        };

        let tx = self.conn.transaction()?;
        let mut transitions = Vec::new();
        let mut live_ids: HashSet<&str> = HashSet::with_capacity(items.len());

        for item in items {
            live_ids.insert(&item.block_id);
            let new_state_str = item.state.as_str().to_string();
            let old_state = prev_states.get(&item.block_id).cloned();

            let summary_json = serde_json::to_string(item)?;
            tx.execute(
                "INSERT INTO conversations (
                    block_id, session_id, session_label, window_id, window_label,
                    label, engine, state, state_reason, cwd, session_file,
                    summary_json, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                ON CONFLICT(block_id) DO UPDATE SET
                    session_id = excluded.session_id,
                    session_label = excluded.session_label,
                    window_id = excluded.window_id,
                    window_label = excluded.window_label,
                    label = excluded.label,
                    engine = excluded.engine,
                    state = excluded.state,
                    state_reason = excluded.state_reason,
                    cwd = excluded.cwd,
                    session_file = excluded.session_file,
                    summary_json = excluded.summary_json,
                    updated_at = excluded.updated_at",
                params![
                    item.block_id,
                    item.session_id,
                    item.session_label,
                    item.window_id,
                    item.window_label,
                    item.label,
                    item.engine.as_str(),
                    new_state_str,
                    item.state_reason,
                    item.cwd,
                    item.session_file,
                    summary_json,
                    now,
                ],
            )?;

            let changed = match &old_state {
                Some(prev) => prev != &new_state_str,
                None => matches!(
                    item.state,
                    ConversationState::AwaitingApproval | ConversationState::Error
                ),
            };
            if changed {
                let payload = serde_json::json!({
                    "engine": item.engine.as_str(),
                    "reason": item.state_reason,
                    "cwd": item.cwd,
                });
                let payload_json = serde_json::to_string(&payload)?;
                tx.execute(
                    "INSERT INTO events (
                        timestamp, event_type, session_id, block_id, label,
                        old_state, new_state, payload_json
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        now,
                        "state_changed",
                        item.session_id,
                        item.block_id,
                        item.label,
                        old_state,
                        new_state_str,
                        payload_json,
                    ],
                )?;
                let id = tx.last_insert_rowid();
                transitions.push(HubEvent {
                    id,
                    timestamp: now.clone(),
                    event_type: "state_changed".to_string(),
                    session_id: Some(item.session_id.clone()),
                    block_id: Some(item.block_id.clone()),
                    label: Some(item.label.clone()),
                    old_state,
                    new_state: Some(new_state_str),
                    payload,
                });
            }
        }

        if prune_missing {
            for existing_id in prev_states.keys() {
                if !live_ids.contains(existing_id.as_str()) {
                    tx.execute(
                        "DELETE FROM conversations WHERE block_id = ?1",
                        params![existing_id],
                    )?;
                }
            }
        }

        tx.commit()?;
        Ok(transitions)
    }

    pub fn list_cached_conversations(&self) -> Result<Vec<ConversationSummary>> {
        let mut stmt = self
            .conn
            .prepare("SELECT summary_json FROM conversations ORDER BY label ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let json_str = row?;
            if let Ok(item) = serde_json::from_str::<ConversationSummary>(&json_str) {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub fn record_event(&self, event: &HubEvent) -> Result<i64> {
        let payload_json = serde_json::to_string(&event.payload)?;
        self.conn.execute(
            "INSERT INTO events (
                timestamp, event_type, session_id, block_id, label,
                old_state, new_state, payload_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                event.timestamp,
                event.event_type,
                event.session_id,
                event.block_id,
                event.label,
                event.old_state,
                event.new_state,
                payload_json,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn recent_events(&self, limit: usize, since_id: Option<i64>) -> Result<Vec<HubEvent>> {
        let limit_i64 = limit.min(500) as i64;
        let mut out = Vec::new();
        if let Some(sid) = since_id {
            let mut stmt = self.conn.prepare(
                "SELECT id, timestamp, event_type, session_id, block_id, label, old_state, new_state, payload_json
                 FROM events WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![sid, limit_i64], parse_event_row)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, timestamp, event_type, session_id, block_id, label, old_state, new_state, payload_json
                 FROM events ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit_i64], parse_event_row)?;
            for row in rows {
                out.push(row?);
            }
            out.reverse();
        }
        Ok(out)
    }

    pub fn get_cursor(&self, consumer: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT last_timestamp FROM intervention_cursors WHERE consumer = ?1",
                params![consumer],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn set_cursor(&self, consumer: &str, timestamp: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO intervention_cursors (consumer, last_timestamp, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(consumer) DO UPDATE SET
                 last_timestamp = excluded.last_timestamp,
                 updated_at = excluded.updated_at",
            params![consumer, timestamp, now],
        )?;
        Ok(())
    }

    /// Filter user interventions for an independent `consumer` cursor, deduplicating already-seen
    /// intervention IDs and optionally advancing the consumer's cursor atomically.
    pub fn consume_interventions(
        &mut self,
        consumer: &str,
        since_override: Option<&str>,
        mut items: Vec<UserIntervention>,
        advance: bool,
    ) -> Result<(String, Option<String>, Vec<UserIntervention>)> {
        let stored_cursor = self.get_cursor(consumer)?;
        let effective_since = match since_override {
            Some(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => stored_cursor
                .clone()
                .unwrap_or_else(|| (Utc::now() - Duration::hours(2)).to_rfc3339()),
        };

        let seen: HashSet<String> = if since_override.is_some() {
            HashSet::new()
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT intervention_id FROM seen_interventions WHERE consumer = ?1")?;
            let rows = stmt.query_map(params![consumer], |row| row.get::<_, String>(0))?;
            let mut set = HashSet::new();
            for row in rows {
                set.insert(row?);
            }
            set
        };

        items.retain(|item| {
            item.timestamp.as_str() >= effective_since.as_str() && !seen.contains(&item.id)
        });
        items.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));

        let new_cursor = if advance {
            let now = Utc::now().to_rfc3339();
            let max_ts = items
                .iter()
                .map(|i| i.timestamp.as_str())
                .max()
                .unwrap_or(now.as_str());
            let cursor_val = if max_ts > now.as_str() {
                max_ts.to_string()
            } else {
                now.clone()
            };

            let tx = self.conn.transaction()?;
            tx.execute(
                "INSERT INTO intervention_cursors (consumer, last_timestamp, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(consumer) DO UPDATE SET
                     last_timestamp = excluded.last_timestamp,
                     updated_at = excluded.updated_at",
                params![consumer, cursor_val, now],
            )?;
            for item in &items {
                tx.execute(
                    "INSERT OR IGNORE INTO seen_interventions (consumer, intervention_id, timestamp)
                     VALUES (?1, ?2, ?3)",
                    params![consumer, item.id, item.timestamp],
                )?;
            }
            // Keep seen_interventions table tidy (drop entries older than 7 days)
            let cutoff = (Utc::now() - Duration::days(7)).to_rfc3339();
            tx.execute(
                "DELETE FROM seen_interventions WHERE timestamp < ?1",
                params![cutoff],
            )?;
            tx.commit()?;
            Some(cursor_val)
        } else {
            None
        };

        Ok((effective_since, new_cursor, items))
    }
}

fn parse_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HubEvent> {
    let payload_str: String = row.get(8)?;
    let payload = serde_json::from_str(&payload_str).unwrap_or(Value::Null);
    Ok(HubEvent {
        id: row.get(0)?,
        timestamp: row.get(1)?,
        event_type: row.get(2)?,
        session_id: row.get(3)?,
        block_id: row.get(4)?,
        label: row.get(5)?,
        old_state: row.get(6)?,
        new_state: row.get(7)?,
        payload,
    })
}
