use std::{path::Path, str::FromStr};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::model::{PendingRequest, PendingRequestKind, Task, TaskStatus};

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Connection::open(path)
            .with_context(|| format!("打开状态数据库失败：{}", path.display()))?;
        let store = Self { connection };
        store.migrate()?;
        Ok(store)
    }

    #[cfg(test)]
    fn in_memory() -> Result<Self> {
        let store = Self {
            connection: Connection::open_in_memory()?,
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        self.connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;

             CREATE TABLE IF NOT EXISTS tasks (
               id TEXT PRIMARY KEY,
               display_id TEXT NOT NULL UNIQUE,
               owner_open_id TEXT NOT NULL,
               source_message_id TEXT NOT NULL UNIQUE,
               chat_id TEXT NOT NULL,
               project_alias TEXT NOT NULL,
               cwd TEXT NOT NULL,
               thread_id TEXT,
               turn_id TEXT,
               status TEXT NOT NULL,
               prompt TEXT NOT NULL,
               final_message TEXT,
               created_at INTEGER NOT NULL DEFAULT (unixepoch()),
               updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE INDEX IF NOT EXISTS idx_tasks_project_status
               ON tasks(project_alias, status);
             CREATE INDEX IF NOT EXISTS idx_tasks_thread_id
               ON tasks(thread_id);

             CREATE TABLE IF NOT EXISTS consumed_messages (
               message_id TEXT PRIMARY KEY,
               sender_open_id TEXT NOT NULL,
               received_at INTEGER NOT NULL DEFAULT (unixepoch())
             );

             CREATE TABLE IF NOT EXISTS pending_requests (
               rpc_id_json TEXT NOT NULL,
               task_id TEXT NOT NULL REFERENCES tasks(id),
               kind TEXT NOT NULL,
               params_json TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'pending',
               created_at INTEGER NOT NULL DEFAULT (unixepoch()),
               resolved_at INTEGER,
               PRIMARY KEY(task_id, rpc_id_json)
             );
             CREATE INDEX IF NOT EXISTS idx_pending_task_status
               ON pending_requests(task_id, status);",
        )?;
        Ok(())
    }

    pub fn mark_message_consumed(&self, message_id: &str, sender_open_id: &str) -> Result<bool> {
        let changed = self.connection.execute(
            "INSERT OR IGNORE INTO consumed_messages(message_id, sender_open_id) VALUES (?1, ?2)",
            params![message_id, sender_open_id],
        )?;
        Ok(changed == 1)
    }

    pub fn insert_task(&self, task: &Task) -> Result<()> {
        self.connection.execute(
            "INSERT INTO tasks(
               id, display_id, owner_open_id, source_message_id, chat_id,
               project_alias, cwd, thread_id, turn_id, status, prompt, final_message
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                task.id,
                task.display_id,
                task.owner_open_id,
                task.source_message_id,
                task.chat_id,
                task.project_alias,
                task.cwd,
                task.thread_id,
                task.turn_id,
                task.status.to_string(),
                task.prompt,
                task.final_message,
            ],
        )?;
        Ok(())
    }

    pub fn get_task(&self, display_id: &str) -> Result<Option<Task>> {
        self.connection
            .query_row(
                "SELECT id, display_id, owner_open_id, source_message_id, chat_id,
                        project_alias, cwd, thread_id, turn_id, status, prompt, final_message
                   FROM tasks WHERE display_id = ?1 COLLATE NOCASE",
                [display_id],
                task_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_task_by_thread(&self, thread_id: &str) -> Result<Option<Task>> {
        self.connection
            .query_row(
                "SELECT id, display_id, owner_open_id, source_message_id, chat_id,
                        project_alias, cwd, thread_id, turn_id, status, prompt, final_message
                   FROM tasks WHERE thread_id = ?1",
                [thread_id],
                task_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn active_count(&self) -> Result<usize> {
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM tasks WHERE status IN
             ('queued','starting','running','waiting_approval','waiting_input','recovery_required')",
            [],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn active_count_for_project(&self, alias: &str) -> Result<usize> {
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM tasks WHERE project_alias = ?1 AND status IN
             ('queued','starting','running','waiting_approval','waiting_input','recovery_required')",
            [alias],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn task_status_counts(&self) -> Result<Vec<(String, usize)>> {
        let mut statement = self
            .connection
            .prepare("SELECT status, COUNT(*) FROM tasks GROUP BY status ORDER BY status")?;
        let counts = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(counts)
    }

    pub fn mark_active_tasks_for_recovery(&self) -> Result<usize> {
        let changed = self.connection.execute(
            "UPDATE tasks SET status='recovery_required', updated_at=unixepoch()
             WHERE status IN ('queued','starting','running','waiting_approval','waiting_input')",
            [],
        )?;
        Ok(changed)
    }

    pub fn list_recovery_tasks(&self) -> Result<Vec<Task>> {
        let mut statement = self.connection.prepare(
            "SELECT id, display_id, owner_open_id, source_message_id, chat_id,
                    project_alias, cwd, thread_id, turn_id, status, prompt, final_message
               FROM tasks WHERE status='recovery_required' ORDER BY created_at",
        )?;
        let tasks = statement
            .query_map([], task_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tasks)
    }

    pub fn expire_pending_for_task(&self, task_id: &str) -> Result<usize> {
        let changed = self.connection.execute(
            "UPDATE pending_requests SET status='expired_after_restart', resolved_at=unixepoch()
             WHERE task_id=?1 AND status='pending'",
            [task_id],
        )?;
        Ok(changed)
    }

    pub fn set_thread(&self, task_id: &str, thread_id: &str) -> Result<()> {
        self.connection.execute(
            "UPDATE tasks SET thread_id=?2, updated_at=unixepoch() WHERE id=?1",
            params![task_id, thread_id],
        )?;
        Ok(())
    }

    pub fn set_turn_and_status(
        &self,
        task_id: &str,
        turn_id: Option<&str>,
        status: TaskStatus,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE tasks SET turn_id=?2, status=?3, updated_at=unixepoch() WHERE id=?1",
            params![task_id, turn_id, status.to_string()],
        )?;
        Ok(())
    }

    pub fn set_status(&self, task_id: &str, status: TaskStatus) -> Result<()> {
        self.connection.execute(
            "UPDATE tasks SET status=?2, updated_at=unixepoch() WHERE id=?1",
            params![task_id, status.to_string()],
        )?;
        Ok(())
    }

    pub fn finish_task(
        &self,
        task_id: &str,
        status: TaskStatus,
        final_message: Option<&str>,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE tasks SET status=?2, final_message=?3, updated_at=unixepoch() WHERE id=?1",
            params![task_id, status.to_string(), final_message],
        )?;
        Ok(())
    }

    pub fn insert_pending(&self, request: &PendingRequest) -> Result<()> {
        self.connection.execute(
            "INSERT INTO pending_requests(rpc_id_json, task_id, kind, params_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                serde_json::to_string(&request.rpc_id)?,
                request.task_id,
                request.kind.to_string(),
                serde_json::to_string(&request.params)?,
            ],
        )?;
        Ok(())
    }

    pub fn next_pending(&self, task_id: &str) -> Result<Option<PendingRequest>> {
        let row: Option<(String, String, String)> = self
            .connection
            .query_row(
                "SELECT rpc_id_json, kind, params_json FROM pending_requests
                 WHERE task_id=?1 AND status='pending' ORDER BY created_at, rowid LIMIT 1",
                [task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        row.map(|(rpc_id, kind, params)| {
            Ok(PendingRequest {
                rpc_id: serde_json::from_str(&rpc_id)?,
                task_id: task_id.to_owned(),
                kind: PendingRequestKind::from_str(&kind)?,
                params: serde_json::from_str(&params)?,
            })
        })
        .transpose()
    }

    pub fn get_pending(
        &self,
        task_id: &str,
        rpc_id: &serde_json::Value,
    ) -> Result<Option<PendingRequest>> {
        let rpc_id_json = serde_json::to_string(rpc_id)?;
        let row: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT kind, params_json FROM pending_requests
                 WHERE task_id=?1 AND rpc_id_json=?2 AND status='pending'",
                params![task_id, rpc_id_json],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(kind, params)| {
            Ok(PendingRequest {
                rpc_id: rpc_id.clone(),
                task_id: task_id.to_owned(),
                kind: PendingRequestKind::from_str(&kind)?,
                params: serde_json::from_str(&params)?,
            })
        })
        .transpose()
    }

    pub fn resolve_pending(
        &self,
        task_id: &str,
        rpc_id: &serde_json::Value,
        resolution: &str,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE pending_requests SET status=?2, resolved_at=unixepoch()
             WHERE task_id=?3 AND rpc_id_json=?1 AND status='pending'",
            params![serde_json::to_string(rpc_id)?, resolution, task_id],
        )?;
        Ok(())
    }
}

fn task_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    let status: String = row.get(9)?;
    let status = TaskStatus::from_str(&status).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(Task {
        id: row.get(0)?,
        display_id: row.get(1)?,
        owner_open_id: row.get(2)?,
        source_message_id: row.get(3)?,
        chat_id: row.get(4)?,
        project_alias: row.get(5)?,
        cwd: row.get(6)?,
        thread_id: row.get(7)?,
        turn_id: row.get(8)?,
        status,
        prompt: row.get(10)?,
        final_message: row.get(11)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task() -> Task {
        Task {
            id: "uuid-1".into(),
            display_id: "LC-ABC123".into(),
            owner_open_id: "ou_owner".into(),
            source_message_id: "om_source".into(),
            chat_id: "oc_chat".into(),
            project_alias: "demo".into(),
            cwd: "/tmp/demo".into(),
            thread_id: None,
            turn_id: None,
            status: TaskStatus::Starting,
            prompt: "implement it".into(),
            final_message: None,
        }
    }

    #[test]
    fn message_deduplication_is_atomic() {
        let store = Store::in_memory().unwrap();
        assert!(store.mark_message_consumed("om_1", "ou_1").unwrap());
        assert!(!store.mark_message_consumed("om_1", "ou_1").unwrap());
    }

    #[test]
    fn persists_task_and_pending_request() {
        let store = Store::in_memory().unwrap();
        store.insert_task(&task()).unwrap();
        store.set_thread("uuid-1", "thr_1").unwrap();
        store
            .set_turn_and_status("uuid-1", Some("turn_1"), TaskStatus::Running)
            .unwrap();
        let loaded = store.get_task("lc-abc123").unwrap().unwrap();
        assert_eq!(loaded.thread_id.as_deref(), Some("thr_1"));
        assert_eq!(loaded.status, TaskStatus::Running);

        let pending = PendingRequest {
            rpc_id: json!(42),
            task_id: "uuid-1".into(),
            kind: PendingRequestKind::CommandApproval,
            params: json!({"command":"npm test"}),
        };
        store.insert_pending(&pending).unwrap();
        let loaded = store.next_pending("uuid-1").unwrap().unwrap();
        assert_eq!(loaded.rpc_id, json!(42));
        assert_eq!(loaded.kind, PendingRequestKind::CommandApproval);
        store
            .resolve_pending("uuid-1", &json!(42), "accepted")
            .unwrap();
        assert!(store.next_pending("uuid-1").unwrap().is_none());
    }

    #[test]
    fn gets_only_the_exact_pending_request() {
        let store = Store::in_memory().unwrap();
        store.insert_task(&task()).unwrap();
        for rpc_id in [json!(41), json!(42)] {
            store
                .insert_pending(&PendingRequest {
                    rpc_id,
                    task_id: "uuid-1".into(),
                    kind: PendingRequestKind::CommandApproval,
                    params: json!({"command":"true"}),
                })
                .unwrap();
        }

        assert_eq!(
            store
                .get_pending("uuid-1", &json!(42))
                .unwrap()
                .unwrap()
                .rpc_id,
            json!(42)
        );
        assert!(store.get_pending("uuid-1", &json!(99)).unwrap().is_none());

        store
            .resolve_pending("uuid-1", &json!(41), "accepted")
            .unwrap();
        assert!(store.get_pending("uuid-1", &json!(41)).unwrap().is_none());
        assert_eq!(
            store.next_pending("uuid-1").unwrap().unwrap().rpc_id,
            json!(42)
        );
    }

    #[test]
    fn marks_stale_active_tasks_for_recovery() {
        let store = Store::in_memory().unwrap();
        store.insert_task(&task()).unwrap();
        assert_eq!(store.mark_active_tasks_for_recovery().unwrap(), 1);
        assert_eq!(
            store.get_task("LC-ABC123").unwrap().unwrap().status,
            TaskStatus::RecoveryRequired
        );
        assert_eq!(store.list_recovery_tasks().unwrap().len(), 1);
    }

    #[test]
    fn expires_pending_requests_after_restart() {
        let store = Store::in_memory().unwrap();
        store.insert_task(&task()).unwrap();
        let pending = PendingRequest {
            rpc_id: json!(9),
            task_id: "uuid-1".into(),
            kind: PendingRequestKind::CommandApproval,
            params: json!({}),
        };
        store.insert_pending(&pending).unwrap();
        assert_eq!(store.expire_pending_for_task("uuid-1").unwrap(), 1);
        assert!(store.next_pending("uuid-1").unwrap().is_none());
    }
}
