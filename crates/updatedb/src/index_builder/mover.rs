//! Move one indexed file and patch the directories that changed.
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::{fs, path::Path, time::Duration};

use fs_core::{
    config::IndexConfig,
    index_store::{BLOCK_SIZE, block_names, grams, validate},
    platform::path_bytes,
};

use super::{
    BlockEncoder, PostingBatch, PostingWriter, clear_postings, directory_grams::DirectoryGrams,
    incremental, write_block,
};

/// The indexed directory that stores one path.
struct Directory {
    id: i64,
    /// Absolute path prefix used for the directory's trigrams.
    prefix: Vec<u8>,
}

/// State one directory rewrite needs.
struct Patch<'a> {
    encoder: &'a mut BlockEncoder,
    writer: &'a mut PostingWriter,
    codec: &'a mut DirectoryGrams,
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
    let mut patch = Patch {
        encoder: &mut encoder,
        writer: &mut writer,
        codec: &mut codec,
    };

    let source_dir = source.parent().context("source has no parent directory")?;
    let target_dir = target.parent().context("target has no parent directory")?;
    let mut changed = remove_name(
        &transaction,
        &idx.root,
        &stored_root,
        source_dir,
        &file_name(source)?,
        &mut patch,
    )?;
    changed |= add_name(
        &transaction,
        &idx.root,
        &stored_root,
        target_dir,
        &file_name(target)?,
        &mut patch,
    )?;
    if !changed {
        return Ok(false);
    }
    writer.flush(&transaction)?;
    let count = incremental::count_entries(&transaction)?;
    incremental::store_entry_count(&transaction, count)?;
    transaction.commit()?;
    Ok(true)
}

/// Drop one name from an indexed directory.
fn remove_name(
    transaction: &Connection,
    index_root: &Path,
    stored_root: &[u8],
    path: &Path,
    name: &[u8],
    patch: &mut Patch<'_>,
) -> Result<bool> {
    let Some(directory) = directory(transaction, index_root, stored_root, path)? else {
        return Ok(false);
    };
    let mut names = stored_names(transaction, directory.id)?;
    if !names.iter().any(|stored| stored == name) {
        return Ok(false);
    }
    names.retain(|stored| stored != name);
    patch.rewrite(transaction, &directory, names)?;
    Ok(true)
}

/// Add one name to an indexed directory.
fn add_name(
    transaction: &Connection,
    index_root: &Path,
    stored_root: &[u8],
    path: &Path,
    name: &[u8],
    patch: &mut Patch<'_>,
) -> Result<bool> {
    let Some(directory) = directory(transaction, index_root, stored_root, path)? else {
        return Ok(false);
    };
    let mut names = stored_names(transaction, directory.id)?;
    if names.iter().any(|stored| stored == name) {
        return Ok(false);
    }
    names.push(name.to_vec());
    patch.rewrite(transaction, &directory, names)?;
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

/// Names stored for one directory, in block order.
fn stored_names(transaction: &Connection, directory: i64) -> Result<Vec<Vec<u8>>> {
    let mut select = transaction
        .prepare_cached("SELECT data,size,n FROM blocks WHERE directory=? ORDER BY id")?;
    let mut rows = select.query([directory])?;
    let mut names = Vec::new();
    while let Some(row) = rows.next()? {
        let data: Vec<u8> = row.get(0)?;
        let size: i64 = row.get(1)?;
        let n: i64 = row.get(2)?;
        names.extend(block_names(&data, size, n)?);
    }
    Ok(names)
}

impl Patch<'_> {
    /// Replace the entries of one directory and repair its postings.
    fn rewrite(
        &mut self,
        transaction: &Connection,
        directory: &Directory,
        mut names: Vec<Vec<u8>>,
    ) -> Result<()> {
        names.sort_unstable();
        clear_postings(transaction, directory.id, self.codec, self.writer)?;
        transaction.execute("DELETE FROM blocks WHERE directory=?", [directory.id])?;
        let common = grams(&directory.prefix);
        let mut postings = self.writer.directory(&common);
        let mut data = Vec::new();
        let mut count = 0;
        let mut block_ids = Vec::new();
        for name in &names {
            data.extend_from_slice(name);
            data.push(0);
            count += 1;
            if count == BLOCK_SIZE {
                write_block(
                    transaction,
                    directory.id,
                    &data,
                    count,
                    &directory.prefix,
                    &mut postings,
                    self.encoder,
                )?;
                data.clear();
                count = 0;
                block_ids.push(transaction.last_insert_rowid() as u64);
            }
        }
        if count > 0 {
            write_block(
                transaction,
                directory.id,
                &data,
                count,
                &directory.prefix,
                &mut postings,
                self.encoder,
            )?;
            block_ids.push(transaction.last_insert_rowid() as u64);
        }
        if !block_ids.is_empty() {
            for &gram in &common {
                postings.common_blocks(gram, &block_ids);
            }
        }
        postings.finish(transaction, directory.id, self.codec)?;
        Ok(())
    }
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
