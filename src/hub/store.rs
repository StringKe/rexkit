use crate::hub::discovery::{ConversationState, ConversationSummary};
use crate::hub::scope::Scope;
use crate::hub::sessions::{EngineLogRoots, SourceSnapshot, UserIntervention, scan_interventions};
use crate::hub::{InterventionsRequest, InterventionsResponse};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostCapabilityRecord {
    pub host: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
    pub updated_at: String,
}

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

struct SourceBatch {
    key: String,
    previous: Option<String>,
    snapshot: Option<SourceSnapshot>,
    items: Vec<UserIntervention>,
}

fn source_snapshot(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT snapshot FROM intervention_sources WHERE source = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?)
}

impl HubStore {
    pub(crate) fn read_only(path: &Path) -> Result<Self> {
        use rusqlite::OpenFlags;
        let path = path.canonicalize().context("未找到已有的 Hub 数据库")?;
        let sidecar = |suffix: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            std::path::PathBuf::from(name)
        };
        let wal = sidecar("-wal");
        let shm = sidecar("-shm");
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
        let conn = if wal.try_exists()? {
            ensure!(
                shm.try_exists()?,
                "Hub 数据库 WAL 缺少共享内存文件，无法无写入地读取"
            );
            Connection::open_with_flags(&path, flags)?
        } else {
            ensure!(
                !shm.try_exists()? && !sidecar("-journal").try_exists()?,
                "Hub 数据库正在切换日志，请重试"
            );
            let before = path.metadata()?.modified()?;
            let mut uri = url::Url::from_file_path(&path)
                .map_err(|_| anyhow::anyhow!("Hub 数据库路径无效"))?;
            uri.set_query(Some("mode=ro&immutable=1"));
            let conn =
                Connection::open_with_flags(uri.as_str(), flags | OpenFlags::SQLITE_OPEN_URI)?;
            conn.query_row("PRAGMA schema_version", [], |_| Ok(()))?;
            ensure!(
                !wal.try_exists()?
                    && !shm.try_exists()?
                    && before == path.metadata()?.modified()?,
                "只读打开时 Hub 数据库发生变化，请重试"
            );
            conn
        };
        Ok(Self { conn })
    }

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
                host TEXT NOT NULL DEFAULT 'local',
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

            CREATE TABLE IF NOT EXISTS host_capabilities (
                host TEXT PRIMARY KEY,
                capabilities_json TEXT NOT NULL DEFAULT '[]',
                notes TEXT,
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

            CREATE TABLE IF NOT EXISTS intervention_sources (
                source TEXT PRIMARY KEY,
                snapshot TEXT NOT NULL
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
                host TEXT NOT NULL DEFAULT 'local',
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

    fn ensure_column(&self, table: &str, column: &str, col_def: &str) -> Result<()> {
        let table_exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if !table_exists {
            return Ok(());
        }
        let pragma = format!("PRAGMA table_info({table})");
        let mut stmt = self.conn.prepare(&pragma)?;
        let cols: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .collect();
        if !cols.contains(column) {
            let alter = format!("ALTER TABLE {table} ADD COLUMN {column} {col_def}");
            self.conn.execute(&alter, [])?;
        }
        Ok(())
    }

    fn migrate_schema(&self) -> Result<()> {
        self.ensure_column("orch_runs", "coordinator_block_id", "TEXT")?;
        self.ensure_column("orch_runs", "coordinator_session_id", "TEXT")?;
        self.ensure_column("conversations", "host", "TEXT NOT NULL DEFAULT 'local'")?;
        self.ensure_column("orch_dispatches", "host", "TEXT NOT NULL DEFAULT 'local'")?;
        self.ensure_column("desk_roles", "host", "TEXT NOT NULL DEFAULT 'local'")?;
        self.ensure_column("desk_work", "host", "TEXT NOT NULL DEFAULT 'local'")?;
        self.ensure_column("desk_transfer", "host", "TEXT NOT NULL DEFAULT 'local'")?;
        Ok(())
    }

    pub fn set_host_capabilities(
        &self,
        host: &str,
        capabilities: &[String],
        notes: Option<&str>,
    ) -> Result<HostCapabilityRecord> {
        let host = host.trim();
        ensure!(!host.is_empty(), "host cannot be empty");
        let now = Utc::now().to_rfc3339();
        let caps_json = serde_json::to_string(capabilities)?;
        self.conn.execute(
            "INSERT INTO host_capabilities (host, capabilities_json, notes, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(host) DO UPDATE SET
                 capabilities_json = excluded.capabilities_json,
                 notes = excluded.notes,
                 updated_at = excluded.updated_at",
            params![host, caps_json, notes, now],
        )?;
        Ok(HostCapabilityRecord {
            host: host.to_string(),
            capabilities: capabilities.to_vec(),
            notes: notes.map(ToString::to_string),
            updated_at: now,
        })
    }

    pub fn get_host_capabilities(&self, host: &str) -> Result<Option<HostCapabilityRecord>> {
        self.conn
            .query_row(
                "SELECT host, capabilities_json, notes, updated_at FROM host_capabilities WHERE host = ?1",
                [host],
                |row| {
                    let caps_raw: String = row.get(1)?;
                    let capabilities = serde_json::from_str(&caps_raw).unwrap_or_default();
                    Ok(HostCapabilityRecord {
                        host: row.get(0)?,
                        capabilities,
                        notes: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_host_capabilities(&self) -> Result<Vec<HostCapabilityRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT host, capabilities_json, notes, updated_at FROM host_capabilities ORDER BY host ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let caps_raw: String = row.get(1)?;
            let capabilities = serde_json::from_str(&caps_raw).unwrap_or_default();
            Ok(HostCapabilityRecord {
                host: row.get(0)?,
                capabilities,
                notes: row.get(2)?,
                updated_at: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Look up `(host, block_id)` for a cached conversation by exact block_id, label, or window_label.
    pub fn find_cached_conversation_host(&self, target: &str) -> Result<Option<(String, String)>> {
        let q = target.trim();
        if q.is_empty() {
            return Ok(None);
        }
        let prefixed = if q.starts_with("block:") {
            q.to_string()
        } else {
            format!("block:{q}")
        };
        if let Some(pair) = self
            .conn
            .query_row(
                "SELECT host, block_id FROM conversations WHERE block_id = ?1 OR block_id = ?2 LIMIT 1",
                params![q, prefixed],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            return Ok(Some(pair));
        }
        let mut stmt = self.conn.prepare(
            "SELECT host, block_id FROM conversations WHERE label = ?1 OR window_label = ?1",
        )?;
        let matches: Vec<(String, String)> = stmt
            .query_map([q], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if matches.len() == 1 {
            return Ok(matches.into_iter().next());
        }
        Ok(None)
    }

    /// Upsert current conversation snapshots, returning any newly detected state transitions.
    /// When `prune_missing` is true (full global refresh), removes stale rows not in `items`.
    pub fn upsert_conversations(
        &mut self,
        items: &[ConversationSummary],
        prune_missing: bool,
    ) -> Result<Vec<HubEvent>> {
        self.upsert_conversations_for_hosts(items, prune_missing, None)
    }

    pub fn upsert_conversations_for_hosts(
        &mut self,
        items: &[ConversationSummary],
        prune_missing: bool,
        prune_host: Option<&str>,
    ) -> Result<Vec<HubEvent>> {
        if Scope::load()?.is_restricted() {
            return Ok(Vec::new());
        }
        let now = Utc::now().to_rfc3339();
        let prev_states: HashMap<String, (String, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT block_id, state, host FROM conversations")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, String>(1)?, row.get::<_, String>(2)?),
                ))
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
            let old_state = prev_states.get(&item.block_id).map(|(s, _)| s.clone());
            let host_val = if item.host.trim().is_empty() {
                "local"
            } else {
                item.host.as_str()
            };

            let summary_json = serde_json::to_string(item)?;
            tx.execute(
                "INSERT INTO conversations (
                    block_id, host, session_id, session_label, window_id, window_label,
                    label, engine, state, state_reason, cwd, session_file,
                    summary_json, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                ON CONFLICT(block_id) DO UPDATE SET
                    host = excluded.host,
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
                    host_val,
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
                    "host": host_val,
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
            for (existing_id, (_, existing_host)) in &prev_states {
                let host_matches = prune_host.is_none_or(|h| existing_host == h);
                if host_matches && !live_ids.contains(existing_id.as_str()) {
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
        if Scope::load()?.is_restricted() {
            return Ok(Vec::new());
        }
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
        anyhow::ensure!(
            !Scope::load()?.is_restricted(),
            "纳管模式不记录缺少引擎身份的事件"
        );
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
        if Scope::load()?.is_restricted() {
            return Ok(Vec::new());
        }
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

    pub(super) fn apply_patrol_progress(
        &self,
        policy: &Scope,
        conv: &mut ConversationSummary,
        last: Option<&UserIntervention>,
    ) {
        let Some(last) = last else { return };
        let key = policy.source_key("patrol", conv);
        let pending = self.conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM seen_interventions WHERE consumer=?1 AND intervention_id=?2)
             FROM intervention_sources WHERE source=?1",
            params![key, last.id], |row| row.get::<_,bool>(0),
        );
        if let Ok(pending) = pending {
            conv.has_new_intervention = pending;
            conv.triage = super::classify_triage(conv);
        }
    }

    pub(super) fn intervention_page(
        &mut self,
        req: InterventionsRequest,
        conversations: &[ConversationSummary],
        self_bid: Option<&str>,
        roots: &EngineLogRoots,
    ) -> Result<InterventionsResponse> {
        let policy = Scope::load()?;
        let mut gaps = policy.missing_sources(req.session.as_deref(), conversations);
        let mut batches = Vec::new();
        let mut sources = HashSet::new();
        for conv in conversations {
            if !conv.engine.is_ai_agent()
                || self_bid.is_some_and(|id| super::is_same_block(&conv.block_id, id))
            {
                continue;
            }
            let key = policy.source_key(&req.consumer, conv);
            let previous = source_snapshot(&self.conn, &key)?;
            let Ok(prior) = previous
                .as_deref()
                .map(serde_json::from_str::<SourceSnapshot>)
                .transpose()
            else {
                gaps.push(format!(
                    "{} 上次插话读取记录损坏，需核对来源",
                    conv.block_id
                ));
                continue;
            };
            match scan_interventions(conv, &policy, roots, prior.as_ref(), req.since.is_some()) {
                Ok((current, items)) => {
                    if sources.insert(key.clone()) {
                        batches.push(SourceBatch {
                            key,
                            previous,
                            snapshot: Some(current),
                            items,
                        });
                    }
                }
                Err(error) => gaps.push(format!("{} {error}", conv.block_id)),
            }
        }
        self.consume_page(req, batches, gaps)
    }

    pub fn consume_interventions(
        &mut self,
        consumer: &str,
        since_override: Option<&str>,
        items: Vec<UserIntervention>,
        advance: bool,
    ) -> Result<(String, Option<String>, Vec<UserIntervention>)> {
        let batch = SourceBatch {
            key: consumer.to_string(),
            previous: None,
            snapshot: None,
            items,
        };
        let result = self.consume_page(
            InterventionsRequest {
                consumer: consumer.to_string(),
                since: since_override.map(String::from),
                advance_cursor: advance,
                ..Default::default()
            },
            vec![batch],
            Vec::new(),
        )?;
        Ok((
            result.since,
            result.cursor_advanced_to,
            result.interventions,
        ))
    }

    fn consume_page(
        &mut self,
        req: InterventionsRequest,
        batches: Vec<SourceBatch>,
        gaps: Vec<String>,
    ) -> Result<InterventionsResponse> {
        let since = req
            .since
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(DateTime::parse_from_rfc3339)
            .transpose()
            .context("since 必须是带时区的 RFC3339 时间")?
            .map(|t| t.with_timezone(&Utc));
        let advance = req.advance_cursor && !batches.is_empty() && req.limit != Some(0);
        let behavior = if advance {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let tx = self.conn.transaction_with_behavior(behavior)?;
        if advance {
            super::desk::guard(&tx, true)?;
        }
        let mut pending = Vec::new();
        let mut cursors = HashMap::new();
        let mut floor = None;
        let mut snapshots = Vec::new();
        for batch in batches {
            let key = batch.key;
            if let Some(snapshot) = batch.snapshot {
                ensure!(
                    source_snapshot(&tx, &key)? == batch.previous,
                    "该接收人的读取进度已更新，请重试"
                );
                if advance {
                    snapshots.push((key.clone(), batch.previous, snapshot));
                }
            }
            let cursor: Option<String> = tx
                .query_row(
                    "SELECT last_timestamp FROM intervention_cursors WHERE consumer = ?1",
                    [&key],
                    |row| row.get(0),
                )
                .optional()?;
            let last = cursor
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.with_timezone(&Utc))
                .unwrap_or(DateTime::UNIX_EPOCH);
            floor = Some(floor.map_or(last, |prev: DateTime<Utc>| prev.min(last)));
            cursors.insert(key.clone(), last);
            let mut seen = HashSet::new();
            if !batch.items.is_empty() && (since.is_none() || req.advance_cursor) {
                let mut stmt = tx.prepare(
                    "SELECT intervention_id FROM seen_interventions WHERE consumer = ?1",
                )?;
                for row in stmt.query_map([&key], |row| row.get::<_, String>(0))? {
                    seen.insert(row?);
                }
            }
            for mut item in batch.items {
                let timestamp = DateTime::parse_from_rfc3339(&item.timestamp)
                    .context("插话缺少有效时间")?
                    .with_timezone(&Utc);
                if since.is_some_and(|min| timestamp < min) || !seen.insert(item.id.clone()) {
                    continue;
                }
                item.timestamp = timestamp.to_rfc3339();
                pending.push((timestamp, key.clone(), item));
            }
        }
        pending.sort_by_key(|(time, _, _)| *time);
        let limit = req.limit.unwrap_or(usize::MAX);
        let has_more = pending.len() > limit;
        let incomplete: HashSet<_> = pending
            .iter()
            .skip(limit)
            .map(|(_, key, _)| key.as_str())
            .collect();
        for (key, previous, mut snapshot) in snapshots {
            if since.is_some() || incomplete.contains(key.as_str()) {
                snapshot.resume_offset = previous
                    .as_deref()
                    .map(serde_json::from_str::<SourceSnapshot>)
                    .transpose()?
                    .map_or(0, |prior| prior.resume_offset);
            }
            let json = serde_json::to_string(&snapshot)?;
            if previous.as_ref() == Some(&json) {
                continue;
            }
            tx.execute(
                "INSERT INTO intervention_sources(source, snapshot) VALUES (?1, ?2)
                 ON CONFLICT(source) DO UPDATE SET snapshot = excluded.snapshot",
                params![key, json],
            )?;
        }
        pending.truncate(limit);
        let mut advanced: Option<DateTime<Utc>> = None;
        let mut changed = HashSet::new();
        let mut interventions = Vec::new();
        for (timestamp, key, item) in pending {
            if advance {
                tx.execute(
                    "INSERT INTO seen_interventions (consumer, intervention_id, timestamp) VALUES (?1, ?2, ?3)",
                    params![key, item.id, item.timestamp],
                )?;
                let cursor = cursors.get_mut(&key).context("找不到插话来源")?;
                *cursor = (*cursor).max(timestamp);
                advanced = Some(advanced.map_or(*cursor, |t| t.max(*cursor)));
                changed.insert(key);
            }
            interventions.push(item);
        }
        for key in changed {
            tx.execute(
                "INSERT INTO intervention_cursors (consumer, last_timestamp, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(consumer) DO UPDATE SET last_timestamp = excluded.last_timestamp, updated_at = excluded.updated_at",
                params![key, cursors[&key].to_rfc3339(), Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
        Ok(InterventionsResponse {
            consumer: req.consumer,
            since: since.or(floor).unwrap_or(DateTime::UNIX_EPOCH).to_rfc3339(),
            cursor_advanced_to: advanced.map(|t| t.to_rfc3339()),
            count: interventions.len(),
            interventions,
            gaps,
            has_more,
        })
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

#[cfg(test)]
mod tests {
    use super::HubStore;

    #[test]
    fn read_only_includes_wal_and_never_creates_missing_sidecars() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("preview ?#.db");
        let wal = root.path().join("preview ?#.db-wal");
        let shm = root.path().join("preview ?#.db-shm");
        assert!(HubStore::read_only(&path).is_err());
        assert!(!path.exists());
        {
            let writer = HubStore::open(&path).unwrap();
            writer
                .conn()
                .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            writer.set_cursor("tmp", "committed-in-wal").unwrap();
            assert!(wal.metadata().unwrap().len() > 0 && shm.is_file());
            let reader = HubStore::read_only(&path).unwrap();
            assert_eq!(
                reader.get_cursor("tmp").unwrap().as_deref(),
                Some("committed-in-wal")
            );
            assert!(reader.set_cursor("tmp", "not committed").is_err());
        }
        assert!(!wal.exists() && !shm.exists());
        {
            let reader = HubStore::read_only(&path).unwrap();
            assert_eq!(
                reader.get_cursor("tmp").unwrap().as_deref(),
                Some("committed-in-wal")
            );
            assert!(reader.set_cursor("tmp", "not committed").is_err());
        }
        assert!(!wal.exists() && !shm.exists());
        std::fs::write(&wal, b"incomplete").unwrap();
        assert!(HubStore::read_only(&path).is_err());
        assert!(!shm.exists());
    }
}
