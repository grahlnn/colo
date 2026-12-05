use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Batch, Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, host TEXT NOT NULL, scope TEXT NOT NULL, started_at TEXT, ended_at TEXT);
CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id), ts TEXT, role TEXT NOT NULL, content TEXT NOT NULL, is_compaction INTEGER NOT NULL CHECK(is_compaction IN (0,1)));
CREATE TABLE IF NOT EXISTS event_details(event_id INTEGER PRIMARY KEY REFERENCES events(id), scope TEXT NOT NULL, payload TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS event_details_scope ON event_details(scope);
CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(content, content='events', content_rowid='id', tokenize='trigram');
CREATE TRIGGER IF NOT EXISTS events_insert AFTER INSERT ON events BEGIN
  INSERT INTO events_fts(rowid,content) VALUES(NEW.id,NEW.content);
END;
CREATE TABLE IF NOT EXISTS screens(name TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS mounts(screen TEXT NOT NULL REFERENCES screens(name) ON DELETE CASCADE, path TEXT NOT NULL, mode TEXT NOT NULL CHECK(mode IN ('open','min')), PRIMARY KEY(screen,path));
CREATE TABLE IF NOT EXISTS activity(tick INTEGER PRIMARY KEY, operation TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS subjects(tick INTEGER NOT NULL REFERENCES activity(tick), kind TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY(tick,kind,value));
";

pub fn open(home: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        home.join("events.db"),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA foreign_keys=ON;")?;
    db.execute_batch(SCHEMA)?;
    Ok(db)
}

pub fn activity(
    db: &Connection,
    command: &str,
    paths: &[String],
    queries: &[String],
    ids: &[String],
) -> Result<()> {
    db.execute("INSERT INTO activity(operation) VALUES(?)", [command])?;
    let tick = db.last_insert_rowid();
    let mut insert = db.prepare("INSERT INTO subjects(tick,kind,value) VALUES(?,?,?)")?;
    for (kind, values) in [("path", paths), ("query", queries), ("record", ids)] {
        for value in values
            .iter()
            .filter(|value| !value.is_empty())
            .collect::<BTreeSet<_>>()
        {
            insert.execute(params![tick, kind, value])?;
        }
    }
    Ok(())
}

pub fn retirement(
    db: &Connection,
    path: &str,
    reason: &str,
    entries: Vec<Value>,
) -> Result<String> {
    let time: String = db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
        row.get(0)
    })?;
    db.execute(
        "INSERT INTO sessions VALUES('colo:retirements','colo',?,?,?)
         ON CONFLICT(id) DO UPDATE SET ended_at=max(sessions.ended_at,excluded.ended_at)",
        params![path, time, time],
    )?;
    let mut content = reason.to_owned();
    for entry in &entries {
        content.push('\n');
        content.push_str(entry["path"].as_str().unwrap_or_default());
        content.push('\n');
        if let Some(text) = entry["text"].as_str() {
            content.push_str(text);
        }
    }
    db.execute(
        "INSERT INTO events(session_id,ts,role,content,is_compaction) VALUES('colo:retirements',?,'retirement',?,0)",
        params![time, content],
    )?;
    let id = db.last_insert_rowid();
    db.execute(
        "INSERT INTO event_details VALUES(?,?,?)",
        params![
            id,
            path,
            json!({"reason": reason, "entries": entries}).to_string()
        ],
    )?;
    Ok(format!("r{id}"))
}

pub fn find(db: &Connection, query: &str, scope: Option<&str>) -> Result<Vec<Value>> {
    let prefix = scope.map(|path| format!("{}/", path.trim_end_matches('/')));
    let (from, condition, needle) = if query.chars().count() >= 3 && !query.contains('\0') {
        (
            "events_fts JOIN events e ON e.id=events_fts.rowid",
            "events_fts MATCH ?1",
            format!("\"{}\"", query.replace('"', "\"\"")),
        )
    } else {
        (
            "events e",
            "instr(lower(e.content),lower(?1))>0",
            query.to_owned(),
        )
    };
    let mut statement = db.prepare(&format!(
        "SELECT e.id,d.scope,e.role,e.content FROM {from} JOIN event_details d ON e.id=d.event_id
         WHERE {condition} AND (?2 IS NULL OR d.scope=?2 OR substr(d.scope,1,length(?3))=?3)
         ORDER BY e.id"
    ))?;
    let rows = statement.query_map(params![needle, scope, prefix], |row| {
        Ok(json!({
            "source": "db", "id": format!("r{}", row.get::<_, i64>(0)?),
            "scope": row.get::<_, String>(1)?, "role": row.get::<_, String>(2)?,
            "match": row.get::<_, String>(3)?,
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get(db: &Connection, id: &str) -> Result<Value> {
    let number = id
        .strip_prefix('r')
        .context("记录编号须为 r 加数字")?
        .parse::<i64>()?;
    let (record, payload) = db
        .query_row(
            "SELECT e.session_id,e.ts,e.role,e.content,e.is_compaction,s.host,d.scope,d.payload
         FROM events e JOIN sessions s ON s.id=e.session_id JOIN event_details d ON d.event_id=e.id
         WHERE e.id=?",
            [number],
            |row| {
                let record = json!({
                    "id": format!("r{number}"), "session_id": row.get::<_, String>(0)?,
                    "ts": row.get::<_, Option<String>>(1)?, "role": row.get::<_, String>(2)?,
                    "content": row.get::<_, String>(3)?, "is_compaction": row.get::<_, bool>(4)?,
                    "host": row.get::<_, String>(5)?, "scope": row.get::<_, String>(6)?,
                });
                Ok((record, row.get::<_, String>(7)?))
            },
        )
        .optional()?
        .with_context(|| format!("记录 {id} 不存在"))?;
    let mut record = record;
    record["payload"] = serde_json::from_str(&payload).unwrap_or_else(|_| json!(payload));
    record["tools"] = json!(evidence_tools(db, number)?);
    Ok(record)
}

fn evidence_tools(db: &Connection, id: i64) -> Result<Vec<Value>> {
    let count: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN ('tool_refs','tool_calls')",
        [], |row| row.get(0),
    )?;
    if count != 2 {
        return Ok(Vec::new());
    }
    let mut keys = db.prepare(
        "SELECT DISTINCT session_id,call_key FROM tool_refs WHERE event_id=? ORDER BY call_key",
    )?;
    let mut details = db.prepare(
        "SELECT r.event_id,r.tool_call_id,c.tool_name,c.args,r.output,r.exit_code
         FROM tool_refs r LEFT JOIN tool_calls c ON c.id=r.tool_call_id
         WHERE r.session_id=? AND r.call_key=? ORDER BY r.event_id,r.position",
    )?;
    let mut groups = Vec::new();
    let mut keys = keys.query([id])?;
    while let Some(key) = keys.next()? {
        let mut rows =
            details.query(params![key.get::<_, String>(0)?, key.get::<_, String>(1)?])?;
        let mut calls = Vec::new();
        let mut results = Vec::new();
        while let Some(row) = rows.next()? {
            let id = format!("r{}", row.get::<_, i64>(0)?);
            if row.get::<_, Option<i64>>(1)?.is_some() {
                calls.push(json!({"id": id, "name": row.get::<_, String>(2)?, "args": row.get::<_, String>(3)?}));
            } else {
                results.push(json!({"id": id, "output": row.get::<_, Option<String>>(4)?, "exit_code": row.get::<_, Option<i64>>(5)?}));
            }
        }
        groups.push(json!({"calls": calls, "results": results}));
    }
    Ok(groups)
}

fn sql_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => json!(n),
        ValueRef::Real(n) => json!(n),
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => json!(text),
            Err(_) => json!({"base64": STANDARD.encode(bytes)}),
        },
        ValueRef::Blob(bytes) => json!({"base64": STANDARD.encode(bytes)}),
    }
}

fn authorize(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read { .. } | AuthAction::Select | AuthAction::Recursive => {
            Authorization::Allow
        }
        AuthAction::Function { function_name }
            if !["load_extension", "fts3_tokenizer", "readfile", "writefile"]
                .contains(&function_name) =>
        {
            Authorization::Allow
        }
        AuthAction::Pragma {
            pragma_name: "data_version",
            pragma_value: None,
        } => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

pub fn sql(home: &Path, sql: &str) -> Result<Value> {
    if sql.contains('\0') {
        bail!("SQL 含无效字符");
    }
    let db = Connection::open_with_flags(
        home.join("events.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; SELECT rowid FROM events_fts LIMIT 0;")?;
    db.authorizer(Some(authorize))?;
    let mut batch = Batch::new(&db, sql);
    let mut statement = batch.next()?.context("缺少 SQL 查询")?;
    if !statement.readonly() || batch.next()?.is_some() {
        bail!("只支持一条只读 SQL 查询");
    }
    let columns: Vec<_> = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut rows = statement.query([])?;
    let mut values = Vec::new();
    while let Some(row) = rows.next()? {
        let row = (0..columns.len())
            .map(|index| row.get_ref(index).map(sql_value))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        values.push(row);
    }
    Ok(json!({"columns": columns, "rows": values}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_trigram_and_full_readonly_queries() -> Result<()> {
        let home = tempfile::tempdir()?;
        let db = open(home.path())?;
        let id = retirement(&db, "/清单", "入口指示牌 items[0]", vec![])?;
        assert_eq!(id, "r1");
        assert_eq!(find(&db, "指示牌", Some("/清单"))?[0]["id"], "r1");
        assert_eq!(find(&db, "项", None)?.len(), 0);
        let value = sql(
            home.path(),
            "SELECT count(*) FROM events_fts WHERE events_fts MATCH 'items'",
        )?;
        assert_eq!(value["rows"], json!([[1]]));
        assert!(sql(home.path(), "SELECT 1; DELETE FROM events").is_err());
        assert!(sql(home.path(), "DELETE FROM events").is_err());
        Ok(())
    }
}
