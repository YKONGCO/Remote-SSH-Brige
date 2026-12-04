use crate::{config::CREDENTIAL_SERVICE, id};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

const MIGRATION_KEY: &str = "short_id_migration";

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Mapping {
    servers: BTreeMap<String, String>,
    transfers: BTreeMap<String, String>,
    groups: BTreeMap<String, String>,
    tunnels: BTreeMap<String, String>,
}

impl Mapping {
    fn is_empty(&self) -> bool {
        self.servers.is_empty()
            && self.transfers.is_empty()
            && self.groups.is_empty()
            && self.tunnels.is_empty()
    }

    fn server(&self, old: &str) -> Option<&str> {
        self.servers.get(old).map(String::as_str)
    }

    fn transfer(&self, old: &str) -> Option<&str> {
        self.transfers.get(old).map(String::as_str)
    }

    fn group(&self, old: &str) -> Option<&str> {
        self.groups.get(old).map(String::as_str)
    }

    fn tunnel(&self, old: &str) -> Option<&str> {
        self.tunnels.get(old).map(String::as_str)
    }

    fn related(&self, old: &str) -> Option<&str> {
        self.tunnel(old)
            .or_else(|| self.transfer(old))
            .or_else(|| self.group(old))
            .or_else(|| self.server(old))
    }
}

pub(crate) fn migrate(connection: &mut Connection, _dir: &Path) -> Result<()> {
    let mapping = load_or_create(connection)?;
    copy_credentials(&mapping)?;
    let transaction = connection.transaction()?;
    if !mapping.is_empty() {
        apply(&transaction, &mapping)?;
        verify(&transaction)?;
    }
    transaction.execute("DELETE FROM metadata WHERE key=?1", [MIGRATION_KEY])?;
    transaction.pragma_update(None, "user_version", 8)?;
    transaction.commit().context("SQLite v8 迁移提交失败")?;
    Ok(())
}

fn load_or_create(connection: &Connection) -> Result<Mapping> {
    let saved: Option<String> = connection
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [MIGRATION_KEY],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(saved) = saved {
        return Ok(serde_json::from_str(&saved).context("无法读取 ID 迁移状态")?);
    }
    let mapping = build(connection)?;
    connection.execute(
        "INSERT INTO metadata(key,value) VALUES(?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![MIGRATION_KEY, serde_json::to_string(&mapping)?],
    )?;
    Ok(mapping)
}

fn allocate(used: &mut HashSet<String>, old: &str) -> Result<String> {
    let new = if id::is_short_id(old) {
        old.to_owned()
    } else {
        id::generate_unique(|candidate| Ok(used.contains(candidate)))?
    };
    used.insert(new.clone());
    Ok(new)
}

fn build(connection: &Connection) -> Result<Mapping> {
    let mut mapping = Mapping::default();
    let mut used = HashSet::new();

    {
        let mut statement = connection.prepare("SELECT id FROM servers")?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for old in ids {
            let new = allocate(&mut used, &old)?;
            mapping.servers.insert(old, new);
        }
    }

    let transfer_records: Vec<(String, String)> = {
        let mut statement = connection.prepare("SELECT id, record_json FROM transfer_tasks")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut groups = Vec::new();
    for (old, record_json) in &transfer_records {
        let record: Value = serde_json::from_str(record_json).context("传输记录 JSON 无效")?;
        let new = allocate(&mut used, old)?;
        mapping.transfers.insert(old.clone(), new);
        for pointer in ["/snapshot/transfer_id", "/operation/transfer_id"] {
            if let Some(alias) = record.pointer(pointer).and_then(Value::as_str) {
                if alias != old && !id::is_short_id(alias) {
                    used.insert(alias.to_owned());
                    mapping
                        .transfers
                        .insert(alias.to_owned(), mapping.transfers[old].clone());
                }
            }
        }
        for pointer in ["/snapshot/group_id", "/operation/transfer_group"] {
            if let Some(group) = record.pointer(pointer).and_then(Value::as_str) {
                if !group.is_empty()
                    && !id::is_short_id(group)
                    && !groups.contains(&group.to_owned())
                {
                    groups.push(group.to_owned());
                }
            }
        }
    }
    for old in groups {
        let new = allocate(&mut used, &old)?;
        mapping.groups.insert(old, new);
    }

    {
        let mut statement = connection.prepare("SELECT id, record_json FROM port_forwards")?;
        let records = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (old, record_json) in records {
            let record: Value =
                serde_json::from_str(&record_json).context("端口转发记录 JSON 无效")?;
            let new = allocate(&mut used, &old)?;
            if let Some(alias) = record.pointer("/tunnel_id").and_then(Value::as_str) {
                if alias != old && !id::is_short_id(alias) {
                    used.insert(alias.to_owned());
                    mapping.tunnels.insert(alias.to_owned(), new.clone());
                }
            }
            mapping.tunnels.insert(old, new);
        }
    }

    Ok(mapping)
}

fn copy_credentials(mapping: &Mapping) -> Result<()> {
    for (old, new) in &mapping.servers {
        if old == new {
            continue;
        }
        let entry = keyring::Entry::new(CREDENTIAL_SERVICE, old)
            .context("无法访问系统凭据存储以迁移 SSH 凭据")?;
        let password = match entry.get_password() {
            Ok(password) => password,
            Err(keyring::Error::NoEntry) => continue,
            Err(error) => return Err(error.into()),
        };
        let migrated = keyring::Entry::new(CREDENTIAL_SERVICE, new)?;
        migrated
            .set_password(&password)
            .context("无法写入迁移后的 SSH 凭据")?;
        let verified = migrated
            .get_password()
            .context("无法验证迁移后的 SSH 凭据")?;
        ensure!(verified == password, "迁移后的 SSH 凭据验证失败");
    }
    Ok(())
}

fn apply(transaction: &Transaction<'_>, mapping: &Mapping) -> Result<()> {
    transaction.execute_batch("PRAGMA defer_foreign_keys=ON;")?;

    for (old, new) in &mapping.servers {
        transaction.execute(
            "UPDATE servers SET id=?1 WHERE id=?2",
            params![format!("mig_{new}"), old],
        )?;
    }
    for (old, new) in &mapping.servers {
        transaction.execute(
            "UPDATE servers SET jump_server_id=?1 WHERE jump_server_id=?2",
            params![new, old],
        )?;
    }
    for new in mapping.servers.values() {
        transaction.execute(
            "UPDATE servers SET id=?1 WHERE id=?2",
            params![new, format!("mig_{new}")],
        )?;
    }

    let transfers: Vec<(String, String, String)> = {
        let mut statement =
            transaction.prepare("SELECT id,updated_at,record_json FROM transfer_tasks")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    transaction.execute("DELETE FROM transfer_tasks", [])?;
    for (old, updated_at, record_json) in transfers {
        let mut record: Value = serde_json::from_str(&record_json).context("传输记录 JSON 无效")?;
        transform_transfer(&mut record, &old, mapping)?;
        let new = mapping.transfer(&old).context("传输任务缺少 ID 映射")?;
        transaction.execute(
            "INSERT INTO transfer_tasks(id,updated_at,record_json) VALUES(?1,?2,?3)",
            params![new, updated_at, record.to_string()],
        )?;
    }

    let tunnels: Vec<(String, String, String)> = {
        let mut statement =
            transaction.prepare("SELECT id,created_at,record_json FROM port_forwards")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    transaction.execute("DELETE FROM port_forwards", [])?;
    for (old, created_at, record_json) in tunnels {
        let mut record: Value =
            serde_json::from_str(&record_json).context("端口转发记录 JSON 无效")?;
        replace(&mut record, "/tunnel_id", |value| mapping.tunnel(value));
        replace(&mut record, "/server_id", |value| mapping.server(value));
        let new = mapping.tunnel(&old).context("端口转发缺少 ID 映射")?;
        transaction.execute(
            "INSERT INTO port_forwards(id,created_at,record_json) VALUES(?1,?2,?3)",
            params![new, created_at, record.to_string()],
        )?;
    }

    let audits: Vec<(i64, String, Option<String>)> = {
        let mut statement =
            transaction.prepare("SELECT sequence,server_id,related_id FROM audit_entries")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (sequence, server_id, related_id) in audits {
        let server = mapping.server(&server_id).unwrap_or(&server_id).to_owned();
        let related = related_id
            .as_deref()
            .and_then(|value| mapping.related(value))
            .map(str::to_owned)
            .or(related_id);
        transaction.execute(
            "UPDATE audit_entries SET server_id=?1,related_id=?2 WHERE sequence=?3",
            params![server, related, sequence],
        )?;
    }
    Ok(())
}

fn replace<'a>(value: &mut Value, pointer: &str, lookup: impl Fn(&str) -> Option<&'a str>) {
    if let Some(old) = value.pointer(pointer).and_then(Value::as_str) {
        if let Some(new) = lookup(old) {
            *value
                .pointer_mut(pointer)
                .expect("JSON pointer was just read") = json!(new);
        }
    }
}

fn transform_transfer(record: &mut Value, row_id: &str, mapping: &Mapping) -> Result<()> {
    let old_transfer = record
        .pointer("/snapshot/transfer_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(row_id)
        .to_owned();
    let temp_file_id = old_transfer.clone();

    replace(record, "/snapshot/transfer_id", |value| {
        mapping.transfer(value)
    });
    replace(record, "/snapshot/server_id", |value| mapping.server(value));
    replace(record, "/snapshot/group_id", |value| mapping.group(value));
    replace(record, "/operation/server_id", |value| {
        mapping.server(value)
    });
    replace(record, "/operation/transfer_id", |value| {
        mapping.transfer(value)
    });
    replace(record, "/operation/transfer_group", |value| {
        mapping.group(value)
    });
    replace(record, "/server/id", |value| mapping.server(value));
    replace(record, "/server/jump_server_id", |value| {
        mapping.server(value)
    });
    replace(record, "/checkpoint/temp_file_id", |value| {
        mapping.transfer(value)
    });

    if record
        .pointer("/checkpoint/temp_file_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .is_empty()
    {
        record["checkpoint"]["temp_file_id"] = json!(temp_file_id);
    }

    if let Some(identity) = record.pointer("/route_identity").and_then(Value::as_str) {
        let migrated = patch_route_identity(identity, &mapping.servers);
        if migrated != identity {
            record["route_identity"] = json!(migrated);
        }
    }
    Ok(())
}

fn patch_route_identity(identity: &str, servers: &BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = identity.split('\0').map(str::to_owned).collect();
    if parts.first().map(String::as_str) != Some("v1") {
        return identity.to_owned();
    }
    let Ok(hops) = parts
        .get(1)
        .map(String::as_str)
        .unwrap_or_default()
        .parse::<usize>()
    else {
        return identity.to_owned();
    };
    if parts.len() < 2 + hops * 8 {
        return identity.to_owned();
    }
    for hop in 0..hops {
        let base = 2 + hop * 8;
        if let Some(new) = servers.get(&parts[base]) {
            parts[base] = new.clone();
        }
        if let Some(new) = servers.get(&parts[base + 7]) {
            parts[base + 7] = new.clone();
        }
    }
    parts.join("\0")
}

fn verify(transaction: &Transaction<'_>) -> Result<()> {
    let mut statement = transaction.prepare("PRAGMA foreign_key_check")?;
    let violations = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(violations.is_empty(), "迁移后外键校验失败: {violations:?}");

    let mut statement = transaction.prepare("SELECT id FROM servers")?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for value in ids {
        ensure!(id::is_short_id(&value), "迁移后服务器 ID 格式无效: {value}");
    }
    Ok(())
}
