use crate::model::{Audit, Server};
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::{fs, path::Path, time::Duration};

pub const DATABASE_FILE: &str = "remote-desk.sqlite3";
const SERVER_COLUMNS: &str = "id,name,host,port,username,auth,key_path,fingerprint,group_name,color,enabled,allow_exec,allow_write,allow_terminal,root,mcp_enabled,mcp_permissions_json,login_path,login_path_synced_at,jump_server_id,notes,notes_updated_at";
const AUDIT_COLUMNS: &str = "id,time,server_id,server_name,source,kind,detail,success,duration_ms,summary,response_json,outcome,event_kind,reason_code,related_id";

pub struct Database {
    connection: Connection,
}

#[derive(Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct AuditQuery {
    pub category: String,
    pub search: String,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub offset: u32,
    pub limit: u32,
    pub upper: Option<i64>,
}

#[derive(serde::Serialize)]
pub struct AuditPage {
    pub entries: Vec<Audit>,
    pub total: u64,
    pub upper: i64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditDeleteRange {
    pub start_time: String,
    pub end_time: String,
    pub upper: i64,
}

impl AuditDeleteRange {
    pub fn validate(&self) -> Result<()> {
        let start =
            chrono::DateTime::parse_from_rfc3339(&self.start_time).context("删除开始日期无效")?;
        let end =
            chrono::DateTime::parse_from_rfc3339(&self.end_time).context("删除结束日期无效")?;
        anyhow::ensure!(start < end, "结束日期不能早于开始日期");
        anyhow::ensure!(self.upper >= 0, "记录范围无效");
        Ok(())
    }
}

const AUDIT_FILTER: &str = "source='mcp' AND sequence <= ?1 AND
    (?2 IN ('', 'all') OR (?2='mcp' AND source='mcp')
    OR (?2 IN ('failed','error') AND outcome='failed')
    OR (?2='nonzero' AND outcome='nonzero_exit')
    OR (?2='security' AND (kind LIKE 'security_%' OR outcome IN ('action_required','rejected')))
    OR (?2='exec' AND kind IN ('exec','exec_session','job'))
    OR (?2='files' AND kind IN ('list_files','read_file','preview_file','write_file','edit_file','remove_path','mkdir','remove','rename','upload','download','upload_file','download_file','transfer')))
    AND (?3='' OR instr(lower(server_name || ' ' || detail || ' ' || kind), lower(?3)) > 0)
    AND (?4 IS NULL OR julianday(time) >= julianday(?4))
    AND (?5 IS NULL OR julianday(time) < julianday(?5))";

impl Database {
    pub fn open_reader(dir: &Path) -> Result<Self> {
        let connection = Connection::open_with_flags(
            dir.join(DATABASE_FILE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(Self { connection })
    }

    pub fn audit_page(&self, query: &AuditQuery) -> Result<AuditPage> {
        let upper = match query.upper {
            Some(value) => value,
            None => self.connection.query_row(
                "SELECT coalesce(max(sequence),0) FROM audit_entries",
                [],
                |row| row.get(0),
            )?,
        };
        let total: i64 = self.connection.query_row(
            &format!("SELECT count(*) FROM audit_entries WHERE {AUDIT_FILTER}"),
            params![
                upper,
                query.category,
                query.search,
                query.start_time,
                query.end_time
            ],
            |row| row.get(0),
        )?;

        let columns = AUDIT_COLUMNS.replace("response_json", "NULL");
        let mut statement = self.connection.prepare(&format!(
            "SELECT {columns} FROM audit_entries WHERE {AUDIT_FILTER} ORDER BY sequence DESC LIMIT ?6 OFFSET ?7"
        ))?;
        let entries = statement
            .query_map(
                params![
                    upper,
                    query.category,
                    query.search,
                    query.start_time,
                    query.end_time,
                    query.limit.clamp(1, 100),
                    query.offset
                ],
                audit_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(AuditPage {
            entries,
            total: total as u64,
            upper,
        })
    }

    pub fn export_audits(&self, query: &AuditQuery, writer: impl std::io::Write) -> Result<()> {
        let mut writer = std::io::BufWriter::new(writer);
        let mut statement = self.connection.prepare(&format!(
            "SELECT {AUDIT_COLUMNS} FROM audit_entries WHERE {AUDIT_FILTER} ORDER BY sequence DESC"
        ))?;
        let rows = statement.query_map(
            params![
                query.upper.unwrap_or(i64::MAX),
                query.category,
                query.search,
                query.start_time,
                query.end_time
            ],
            audit_row,
        )?;
        use std::io::Write;
        writer.write_all(b"[\n")?;
        for (index, row) in rows.enumerate() {
            if index > 0 {
                writer.write_all(b",\n")?;
            }
            serde_json::to_writer(&mut writer, &row?)?;
        }
        writer.write_all(b"\n]\n")?;
        writer.flush()?;
        Ok(())
    }
    pub fn settings(&self) -> Result<crate::model::RuntimeSettings> {
        let json: Option<String> = self
            .connection
            .query_row(
                "SELECT value FROM metadata WHERE key='runtime_settings'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(json) = json else {
            return Ok(crate::model::RuntimeSettings::default());
        };
        let value: serde_json::Value = serde_json::from_str(&json)?;
        let previous_version = value
            .get("settings_version")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let migrated = crate::model::migrate_settings_value(value)?;
        let settings: crate::model::RuntimeSettings =
            serde_json::from_value(migrated).context("无法读取运行时设置；旧配置迁移失败")?;
        settings.validate()?;
        if previous_version < crate::model::SETTINGS_VERSION as u64 {
            self.save_settings(&settings)?;
        }
        Ok(settings)
    }
    pub fn save_settings(&self, settings: &crate::model::RuntimeSettings) -> Result<()> {
        let mut settings = settings.clone();
        settings.settings_version = crate::model::SETTINGS_VERSION;
        settings.validate()?;
        self.connection.execute("INSERT INTO metadata(key,value) VALUES('runtime_settings',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [serde_json::to_string(&settings)?])?;
        Ok(())
    }
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let database_path = dir.join(DATABASE_FILE);
        let has_json_files = ["servers.json", "audit.previous.jsonl", "audit.jsonl"]
            .iter()
            .any(|name| dir.join(name).exists());
        if !database_path.exists() && has_json_files {
            bail!("不再支持 JSON/JSONL 工作区，请先使用旧版应用迁移为 SQLite")
        }
        let mut connection = Connection::open(database_path).context("无法打开 SQLite 数据库")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 9 {
            bail!("数据库版本较新，请使用新版应用打开")
        }
        if !matches!(version, 0 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9) {
            bail!("不再支持此数据库版本，请先使用旧版应用升级至 SQLite 版本 2")
        }
        if version == 0 {
            if has_json_files {
                bail!("不再支持 JSON/JSONL 工作区，请先使用旧版应用迁移为 SQLite")
            }
            let tables: i64 = connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )?;
            if tables != 0 {
                bail!("数据库缺少版本信息，无法作为新工作区初始化")
            }
        }

        for (up_to, name) in [
            (7, "remote-desk.sqlite3.pre-v7.bak"),
            (8, "remote-desk.sqlite3.pre-v8.bak"),
            (9, "remote-desk.sqlite3.pre-v9.bak"),
        ] {
            if version > 0 && version < up_to {
                let backup = dir.join(name);
                if !backup.exists() {
                    connection
                        .execute("VACUUM INTO ?1", [backup.to_string_lossy().into_owned()])
                        .with_context(|| {
                            format!(
                                "Cannot back up the database before upgrading to version {up_to}"
                            )
                        })?;
                }
            }
        }
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        let transaction = connection.transaction()?;
        if version == 2 {
            transaction.execute_batch("ALTER TABLE servers ADD COLUMN login_path TEXT; ALTER TABLE servers ADD COLUMN login_path_synced_at TEXT;")?;
        }
        if version != 0 && version < 7 {
            add_jump_server_column(&transaction)?;
        }
        let migrated_audits = if version != 0 && version < 6 {
            add_audit_outcome_columns(&transaction)?
        } else {
            false
        };
        transaction.execute_batch(include_str!("schema.sql"))?;
        if migrated_audits {
            transaction.execute_batch(
                "UPDATE audit_entries SET outcome = CASE
                     WHEN success = 1 THEN 'success'
                     WHEN kind = 'security_reject' THEN 'rejected'
                     WHEN kind = 'exec' AND json_valid(response_json)
                          AND coalesce(json_extract(response_json, '$.exit_code'), json_extract(response_json, '$.data.exit_code')) IS NOT NULL
                          AND coalesce(json_extract(response_json, '$.exit_code'), json_extract(response_json, '$.data.exit_code')) != 0 THEN 'nonzero_exit'
                     ELSE 'unknown'
                 END;",
            )?;
        }
        let committed_version = if version == 9 {
            9
        } else if version == 0 || version == 8 {
            8
        } else {
            7
        };
        transaction.pragma_update(None, "user_version", committed_version)?;
        transaction.commit().context("SQLite 初始化提交失败")?;
        if version != 0 && version < 8 {
            crate::migration::migrate(&mut connection, dir)?;
        }
        let current: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if current < 9 {
            let transaction = connection.transaction()?;
            add_server_notes_columns(&transaction)?;
            transaction.pragma_update(None, "user_version", 9)?;
            transaction.commit().context("SQLite v9 备注迁移提交失败")?;
        }
        Ok(Self { connection })
    }
    pub fn servers(&self) -> Result<Vec<Server>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {SERVER_COLUMNS} FROM servers ORDER BY position"
        ))?;
        let rows = statement.query_map([], server_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
    pub fn save_transfer(&self, id: &str, record: &serde_json::Value) -> Result<()> {
        self.connection.execute("INSERT INTO transfer_tasks(id,updated_at,record_json) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET updated_at=excluded.updated_at,record_json=excluded.record_json", params![id, chrono::Utc::now().to_rfc3339(), record.to_string()])?;
        Ok(())
    }
    pub fn transfers(&self) -> Result<Vec<serde_json::Value>> {
        let mut query = self.connection.prepare(
            "SELECT record_json FROM transfer_tasks ORDER BY updated_at DESC LIMIT 1024",
        )?;
        let rows = query.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
    pub fn delete_transfer(&self, id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM transfer_tasks WHERE id=?1", [id])?;
        Ok(())
    }
    pub fn save_tunnel(&self, info: &crate::tunnels::TunnelInfo) -> Result<()> {
        self.connection.execute(
            "INSERT INTO port_forwards(id,created_at,record_json) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET record_json=excluded.record_json",
            params![info.tunnel_id, info.created_at, serde_json::to_string(info)?],
        )?;
        Ok(())
    }
    pub fn tunnel_history(&self) -> Result<Vec<crate::tunnels::TunnelInfo>> {
        let mut statement = self
            .connection
            .prepare("SELECT record_json FROM port_forwards ORDER BY created_at DESC, id DESC")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
    pub fn delete_tunnel(&self, id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM port_forwards WHERE id=?1", [id])?;
        Ok(())
    }
    pub fn tunnel_id_exists(&self, id: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM port_forwards WHERE id=?1)",
            [id],
            |row| row.get::<_, bool>(0),
        )?)
    }
    pub fn transfer_id_exists(&self, id: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM transfer_tasks WHERE id=?1)",
            [id],
            |row| row.get::<_, bool>(0),
        )?)
    }
    pub fn group_id_exists(&self, id: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM transfer_tasks
                WHERE json_extract(record_json,'$.snapshot.group_id')=?1
                   OR json_extract(record_json,'$.operation.transfer_group')=?1)",
            [id],
            |row| row.get::<_, bool>(0),
        )?)
    }
    pub fn delete_audits(&mut self, range: &AuditDeleteRange) -> Result<(usize, Vec<Audit>)> {
        range.validate()?;
        let transaction = self.connection.transaction()?;
        let deleted = transaction.execute(
            "DELETE FROM audit_entries WHERE source='mcp' AND sequence <= ?3 AND julianday(time) >= julianday(?1) AND julianday(time) < julianday(?2)",
            params![range.start_time, range.end_time, range.upper],
        )?;

        let recent = {
            let mut statement = transaction.prepare(&format!(
                "SELECT {AUDIT_COLUMNS} FROM audit_entries WHERE source='mcp' ORDER BY sequence DESC LIMIT 500"
            ))?;
            let mut recent = statement
                .query_map([], audit_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            recent.reverse();
            recent
        };
        transaction.commit()?;
        Ok((deleted, recent))
    }
    pub fn save_server(&mut self, server: &Server) -> Result<()> {
        let transaction = self.connection.transaction()?;
        save_server(&transaction, server)?;
        transaction.commit()?;
        Ok(())
    }
    pub fn update_server_notes(&mut self, id: &str, notes: &str, updated_at: &str) -> Result<()> {
        let updated = self.connection.execute(
            "UPDATE servers SET notes=?1,notes_updated_at=?2 WHERE id=?3",
            params![notes, updated_at, id],
        )?;
        anyhow::ensure!(updated == 1, "Server not found while saving notes");
        Ok(())
    }
    pub fn remove_server(&mut self, id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM servers WHERE id=?1", [id])?;
        Ok(())
    }
    /// Returns `false` when the generated ID collided and the record was not written.
    pub fn insert_audit(&mut self, audit: &Audit) -> Result<bool> {
        insert_audit(&self.connection, audit)
    }
    pub fn recent_audits(&self, limit: u32) -> Result<Vec<Audit>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {AUDIT_COLUMNS} FROM audit_entries WHERE source='mcp' ORDER BY sequence DESC LIMIT ?1"
        ))?;
        let mut audits = statement
            .query_map([limit], audit_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        audits.reverse();
        Ok(audits)
    }
    pub fn audit(&self, id: &str) -> Result<Audit> {
        self.connection
            .query_row(
                &format!("SELECT {AUDIT_COLUMNS} FROM audit_entries WHERE id=?1"),
                [id],
                audit_row,
            )
            .optional()?
            .context("操作记录不存在")
    }
}
fn add_audit_outcome_columns(connection: &Connection) -> Result<bool> {
    let table_exists: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='audit_entries'",
        [],
        |row| row.get(0),
    )?;
    if table_exists == 0 {
        return Ok(false);
    }
    let existing: Vec<String> = {
        let mut statement = connection.prepare("PRAGMA table_info(audit_entries)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        columns
    };
    let mut added = false;
    for (name, definition) in [
        ("outcome", "TEXT NOT NULL DEFAULT 'success'"),
        ("event_kind", "TEXT NOT NULL DEFAULT 'tool_call'"),
        ("reason_code", "TEXT"),
        ("related_id", "TEXT"),
    ] {
        if !existing.iter().any(|column| column == name) {
            connection.execute_batch(&format!(
                "ALTER TABLE audit_entries ADD COLUMN {name} {definition};"
            ))?;
            added = true;
        }
    }
    Ok(added)
}

fn add_jump_server_column(connection: &Connection) -> Result<()> {
    let table_exists: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='servers'",
        [],
        |row| row.get(0),
    )?;
    if table_exists == 0 {
        return Ok(());
    }
    let existing: Vec<String> = {
        let mut statement = connection.prepare("PRAGMA table_info(servers)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        columns
    };
    if !existing.iter().any(|column| column == "jump_server_id") {
        connection.execute_batch(
            "ALTER TABLE servers ADD COLUMN jump_server_id TEXT REFERENCES servers(id) ON DELETE RESTRICT;",
        )?;
    }
    Ok(())
}

fn add_server_notes_columns(connection: &Connection) -> Result<()> {
    let table_exists: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='servers'",
        [],
        |row| row.get(0),
    )?;
    if table_exists == 0 {
        return Ok(());
    }
    let existing: Vec<String> = {
        let mut statement = connection.prepare("PRAGMA table_info(servers)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        columns
    };
    for (name, definition) in [
        ("notes", "TEXT NOT NULL DEFAULT ''"),
        ("notes_updated_at", "TEXT"),
    ] {
        if !existing.iter().any(|column| column == name) {
            connection.execute_batch(&format!(
                "ALTER TABLE servers ADD COLUMN {name} {definition};"
            ))?;
        }
    }
    Ok(())
}

fn server_row(row: &Row<'_>) -> rusqlite::Result<Server> {
    let permissions: Option<String> = row.get(16)?;
    let mcp_permissions = permissions
        .map(|json| {
            serde_json::from_str::<Vec<String>>(&json)
                .map(|mut permissions| {
                    permissions.retain(|permission| permission != "preview_file");
                    permissions
                })
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        16,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
        })
        .transpose()?;
    Ok(Server {
        id: row.get(0)?,
        name: row.get(1)?,
        host: row.get(2)?,
        port: row.get(3)?,
        username: row.get(4)?,
        auth: row.get(5)?,
        key_path: row.get(6)?,
        fingerprint: row.get(7)?,
        group: row.get(8)?,
        color: row.get(9)?,
        enabled: row.get(10)?,
        allow_exec: row.get(11)?,
        allow_write: row.get(12)?,
        allow_terminal: row.get(13)?,
        root: row.get(14)?,
        mcp_enabled: row.get(15)?,
        mcp_permissions,
        login_path: row.get(17)?,
        login_path_synced_at: row.get(18)?,
        jump_server_id: row.get(19)?,
        notes: row.get(20)?,
        notes_updated_at: row.get(21)?,
    })
}
fn audit_row(row: &Row<'_>) -> rusqlite::Result<Audit> {
    let response: Option<String> = row.get(10)?;
    let response = response
        .map(|json| {
            serde_json::from_str(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()?;
    let outcome: String = row.get(11)?;
    let event_kind: String = row.get(12)?;
    Ok(Audit {
        id: row.get(0)?,
        time: row.get(1)?,
        server_id: row.get(2)?,
        server_name: row.get(3)?,
        source: row.get(4)?,
        kind: row.get(5)?,
        detail: row.get(6)?,
        success: row.get(7)?,
        duration_ms: row.get::<_, i64>(8)? as u64,
        summary: row.get(9)?,
        outcome: crate::model::AuditOutcome::from_db(&outcome),
        event_kind: crate::model::AuditEventKind::from_db(&event_kind),
        reason_code: row.get(13)?,
        related_id: row.get(14)?,
        response,
    })
}
fn save_server(connection: &Connection, s: &Server) -> Result<()> {
    let permissions = s
        .mcp_permissions
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    connection.execute("INSERT INTO servers(id,name,host,port,username,auth,key_path,fingerprint,group_name,color,enabled,allow_exec,allow_write,allow_terminal,root,mcp_enabled,mcp_permissions_json,jump_server_id,notes,notes_updated_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
        ON CONFLICT(id) DO UPDATE SET name=excluded.name,host=excluded.host,port=excluded.port,username=excluded.username,auth=excluded.auth,key_path=excluded.key_path,fingerprint=excluded.fingerprint,group_name=excluded.group_name,color=excluded.color,enabled=excluded.enabled,allow_exec=excluded.allow_exec,allow_write=excluded.allow_write,allow_terminal=excluded.allow_terminal,root=excluded.root,mcp_enabled=excluded.mcp_enabled,mcp_permissions_json=excluded.mcp_permissions_json,jump_server_id=excluded.jump_server_id,notes=excluded.notes,notes_updated_at=excluded.notes_updated_at",
        params![s.id,s.name,s.host,s.port,s.username,s.auth,s.key_path,s.fingerprint,s.group,s.color,s.enabled,s.allow_exec,s.allow_write,s.allow_terminal,s.root,s.mcp_enabled,permissions,s.jump_server_id,s.notes,s.notes_updated_at])?;
    connection.execute(
        "UPDATE servers SET login_path=?1,login_path_synced_at=?2 WHERE id=?3",
        params![s.login_path, s.login_path_synced_at, s.id],
    )?;
    Ok(())
}
fn insert_audit(connection: &Connection, a: &Audit) -> Result<bool> {
    let duration_ms = i64::try_from(a.duration_ms).context("操作耗时超出数据库整数范围")?;
    let response = a.response.as_ref().map(serde_json::to_string).transpose()?;
    let inserted = connection.execute("INSERT INTO audit_entries(id,time,server_id,server_name,source,kind,detail,success,duration_ms,summary,response_json,outcome,event_kind,reason_code,related_id)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
        ON CONFLICT(id) DO NOTHING",
        params![a.id,a.time,a.server_id,a.server_name,a.source,a.kind,a.detail,a.success,duration_ms,a.summary,response,a.outcome.as_str(),a.event_kind.as_str(),a.reason_code,a.related_id])?;
    Ok(inserted == 1)
}
