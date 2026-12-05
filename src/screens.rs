use crate::vault::{self, Kind, Vault};
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use std::collections::BTreeSet;

fn mounts(db: &Connection, screen: Option<&str>) -> Result<Vec<(String, String, String)>> {
    let mut query = db.prepare(
        "SELECT screen,path,mode FROM mounts WHERE ?1 IS NULL OR screen=?1 ORDER BY path",
    )?;
    let rows = query.query_map([screen], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn remap(db: &Connection, from: &str, to: &str) -> Result<()> {
    let changes: Vec<_> = mounts(db, None)?
        .into_iter()
        .filter(|(_, path, _)| vault::inside(path, from))
        .collect();
    for (screen, path, _) in &changes {
        db.execute(
            "DELETE FROM mounts WHERE screen=? AND path=?",
            params![screen, path],
        )?;
    }
    for (screen, path, mode) in changes {
        db.execute(
            "INSERT INTO mounts VALUES(?,?,?) ON CONFLICT(screen,path) DO UPDATE SET mode=max(mounts.mode,excluded.mode)",
            params![screen, vault::remap(&path, from, to), mode],
        )?;
    }
    Ok(())
}

pub fn command(
    vault: &Vault,
    db: &Connection,
    args: &[String],
) -> Result<(&'static str, Vec<String>, Vec<String>)> {
    match args {
        [] => {
            let mut statement = db.prepare("SELECT name FROM screens ORDER BY name")?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(("screen", names, Vec::new()))
        }
        [verb, name, edits @ ..] if verb == "set" && !edits.is_empty() => {
            if name.is_empty() {
                bail!("屏名不能为空");
            }
            db.execute("INSERT OR IGNORE INTO screens VALUES(?)", [name])?;
            let mut paths = Vec::new();
            for edit in edits {
                let (requested, mode) = if let Some(path) = edit.strip_prefix('+') {
                    (path, "add")
                } else if let Some(path) = edit.strip_prefix('-') {
                    (path, "remove")
                } else if let Some(path) = edit.strip_prefix("open:") {
                    (path, "open")
                } else if let Some(path) = edit.strip_prefix("min:") {
                    (path, "min")
                } else {
                    bail!("屏挂载需要 +路径、-路径、open:路径或 min:路径");
                };
                let path = vault::path(requested)?;
                if mode == "remove" {
                    db.execute(
                        "DELETE FROM mounts WHERE screen=? AND path=?",
                        params![name, path],
                    )?;
                } else {
                    if matches!(vault.kind(&path), Kind::Missing | Kind::Protected) {
                        bail!("挂载路径不存在或受保护");
                    }
                    if mode == "add" {
                        db.execute(
                            "INSERT OR IGNORE INTO mounts VALUES(?,?,'open')",
                            params![name, path],
                        )?;
                    } else {
                        db.execute(
                            "INSERT INTO mounts VALUES(?,?,?) ON CONFLICT(screen,path) DO UPDATE SET mode=excluded.mode",
                            params![name, path, mode],
                        )?;
                    }
                }
                paths.push(path);
            }
            Ok(("screen set", vec![name.clone()], paths))
        }
        [verb, name] if verb == "rm" => {
            if db.execute("DELETE FROM screens WHERE name=?", [name])? == 0 {
                bail!("屏不存在");
            }
            Ok(("screen rm", vec![name.clone()], Vec::new()))
        }
        [name] => {
            let found: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM screens WHERE name=?)",
                [name],
                |row| row.get(0),
            )?;
            if !found {
                bail!("屏不存在");
            }
            let (lines, paths) = view(vault, name, mounts(db, Some(name))?)?;
            Ok(("screen view", lines, paths))
        }
        _ => bail!("用法 colo screen [NAME | set NAME EDIT... | rm NAME]"),
    }
}

fn links(vault: &Vault, parents: &[String], children: &[String]) -> Result<BTreeSet<String>> {
    let mut result = BTreeSet::new();
    result.extend(
        children
            .iter()
            .filter(|child| vault.kind(child) == Kind::Jump)
            .cloned(),
    );
    for parent in parents {
        result.extend(
            vault
                .children(parent)?
                .into_iter()
                .filter(|child| vault.kind(child) == Kind::Jump),
        );
    }
    Ok(result)
}

fn view(
    vault: &Vault,
    name: &str,
    mounts: Vec<(String, String, String)>,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut lines = vec![name.to_owned()];
    let mut paths = Vec::new();
    for (_, mounted, mode) in mounts {
        lines.push(format!("[{mode}] {}", vault.describe(&mounted)));
        paths.push(mounted.clone());
        let parents = vault::ancestors(&mounted);
        if !parents.is_empty() {
            lines.push(format!("  继承 {}", parents.join(" > ")));
            paths.extend(parents.iter().cloned());
        }
        let children = vault.children(&mounted)?;
        if mode == "open" {
            for child in &children {
                paths.push(child.clone());
                if vault.kind(child) != Kind::Jump {
                    lines.push(format!("  {}", vault.describe(child)));
                }
            }
        }
        let mut initial = links(vault, &parents, &children)?;
        if vault.kind(&mounted) == Kind::Jump {
            initial.insert(mounted.clone());
        }
        let mut pending: Vec<_> = initial
            .into_iter()
            .rev()
            .map(|link| {
                let visited = if link == mounted {
                    Vec::new()
                } else {
                    vec![mounted.clone()]
                };
                (link, visited, 1)
            })
            .collect();
        let mut expanded = BTreeSet::new();
        while let Some((link, mut visited, level)) = pending.pop() {
            let indent = "  ".repeat(level);
            if visited.contains(&link) {
                lines.push(format!("{indent}{} [循环]", vault.describe(&link)));
                continue;
            }
            if !expanded.insert(link.clone()) {
                continue;
            }
            paths.push(link.clone());
            let Ok(target) = vault.jump_target(&link) else {
                lines.push(format!("{indent}{}", vault.describe(&link)));
                continue;
            };
            let cycle = target == link || visited.contains(&target);
            lines.push(format!(
                "{indent}{}{}",
                vault.describe(&link),
                if cycle { " [循环]" } else { "" }
            ));
            paths.push(target.clone());
            let kind = vault.kind(&target);
            if cycle || matches!(kind, Kind::Missing | Kind::Protected) {
                continue;
            }
            let inherited = vault::ancestors(&target);
            if !inherited.is_empty() {
                lines.push(format!("{indent}  继承 {}", inherited.join(" > ")));
            }
            let previous = vault::ancestors(&link);
            let parents: Vec<_> = inherited
                .into_iter()
                .filter(|path| !previous.contains(path))
                .collect();
            let mut next = links(vault, &parents, &vault.children(&target)?)?;
            if kind == Kind::Jump {
                next.insert(target.clone());
            }
            visited.extend([link, target]);
            pending.extend(
                next.into_iter()
                    .rev()
                    .map(|link| (link, visited.clone(), level + 1)),
            );
        }
    }
    Ok((lines, paths))
}
