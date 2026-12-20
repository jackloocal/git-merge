//! SQLite 数据层：权威 DDL 内嵌、强制 PRAGMA、单写连接、幂等请求日志。
//! 所有写事务遵循「提交成功才 ACK」：只有 COMMIT 成功后才返回 Ok。

use crate::error::{GfmError, Result};
use crate::model::{BatchState, ProjectRow, ProjectStatus, TxRow};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Mutex;

pub const SCHEMA_SQL: &str = include_str!("schema.sql");

/// 权威 DDL 版本；与 schema_migrations 的 version 一致。
pub const SCHEMA_VERSION: i64 = 1;

pub struct Db {
    write: Mutex<Connection>,
}

impl Db {
    /// 打开数据库。只有不存在用户对象且 user_version=0 的库才执行初始 DDL；
    /// 未知的非空库不尝试覆盖或修补。
    pub fn open(path: &Path, create: bool) -> Result<Self> {
        let flags = if create {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        };
        let conn = Connection::open_with_flags(path, flags)?;
        Self::configure_connection_pragmas(&conn)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version == 0 && create {
            if Self::has_user_objects(&conn)? {
                return Err(GfmError::Config(
                    "E_DB_SCHEMA_UNKNOWN: user_version=0 的数据库包含既有对象，拒绝执行初始 DDL"
                        .into(),
                ));
            }
            Self::enable_wal(&conn)?;
            conn.execute_batch(SCHEMA_SQL)?;
        } else if version != SCHEMA_VERSION {
            return Err(GfmError::Config(format!(
                "数据库 schema 版本 {}，期望 {}（版本不匹配时不得写入）",
                version, SCHEMA_VERSION
            )));
        } else {
            Self::enable_wal(&conn)?;
        }
        Self::sync_current_views(&conn)?;
        Self::verify_pragmas(&conn)?;
        Ok(Self {
            write: Mutex::new(conn),
        })
    }

    fn sync_current_views(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "DROP VIEW IF EXISTS v_current_effect_attempt;
             CREATE VIEW v_current_effect_attempt AS
             SELECT a.id, a.tx_id, a.kind, a.boot_id, t.phase, t.batch_id
             FROM attempts a
             JOIN transactions t ON t.id = a.tx_id AND t.attempt_no = a.attempt_no
             JOIN projects p ON p.id = t.project_id AND p.identity_generation = t.project_identity_generation
             JOIN v_project_write_gate g ON g.project_id = p.id AND g.write_eligible = 1
             JOIN meta b ON b.key = 'boot_id' AND b.value = a.boot_id
             WHERE a.intent_committed_at IS NOT NULL
               AND a.project_id = t.project_id AND a.repo_key = t.repo_key AND a.repo_key = p.repo_key
               AND a.worktree_key IS t.worktree_key
               AND (a.worktree_key IS NULL OR EXISTS (SELECT 1 FROM worktrees w
                    WHERE w.worktree_key = a.worktree_key AND w.repo_key = a.repo_key
                      AND w.state IN ('observed', 'owned')))
               AND ((t.kind = 'merge' AND a.kind IN ('push', 'local_apply'))
                    OR t.kind = a.kind AND a.kind IN ('delete_local', 'delete_remote'))
               AND t.remote_effect NOT IN ('AckRejected', 'Unknown')
               AND (a.kind <> 'push' OR t.remote_effect = 'NotDispatched')
               AND (t.batch_id IS NOT NULL OR t.kind <> 'merge' OR a.kind <> 'local_apply'
                    OR t.remote_effect IN ('AckAccepted', 'NotDispatched'))
               AND (t.batch_id IS NULL OR EXISTS (SELECT 1 FROM v_batch_next_effect n
                    WHERE n.batch_id = t.batch_id AND n.tx_id = t.id AND n.commit_boot_id = a.boot_id
                      AND ((n.mode = 'Push' AND a.kind IN ('push', 'delete_remote'))
                           OR (n.mode = 'Local' AND a.kind IN ('local_apply', 'delete_local')))));",
        )?;
        Ok(())
    }

    /// 打开只读连接（备份/诊断用），并显式设置连接级安全 PRAGMA。
    pub fn open_readonly(path: &Path) -> Result<Connection> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA trusted_schema = OFF;
             PRAGMA busy_timeout = 5000;
             PRAGMA query_only = ON;",
        )?;
        let fk: i64 = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
        let trusted_schema: i64 = conn.pragma_query_value(None, "trusted_schema", |r| r.get(0))?;
        let query_only: i64 = conn.pragma_query_value(None, "query_only", |r| r.get(0))?;
        if fk != 1 || trusted_schema != 0 || query_only != 1 {
            return Err(GfmError::Config(format!(
                "E_DB_CONFIG: 只读连接 foreign_keys={fk} trusted_schema={trusted_schema} query_only={query_only}"
            )));
        }
        Ok(conn)
    }

    fn configure_connection_pragmas(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA trusted_schema = OFF;
             PRAGMA wal_autocheckpoint = 1000;",
        )?;
        Ok(())
    }

    fn enable_wal(conn: &Connection) -> Result<()> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Ok(())
    }

    fn has_user_objects(conn: &Connection) -> Result<bool> {
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type IN ('table','view','index','trigger')
               AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn verify_pragmas(conn: &Connection) -> Result<()> {
        let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        let sync: i64 = conn.pragma_query_value(None, "synchronous", |r| r.get(0))?;
        let fk: i64 = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
        if !journal.eq_ignore_ascii_case("wal") || sync != 2 || fk != 1 {
            return Err(GfmError::Config(format!(
                "E_DB_CONFIG: journal_mode={journal} synchronous={sync} foreign_keys={fk}"
            )));
        }
        Ok(())
    }

    /// 在单写连接上执行事务闭包。调用方不得在闭包内启动 Git 或网络操作。
    pub fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let tx = guard.transaction()?;
        let value = f(&tx)?;
        tx.commit()?; // 提交成功才 ACK
        Ok(value)
    }

    /// 幂等请求：同一 request_id + 相同 payload 直接返回已存结果；冲突拒绝。
    pub fn idempotent<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        request_id: &str,
        kind: &str,
        payload: &str,
        run: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let digest = Sha256::digest(payload.as_bytes());
        let payload_sha = format!("{digest:x}");
        self.write(|conn| {
            if let Some(row) = conn
                .query_row(
                    "SELECT payload_sha256, result_json, completed_at FROM request_log WHERE request_id=?1",
                    params![request_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<i64>>(2)?)),
                )
                .optional()?
            {
                if row.0 != payload_sha {
                    return Err(GfmError::Config(format!("E_REQUEST_CONFLICT: request_id={request_id}")));
                }
                if let (Some(json), Some(_)) = (row.1, row.2) {
                    return serde_json::from_str(&json).map_err(|e| GfmError::Config(e.to_string()));
                }
                return Err(GfmError::Invariant("request log row incomplete"));
            }
            let now = now_secs();
            conn.execute(
                "INSERT INTO request_log(request_id,kind,payload_sha256,created_at) VALUES (?1,?2,?3,?4)",
                params![request_id, kind, payload_sha, now],
            )?;
            let value = run(conn)?;
            let json = serde_json::to_string(&value).map_err(|e| GfmError::Config(e.to_string()))?;
            conn.execute(
                "UPDATE request_log SET result_json=?2, completed_at=?3 WHERE request_id=?1",
                params![request_id, json, now_secs()],
            )?;
            Ok(value)
        })
    }

    /// 提交新 boot_id，旧租约全部标 stale（绝不接管）。
    pub fn begin_boot(&self, boot_id: &str) -> Result<()> {
        self.write(|conn| {
            let now = now_secs();
            conn.execute(
                "UPDATE meta SET value=?1, updated_at=?2 WHERE key='boot_id'",
                params![boot_id, now],
            )?;
            conn.execute(
                "UPDATE repo_leases SET state='stale', heartbeat_at=?1 WHERE state='held'",
                params![now],
            )?;
            Ok(())
        })
    }

    pub fn settings(&self) -> Result<serde_json::Value> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let mut map = serde_json::Map::new();
        let mut stmt = guard.prepare("SELECT key, value_json FROM settings")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (k, v) = row?;
            map.insert(
                k,
                serde_json::from_str(&v).unwrap_or(serde_json::Value::Null),
            );
        }
        Ok(serde_json::Value::Object(map))
    }

    pub fn set_setting(&self, key: &str, value: serde_json::Value) -> Result<()> {
        let json = serde_json::to_string(&value).map_err(|e| GfmError::Config(e.to_string()))?;
        self.write(|conn| {
            conn.execute(
                "INSERT INTO settings(key,value_json,updated_at) VALUES (?1,?2,?3)
                 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at=excluded.updated_at",
                params![key, json, now_secs()],
            )?;
            Ok(())
        })
    }

    pub fn list_projects(&self, include_archived: bool) -> Result<Vec<ProjectRow>> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let sql = if include_archived {
            "SELECT id,name,path_display,valid_status,favorite,last_opened_at,archived_at FROM projects ORDER BY sort_order,id"
        } else {
            "SELECT id,name,path_display,valid_status,favorite,last_opened_at,archived_at FROM projects WHERE archived_at IS NULL ORDER BY sort_order,id"
        };
        let mut stmt = guard.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            let valid: i64 = r.get(3)?;
            let fav: i64 = r.get(4)?;
            let archived: Option<i64> = r.get(6)?;
            let status = if archived.is_some() {
                ProjectStatus::Archived
            } else {
                match valid {
                    1 => ProjectStatus::Valid,
                    2 => ProjectStatus::PathInvalid,
                    3 => ProjectStatus::IdentityChanged,
                    _ => ProjectStatus::Unknown,
                }
            };
            Ok(ProjectRow {
                id: r.get(0)?,
                name: r.get(1)?,
                path_display: r.get(2)?,
                status,
                favorite: fav == 1,
                last_opened_at: r.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn list_open_work(&self) -> Result<Vec<TxRow>> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let mut stmt = guard.prepare(
            "SELECT t.id, p.name, t.phase, t.remote_effect, t.remote_observation,
                    t.local_outcome, t.cleanup_state, t.updated_at
             FROM transactions t LEFT JOIN projects p ON p.id=t.project_id
             WHERE t.phase<>'Closed' OR t.cleanup_state<>'Clean'
             ORDER BY t.updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            use crate::model::{
                CleanupState, LocalOutcome, RemoteEffect, RemoteObservation, TxPhase,
            };
            Ok(TxRow {
                id: r.get(0)?,
                project_name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                phase: TxPhase::parse(&r.get::<_, String>(2)?).unwrap_or(TxPhase::NeedsReview),
                remote_effect: RemoteEffect::parse(&r.get::<_, String>(3)?).unwrap_or_default(),
                remote_observation: RemoteObservation::parse(&r.get::<_, String>(4)?)
                    .unwrap_or_default(),
                local_outcome: LocalOutcome::parse(&r.get::<_, String>(5)?).unwrap_or_default(),
                cleanup_state: CleanupState::parse(&r.get::<_, String>(6)?).unwrap_or_default(),
                updated_at: r.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn active_batches(&self) -> Result<Vec<(String, BatchState)>> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let mut stmt = guard.prepare("SELECT id,state FROM batches WHERE state IN ('Preparing','ReadyToCommit','Committing','NeedsReview','Stopping')")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = vec![];
        for row in rows {
            let (id, s) = row?;
            out.push((id, BatchState::parse(&s).unwrap_or(BatchState::NeedsReview)));
        }
        Ok(out)
    }

    /// 标记批次为 Stopping（重启后绝不续发原批次）；只允许从派发前状态收敛。
    pub fn stop_batches_on_boot(&self) -> Result<usize> {
        self.write(|conn| {
            let now = now_secs();
            let states = ["Preparing", "ReadyToCommit", "Committing"];
            let mut total = 0;
            for state in states {
                total += conn.execute(
                    "UPDATE batches SET state='Stopping', updated_at=?1 WHERE state=?2",
                    params![now, state],
                )?;
            }
            Ok(total)
        })
    }

    pub fn integrity(&self) -> Result<Vec<String>> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let mut stmt = guard.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// 历史页：操作记录（最近 limit 条）。
    pub fn list_operations(
        &self,
        limit: i64,
    ) -> Result<Vec<(i64, String, String, String, String, String)>> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let mut stmt = guard.prepare(
            "SELECT id, project_name, op_type, status, COALESCE(error_code,''), COALESCE(error_msg,'')
             FROM operations ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// 全量事务（历史页），含四维与结果锚点。
    pub fn list_transactions(
        &self,
        limit: i64,
    ) -> Result<
        Vec<(
            String,
            Option<String>,
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
        )>,
    > {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let mut stmt = guard.prepare(
            "SELECT t.id, p.name, t.phase, t.remote_effect, t.remote_observation,
                    t.local_outcome, t.cleanup_state, t.target_ref, t.result_ref
             FROM transactions t LEFT JOIN projects p ON p.id=t.project_id
             ORDER BY t.updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// 项目 + 缓存联合（总览/项目页表格行）。
    pub fn list_projects_with_cache(
        &self,
        include_archived: bool,
    ) -> Result<
        Vec<(
            ProjectRow,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<String>,
        )>,
    > {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let sql = format!(
            "SELECT p.id,p.name,p.path_display,p.valid_status,p.favorite,p.last_opened_at,p.archived_at,
                    c.local_branch_count,c.remote_branch_count,c.dirty_files,c.last_commit_msg
             FROM projects p LEFT JOIN project_cache c ON c.project_id=p.id
             {} ORDER BY p.sort_order,p.id",
            if include_archived { "" } else { "WHERE p.archived_at IS NULL" });
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            let valid: i64 = r.get(3)?;
            let fav: i64 = r.get(4)?;
            let archived: Option<i64> = r.get(6)?;
            let status = if archived.is_some() {
                ProjectStatus::Archived
            } else {
                match valid {
                    1 => ProjectStatus::Valid,
                    2 => ProjectStatus::PathInvalid,
                    3 => ProjectStatus::IdentityChanged,
                    _ => ProjectStatus::Unknown,
                }
            };
            Ok((
                ProjectRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    path_display: r.get(2)?,
                    status,
                    favorite: fav == 1,
                    last_opened_at: r.get(5)?,
                },
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// 富项目视图（UI 展示专用：含当前分支、HEAD OID、缓存计数与最近提交）。
    pub fn list_project_views(&self, include_archived: bool) -> Result<Vec<ProjectView>> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let sql = format!(
            "SELECT p.id,p.name,p.path_display,p.valid_status,p.favorite,p.last_opened_at,p.archived_at,
                    COALESCE(p.last_branch,''), COALESCE(p.last_remote,'origin'),
                    c.local_branch_count,c.remote_branch_count,c.dirty_files,
                    COALESCE(c.head_oid,''), COALESCE(c.last_commit_msg,'')
             FROM projects p LEFT JOIN project_cache c ON c.project_id=p.id
             {} ORDER BY p.favorite DESC, p.sort_order, p.id",
            if include_archived { "" } else { "WHERE p.archived_at IS NULL" });
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            let valid: i64 = r.get(3)?;
            let fav: i64 = r.get(4)?;
            let archived: Option<i64> = r.get(6)?;
            let status = if archived.is_some() {
                ProjectStatus::Archived
            } else {
                match valid {
                    1 => ProjectStatus::Valid,
                    2 => ProjectStatus::PathInvalid,
                    3 => ProjectStatus::IdentityChanged,
                    _ => ProjectStatus::Unknown,
                }
            };
            Ok(ProjectView {
                row: ProjectRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    path_display: r.get(2)?,
                    status,
                    favorite: fav == 1,
                    last_opened_at: r.get(5)?,
                },
                last_branch: r.get(7)?,
                last_remote: r.get(8)?,
                local_count: r.get(9)?,
                remote_count: r.get(10)?,
                dirty_files: r.get(11)?,
                head_oid: r.get(12)?,
                last_commit_msg: r.get(13)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// 扫描根目录摘要（展示用）。
    pub fn list_roots(&self) -> Result<Vec<RootView>> {
        let guard = self
            .write
            .lock()
            .map_err(|_| GfmError::Invariant("db mutex poisoned"))?;
        let mut stmt = guard.prepare(
            "SELECT r.id, r.path_display, r.scan_depth,
                    (SELECT count(*) FROM root_projects rp JOIN projects p ON p.id=rp.project_id
                     WHERE rp.root_id=r.id AND p.archived_at IS NULL) AS proj_count
             FROM roots r ORDER BY r.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RootView {
                id: r.get(0)?,
                path_display: r.get(1)?,
                scan_depth: r.get(2)?,
                project_count: r.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}

#[derive(Debug, Clone)]
pub struct ProjectView {
    pub row: ProjectRow,
    pub last_branch: String,
    pub last_remote: String,
    pub local_count: Option<i64>,
    pub remote_count: Option<i64>,
    pub dirty_files: Option<i64>,
    pub head_oid: String,
    pub last_commit_msg: String,
}

#[derive(Debug, Clone)]
pub struct RootView {
    pub id: i64,
    pub path_display: String,
    pub scan_depth: i64,
    pub project_count: i64,
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn temp_db_path(label: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("gfm-{label}-{}-{nonce}.db", std::process::id()))
    }

    #[test]
    fn authoritative_ddl_executes_in_memory() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")
            .unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        let tables: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(tables, 30);
        let boot: String = conn
            .query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(boot, "unborn");
    }

    #[test]
    fn idempotent_request_replays_without_second_side_effect() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        let db = Db {
            write: Mutex::new(conn),
        };
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_run = || {
            let calls = calls.clone();
            move |_: &Connection| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<_, GfmError>(7)
            }
        };
        let a: i32 = db
            .idempotent("req-1", "test", "payload", make_run())
            .unwrap();
        let b: i32 = db
            .idempotent("req-1", "test", "payload", make_run())
            .unwrap();
        assert_eq!((a, b), (7, 7));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(db.idempotent("req-1", "test", "other", make_run()).is_err());
    }

    #[test]
    fn projects_are_archived_not_deleted() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        let db = Db {
            write: Mutex::new(conn),
        };
        // 先建身份与项目（最小字段）
        db.write(|c| {
            let hid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            c.execute("INSERT INTO repo_identities(repo_key,volume_serial,file_id_hex,common_dir_display,common_dir_key,identity_strength,first_seen_at,last_verified_at) VALUES ('r1','vol',?1,'repo/.git','repo/.git',1,1,1)", [hid]).unwrap();
            c.execute("INSERT INTO projects(id,name,path_display,path_key,repo_key,identity_strength,add_mode,valid_status) VALUES (1,'p','repo','repo','r1',1,1,1)", []).unwrap();
            Ok(())
        }).unwrap();
        assert!(
            db.write(|c| {
                c.execute("DELETE FROM projects WHERE id=1", [])
                    .map_err(Into::into)
            })
            .is_err()
        );
        db.write(|c| {
            c.execute("UPDATE projects SET archived_at=2 WHERE id=1", [])
                .map_err(Into::into)
        })
        .unwrap();
        assert!(db.list_projects(false).unwrap().is_empty());
        assert_eq!(db.list_projects(true).unwrap().len(), 1);
    }

    #[test]
    fn read_only_connection_configures_connection_pragmas_and_rejects_writes() {
        let path = temp_db_path("readonly");
        let db = Db::open(&path, true).unwrap();
        drop(db);

        let readonly = Db::open_readonly(&path).unwrap();
        let fk: i64 = readonly
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        let trusted: i64 = readonly
            .pragma_query_value(None, "trusted_schema", |row| row.get(0))
            .unwrap();
        let query_only: i64 = readonly
            .pragma_query_value(None, "query_only", |row| row.get(0))
            .unwrap();
        assert_eq!((fk, trusted, query_only), (1, 0, 1));
        assert!(
            readonly
                .execute(
                    "INSERT INTO settings(key,value_json,updated_at) VALUES ('x','{}',0)",
                    []
                )
                .is_err()
        );
        drop(readonly);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn nonempty_unversioned_database_is_preserved_and_rejected() {
        let path = temp_db_path("unknown-schema");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE user_data(value TEXT); INSERT INTO user_data VALUES ('keep');",
            )
            .unwrap();
        }

        let error = match Db::open(&path, true) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("unknown schema was accepted"),
        };
        assert!(error.contains("E_DB_SCHEMA_UNKNOWN"), "{error}");
        let conn = Connection::open(&path).unwrap();
        let value: String = conn
            .query_row("SELECT value FROM user_data", [], |row| row.get(0))
            .unwrap();
        let has_app_schema: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(value, "keep");
        assert!(!has_app_schema);
        drop(conn);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn empty_unversioned_database_gets_initial_schema() {
        let path = temp_db_path("new-schema");
        let db = Db::open(&path, true).unwrap();
        let conn = db
            .write(|conn| {
                let count: i64 =
                    conn.query_row("SELECT count(*) FROM schema_migrations", [], |row| {
                        row.get(0)
                    })?;
                Ok(count)
            })
            .unwrap();
        assert_eq!(conn, 1);
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }
}
