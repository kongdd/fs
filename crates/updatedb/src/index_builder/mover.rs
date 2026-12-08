//! Move one indexed file and patch the directories that changed.
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::{fs, path::Path, time::Duration};

use fs_core::{
    config::IndexConfig,
    index_store::validate,
    platform::path_bytes,
};

use super::{
    BlockEncoder, PostingBatch, PostingWriter,
    block_diff::{NameChanges, patch_directory},
    directory_grams::DirectoryGrams,
    incremental,
};

/// The indexed directory that stores one path.
struct Directory {
    id: i64,
    /// Absolute path prefix used for the directory's trigrams.
    prefix: Vec<u8>,
}

/// Patch the index after one file moved from `source` to `target`.
///
/// Only the two parent directories change: the old name leaves its directory
/// and the new name enters the other one. Directory stamps stay untouched, so
/// the next incremental update rereads both directories and reconciles
/// whatever else changed on disk in the meantime.
pub fn move_entry(idx: &IndexConfig, source: &Path, target: &Path) -> Result<bool> {
    let mut connection = Connection::open(&idx.database)
        .with_context(|| format!("cannot open index {}", idx.database.display()))?;
    connection.busy_timeout(Duration::from_secs(30))?;
    let transaction = connection.transaction()?;
    validate(&transaction)?;
    let stored_root: Vec<u8> = transaction
        .query_row("SELECT value FROM meta WHERE key='root'", [], |row| {
            row.get(0)
        })
        .context("corrupt index: missing root")?;
    let mut encoder = BlockEncoder::new()?;
    let mut writer = PostingWriter::Update(PostingBatch::default());
    let mut codec = DirectoryGrams::new(&transaction)?;
    let source_name = file_name(source)?;
    let target_name = file_name(target)?;
    let source_dir = source.parent().context("source has no parent directory")?;
    let target_dir = target.parent().context("target has no parent directory")?;
    let source_dir = directory(&transaction, &idx.root, &stored_root, source_dir)?;
    let target_dir = directory(&transaction, &idx.root, &stored_root, target_dir)?;
    let mut patch = |directory: &Directory, remove, add| {
        patch_directory(
            &transaction,
            directory.id,
            &directory.prefix,
            NameChanges::Move { remove, add },
            &mut writer,
            &mut codec,
            &mut encoder,
        )
    };
    let changed = match (source_dir, target_dir) {
        (Some(source), Some(target)) if source.id == target.id => {
            patch(&source, Some(source_name), Some(target_name))?
        }
        (source, target) => {
            let mut changed = false;
            if let Some(source) = source {
                changed |= patch(&source, Some(source_name), None)?;
            }
            if let Some(target) = target {
                changed |= patch(&target, None, Some(target_name))?;
            }
            changed
        }
    };
    if !changed {
        return Ok(false);
    }
    writer.flush(&transaction)?;
    let count = incremental::count_entries(&transaction)?;
    incremental::store_entry_count(&transaction, count)?;
    transaction.commit()?;
    Ok(true)
}

/// The indexed directory that stores `path`, or `None` when it is not indexed.
fn directory(
    transaction: &Connection,
    index_root: &Path,
    stored_root: &[u8],
    path: &Path,
) -> Result<Option<Directory>> {
    let Some(relative) = relative_path(index_root, path) else {
        return Ok(None);
    };
    let id: Option<i64> = transaction
        .query_row(
            "SELECT id FROM directories WHERE path=?",
            [&relative],
            |row| row.get(0),
        )
        .optional()?;
    let Some(id) = id else {
        return Ok(None);
    };
    let mut prefix = stored_root.to_vec();
    if !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    prefix.extend_from_slice(&relative);
    if !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    Ok(Some(Directory { id, prefix }))
}

/// Path of `directory` inside the index root, or `None` when it lies outside.
///
/// Resolve parent directories, not the moved entry, which may itself be a symlink.
fn relative_path(index_root: &Path, directory: &Path) -> Option<Vec<u8>> {
    let root = fs::canonicalize(index_root).ok()?;
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    let directory = fs::canonicalize(directory).ok()?;
    directory
        .strip_prefix(&root)
        .ok()
        .map(|relative| path_bytes(relative).into_owned())
}

fn file_name(path: &Path) -> Result<Vec<u8>> {
    Ok(path
        .file_name()
        .context("path has no file name")?
        .as_encoded_bytes()
        .to_vec())
}

#[cfg(all(test, unix))]
#[path = "../../../../tests/unit/updatedb/mover.rs"]
mod tests;
