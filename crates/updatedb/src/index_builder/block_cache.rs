//! Optional, lossless update-only name snapshots for large directories.
//! A cache row covers 64 block IDs. The canonical blocks remain unchanged.
//! Old writers invalidate affected rows via SQLite triggers in the same transaction.
use anyhow::{Context, Result, bail};
use fs_core::index_store::{BLOCK_SIZE, MAX_BLOCK_BYTES, decode_block};
use rusqlite::{Connection, OptionalExtension, params};

pub(super) const MIN_NAMES: usize = 4096;
const GROUP: i64 = 64;
const HEADER: usize = 16;
const MAX_RAW: usize = 2 * 1024 * 1024;
const MAX_PACKED: usize = 512 * 1024;

#[derive(Default, Debug)]
pub(super) struct Usage {
    pub hits: usize,
    pub misses: usize,
    pub block_decodes: usize,
    pub rebuilt_blocks: usize,
}

pub(super) fn bucket(id: i64) -> i64 {
    id / GROUP
}

fn ensure_schema(connection: &Connection) -> Result<()> {
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE
         (type='table' AND name='update_block_cache') OR
         (type='trigger' AND name IN ('fs_bc_insert','fs_bc_delete','fs_bc_update'))",
        [],
        |row| row.get(0),
    )?;
    if count == 4 {
        return Ok(());
    }
    // A missing invalidation trigger makes every existing cached row suspect.
    // Restore the guards before trusting any snapshot. Older binaries still
    // operate on the same blocks table and automatically run these triggers.
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS update_block_cache(
            directory INTEGER NOT NULL, bucket INTEGER NOT NULL,
            data BLOB NOT NULL, size INTEGER NOT NULL,
            PRIMARY KEY(directory,bucket)) WITHOUT ROWID;
         DELETE FROM update_block_cache;
         CREATE TRIGGER IF NOT EXISTS fs_bc_insert AFTER INSERT ON blocks BEGIN
            DELETE FROM update_block_cache WHERE directory=NEW.directory AND bucket=NEW.id/64;
         END;
         CREATE TRIGGER IF NOT EXISTS fs_bc_delete AFTER DELETE ON blocks BEGIN
            DELETE FROM update_block_cache WHERE directory=OLD.directory AND bucket=OLD.id/64;
         END;
         CREATE TRIGGER IF NOT EXISTS fs_bc_update AFTER UPDATE ON blocks BEGIN
            DELETE FROM update_block_cache WHERE directory=OLD.directory AND bucket=OLD.id/64;
            DELETE FROM update_block_cache WHERE directory=NEW.directory AND bucket=NEW.id/64
              AND (NEW.directory<>OLD.directory OR NEW.id/64<>OLD.id/64);
         END;",
    )?;
    Ok(())
}

struct Record<'a> {
    id: i64,
    n: usize,
    names: &'a [u8],
}

fn parse<'a>(mut data: &'a [u8], ids: &[i64]) -> Result<Vec<Record<'a>>> {
    let mut records = Vec::with_capacity(ids.len());
    for &expected in ids {
        let header = data.get(..HEADER).context("short block cache header")?;
        let id = i64::from_le_bytes(header[..8].try_into()?);
        let size = u32::from_le_bytes(header[8..12].try_into()?) as usize;
        let n = u32::from_le_bytes(header[12..16].try_into()?) as usize;
        data = &data[HEADER..];
        if id != expected || size == 0 || size > MAX_BLOCK_BYTES || n == 0 || n > BLOCK_SIZE {
            bail!("invalid block cache header");
        }
        let names = data.get(..size).context("short block cache payload")?;
        if names.last() != Some(&0) {
            bail!("unterminated block cache payload");
        }
        let mut count = 0;
        for name in names[..size - 1].split(|&b| b == 0) {
            if name.is_empty() || name.contains(&b'/') || (cfg!(windows) && name.contains(&b'\\'))
            {
                bail!("invalid cached filename");
            }
            count += 1;
        }
        if count != n {
            bail!("invalid block cache count");
        }
        records.push(Record { id, n, names });
        data = &data[size..];
    }
    if !data.is_empty() {
        bail!("trailing block cache payload");
    }
    Ok(records)
}

fn append(raw: &mut Option<Vec<u8>>, id: i64, n: usize, names: &[u8]) {
    if let Some(data) = raw {
        if data.len() + HEADER + names.len() > MAX_RAW {
            *raw = None;
            return;
        }
        data.extend_from_slice(&id.to_le_bytes());
        data.extend_from_slice(&(names.len() as u32).to_le_bytes());
        data.extend_from_slice(&(n as u32).to_le_bytes());
        data.extend_from_slice(names);
    }
}

fn read_cached(connection: &Connection, directory: i64, group: i64) -> Result<Option<Vec<u8>>> {
    let row: Option<(Vec<u8>, i64)> = connection
        .prepare_cached(
            "SELECT data,size FROM update_block_cache
             WHERE directory=? AND bucket=? AND size BETWEEN 1 AND ? AND length(data)<=?",
        )?
        .query_row(params![directory, group, MAX_RAW as i64, MAX_PACKED as i64], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let Some((data, size)) = row else {
        return Ok(None);
    };
    // A damaged optional snapshot is a cache miss, never an index error.
    let decoded = zstd::bulk::decompress(&data, size as usize).ok();
    Ok(decoded.filter(|raw| raw.len() == size as usize))
}

fn store(
    connection: &Connection,
    directory: i64,
    group: i64,
    raw: Option<Vec<u8>>,
    original_bytes: usize,
) -> Result<()> {
    if let Some(raw) = raw
        && !raw.is_empty()
    {
        let mut compressor = zstd::bulk::Compressor::new(1)?;
        compressor.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))?;
        let packed = compressor.compress(&raw)?;
        // Do not duplicate more filename payload bytes than the canonical
        // blocks already require. Bound every individual cache allocation.
        if packed.len() <= original_bytes && packed.len() <= MAX_PACKED {
            connection
                .prepare_cached(
                    "INSERT INTO update_block_cache(directory,bucket,data,size) VALUES(?,?,?,?)
                     ON CONFLICT(directory,bucket) DO UPDATE SET data=excluded.data,size=excluded.size",
                )?
                .execute(params![directory, group, packed, raw.len() as i64])?;
            return Ok(());
        }
    }
    connection
        .prepare_cached("DELETE FROM update_block_cache WHERE directory=? AND bucket=?")?
        .execute(params![directory, group])?;
    Ok(())
}

fn scan_group(
    connection: &Connection,
    directory: i64,
    group: i64,
    inspect: &mut impl FnMut(i64, &[u8], usize),
) -> Result<usize> {
    let first = group * GROUP;
    let last = first.saturating_add(GROUP - 1);
    let mut raw = Some(Vec::new());
    let mut original_bytes = 0;
    let mut decoded = Vec::new();
    let mut decoder = zstd::bulk::Decompressor::new()?;
    let mut count = 0;
    {
        let mut select = connection.prepare_cached(
            "SELECT id,data,size,n FROM blocks
             WHERE directory=? AND id BETWEEN ? AND ? ORDER BY id",
        )?;
        let mut rows = select.query(params![directory, first, last])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let data = row.get_ref(1)?.as_blob()?;
            let size = usize::try_from(row.get::<_, i64>(2)?)?;
            let n = usize::try_from(row.get::<_, i64>(3)?)?;
            decode_block(&mut decoder, &mut decoded, data, size, n, directory)?;
            inspect(id, &decoded, n);
            append(&mut raw, id, n, &decoded);
            original_bytes += data.len();
            count += 1;
        }
    }
    store(connection, directory, group, raw, original_bytes)?;
    Ok(count)
}

/// Inspect exact old filenames without opening each canonical compressed block.
/// Read the authoritative block IDs from the covering index; verify each cached
/// group against those IDs before passing any names to the caller.
pub(super) fn visit(
    connection: &Connection,
    directory: i64,
    mut inspect: impl FnMut(i64, &[u8], usize),
) -> Result<Usage> {
    ensure_schema(connection)?;
    let ids = connection
        .prepare_cached("SELECT id FROM blocks WHERE directory=? ORDER BY id")?
        .query_map([directory], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut usage = Usage::default();
    for ids in ids.chunk_by(|a, b| bucket(*a) == bucket(*b)) {
        let group = bucket(ids[0]);
        if let Some(raw) = read_cached(connection, directory, group)?
            && let Ok(records) = parse(&raw, ids)
        {
            for record in records {
                inspect(record.id, record.names, record.n);
            }
            usage.hits += 1;
            continue;
        }
        usage.misses += 1;
        usage.block_decodes += scan_group(connection, directory, group, &mut inspect)?;
    }
    Ok(usage)
}

/// Rebuild only changed groups, not the whole directory. Large bulk edits can
/// leave invalidated rows absent; the next visit fills them on demand.
pub(super) fn refresh(
    connection: &Connection,
    directory: i64,
    changed: &std::collections::HashSet<i64>,
    usage: &mut Usage,
) -> Result<()> {
    if changed.len() > 32 {
        return Ok(());
    }
    for &group in changed {
        usage.rebuilt_blocks += scan_group(connection, directory, group, &mut |_, _, _| {})?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_exact_and_validate_all_headers() {
        let mut raw = Some(Vec::new());
        append(&mut raw, 8, 2, b"a.nc\0b.nc\0");
        append(&mut raw, 9, 1, b"\xff.nc\0");
        let raw = raw.unwrap();
        let records = parse(&raw, &[8, 9]).unwrap();
        assert_eq!(records[0].names, b"a.nc\0b.nc\0");
        assert_eq!(records[1].names, b"\xff.nc\0");
        assert!(parse(&raw, &[8, 10]).is_err());
        assert!(parse(&raw[..raw.len() - 1], &[8, 9]).is_err());
        assert!(parse(&raw, &[8]).is_err());
    }
}
