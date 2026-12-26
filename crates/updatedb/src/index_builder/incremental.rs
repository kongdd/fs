//! Directory snapshots and filter pruning; postings are streamed only when pruning.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use super::{os_string, pack, path_starts_with, same_path, unpack};

pub(super) struct StoredDirectory {
    pub id: i64,
    pub stamp: Vec<u8>,
    pub children: Vec<OsString>,
}

#[derive(Default)]
pub(super) struct DirectorySnapshot {
    pub directories: HashMap<Vec<u8>, StoredDirectory>,
}

impl DirectorySnapshot {
    /// Apply added directory-name and path exclusions to the stored tree, without
    /// visiting excluded subtrees. Rewrite each affected global posting once,
    /// not once per removed directory. Only surviving parents need a readdir
    /// to remove excluded child markers from their own filename blocks.
    pub fn prune_ignored(
        &mut self,
        connection: &Connection,
        names: &HashSet<OsString>,
        root: &Path,
        paths: &[PathBuf],
    ) -> Result<HashSet<i64>> {
        let names_bytes: HashSet<_> = names.iter().map(|name| name.as_encoded_bytes()).collect();
        let mut removed = HashSet::new();
        let mut parents = HashSet::new();
        for (path, directory) in &self.directories {
            let absolute = root.join(os_string(path.clone())?);
            let ignored = !path.is_empty()
                && (path
                    .split(|&byte| byte == b'/')
                    .any(|part| names_bytes.contains(part))
                    || paths
                        .iter()
                        .any(|blocked| path_starts_with(&absolute, blocked)));
            if ignored {
                removed.insert(directory.id);
            } else if directory.children.iter().any(|name| names.contains(name))
                || paths.iter().any(|blocked| {
                    blocked
                        .parent()
                        .is_some_and(|parent| same_path(parent, &absolute))
                })
            {
                parents.insert(directory.id);
            }
        }
        self.directories
            .retain(|_, directory| !removed.contains(&directory.id));
        if removed.is_empty() {
            return Ok(parents);
        }
        connection
            .execute_batch("CREATE TEMP TABLE ignored_directories(id INTEGER PRIMARY KEY);")?;
        {
            let mut insert =
                connection.prepare("INSERT INTO temp.ignored_directories VALUES (?)")?;
            for id in removed {
                insert.execute([id])?;
            }
        }
        let blocks = connection.prepare(
            "SELECT id FROM blocks WHERE directory IN (SELECT id FROM temp.ignored_directories)",
        )?.query_map([], |row| row.get::<_, i64>(0).map(|id| id as u64))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        if !blocks.is_empty() {
            let mut select = connection.prepare("SELECT gram,data FROM postings ORDER BY gram")?;
            let mut rows = select.query([])?;
            let mut update = connection.prepare("UPDATE postings SET data=?,n=? WHERE gram=?")?;
            let mut delete = connection.prepare("DELETE FROM postings WHERE gram=?")?;
            while let Some(row) = rows.next()? {
                let gram: i64 = row.get(0)?;
                let mut ids = unpack(row.get_ref(1)?.as_blob()?)?;
                let before = ids.len();
                ids.retain(|id| !blocks.contains(id));
                if ids.len() == before {
                    continue;
                }
                if ids.is_empty() {
                    delete.execute([gram])?;
                } else {
                    update.execute(params![pack(&ids), ids.len() as i64, gram])?;
                }
            }
        }
        connection.execute_batch(
            "DELETE FROM blocks WHERE directory IN (SELECT id FROM temp.ignored_directories);
             DELETE FROM children WHERE directory IN (SELECT id FROM temp.ignored_directories);
             DELETE FROM directory_grams WHERE directory IN (SELECT id FROM temp.ignored_directories);
             DELETE FROM directories WHERE id IN (SELECT id FROM temp.ignored_directories);
             DROP TABLE temp.ignored_directories;",
        )?;
        Ok(parents)
    }

    pub fn load(connection: &Connection, mut scope: &[u8]) -> Result<Self> {
        while let Some(parent) = scope.strip_suffix(b"/") {
            scope = parent;
        }
        let mut lower = scope.to_vec();
        lower.push(b'/');
        let mut upper = lower.clone();
        *upper.last_mut().unwrap() = b'0';
        // BLOB ranges are component-safe, including non-UTF-8 names. Empty scope
        // is the root; avoid an OR/range lookup for this common full-update case.
        let condition = if scope.is_empty() {
            ""
        } else {
            " WHERE d.path=?1 OR (d.path>=?2 AND d.path<?3)"
        };
        // Merge the two primary-key scans by directory ID. Child markers must
        // survive even when the child itself was unreadable and has no row.
        let mut directories = connection.prepare(&format!(
            "SELECT d.id,d.path,d.stamp FROM directories d{condition} ORDER BY d.id"
        ))?;
        let mut children = if scope.is_empty() {
            connection.prepare("SELECT directory,name FROM children ORDER BY directory,name")?
        } else {
            connection.prepare(&format!(
                "SELECT directory,name FROM children
                 WHERE directory IN (SELECT d.id FROM directories d{condition})
                 ORDER BY directory,name"
            ))?
        };
        let bounds = params![scope, &lower, &upper];
        let args = if scope.is_empty() { &[][..] } else { bounds };
        let mut rows = directories.query(args)?;
        let mut children = children.query(args)?;
        let mut child = children.next()?;
        let mut snapshot = Self::default();
        if scope.is_empty() {
            let count: i64 =
                connection.query_row("SELECT count(*) FROM directories", [], |r| r.get(0))?;
            snapshot.directories.reserve(usize::try_from(count)?);
        }
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            let mut names = Vec::new();
            while let Some(entry) = child {
                let parent: i64 = entry.get(0)?;
                if parent > id {
                    break;
                }
                if parent == id {
                    names.push(os_string(entry.get(1)?)?);
                }
                child = children.next()?;
            }
            snapshot.directories.insert(
                row.get(1)?,
                StoredDirectory {
                    id,
                    stamp: row.get(2)?,
                    children: names,
                },
            );
        }
        Ok(snapshot)
    }
}

// Optional, backward-compatible metadata. Invalidation triggers also protect
// this count when an older fs binary or another SQLite writer updates blocks.
const COUNT_KEY: &str = "entry_count";

pub(super) fn cached_entry_count(connection: &Connection) -> Result<Option<u64>> {
    let value: Option<Vec<u8>> = connection
        .query_row(
            "SELECT value FROM meta WHERE key=? AND
             (SELECT COUNT(*) FROM sqlite_schema WHERE type='trigger' AND name IN
              ('fs_count_insert','fs_count_delete','fs_count_update'))=3",
            [COUNT_KEY],
            |row| row.get(0),
        )
        .optional()?;
    value
        .map(|bytes| {
            let bytes: [u8; 8] = bytes
                .try_into()
                .ok()
                .context("corrupt cached entry count")?;
            Ok(u64::from_le_bytes(bytes))
        })
        .transpose()
}

pub(super) fn count_entries(connection: &Connection) -> Result<u64> {
    let count: i64 = connection.query_row("SELECT COALESCE(SUM(n),0) FROM blocks", [], |row| {
        row.get(0)
    })?;
    u64::try_from(count).context("negative entry count")
}

pub(super) fn store_entry_count(connection: &Connection, count: u64) -> Result<()> {
    // Installed only on an actual update/initialization. A no-op update of an
    // older DB remains read-only, even when its count is not cached yet.
    connection.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS fs_count_insert AFTER INSERT ON blocks BEGIN
             DELETE FROM meta WHERE key='entry_count'; END;
         CREATE TRIGGER IF NOT EXISTS fs_count_delete AFTER DELETE ON blocks BEGIN
             DELETE FROM meta WHERE key='entry_count'; END;
         CREATE TRIGGER IF NOT EXISTS fs_count_update AFTER UPDATE OF n ON blocks BEGIN
             DELETE FROM meta WHERE key='entry_count'; END;",
    )?;
    connection.execute(
        "INSERT INTO meta(key,value) VALUES (?,?)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![COUNT_KEY, count.to_le_bytes().as_slice()],
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/updatedb/incremental.rs"]
mod tests;
