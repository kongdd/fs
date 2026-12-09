//! Stable filename blocks and exact block-level posting deltas.
use super::{BlockEncoder, DirectoryGrams, PostingBatch, PostingWriter};
use anyhow::{Result, bail};
use fs_core::index_store::{
    BLOCK_SIZE, MAX_BLOCK_BYTES, decode_block, grams, trigram_keys, visit_packed_ids,
};
use rusqlite::{Connection, params};
use std::{borrow::Cow, collections::HashSet};

pub(super) enum NameChanges<'a> {
    Listing(HashSet<&'a [u8]>),
    Move {
        remove: Option<Vec<u8>>,
        add: Option<Vec<u8>>,
    },
}

impl<'a> NameChanges<'a> {
    fn keep(&mut self, name: &[u8]) -> bool {
        match self {
            Self::Listing(names) => names.remove(name),
            Self::Move { remove, add } => {
                if remove.as_deref() == Some(name) && add.as_deref() != Some(name) {
                    return false;
                }
                if add.as_deref() == Some(name) {
                    *add = None;
                }
                true
            }
        }
    }

    fn additions(self) -> Vec<Cow<'a, [u8]>> {
        let mut names: Vec<_> = match self {
            Self::Listing(names) => names.into_iter().map(Cow::Borrowed).collect(),
            Self::Move { add, .. } => add.into_iter().map(Cow::Owned).collect(),
        };
        names.sort_unstable();
        names
    }
}

struct PendingBlock {
    id: i64,
    // Store a single decoded buffer, not two separately allocated Vecs for
    // every filename. Both the old and replacement names borrow from it.
    data: Vec<u8>,
    keep: [bool; BLOCK_SIZE],
}

/// Preserve full unchanged blocks; fill changed blocks before spare blocks.
/// Read old block names once using reusable decompression buffers.
pub(super) fn patch_directory(
    connection: &Connection,
    directory: i64,
    prefix: &[u8],
    mut changes: NameChanges<'_>,
    writer: &mut PostingWriter,
    codec: &mut DirectoryGrams,
    encoder: &mut BlockEncoder,
) -> Result<bool> {
    let PostingWriter::Update(batch) = writer else {
        bail!("cannot patch blocks during initialization");
    };
    let mut untouched = HashSet::new();
    let mut dirty = Vec::new();
    let mut spare = Vec::new();
    let mut decoder = zstd::bulk::Decompressor::new()?;
    let mut decoded = Vec::new();
    {
        let mut select = connection
            .prepare_cached("SELECT id,data,size,n FROM blocks WHERE directory=? ORDER BY id")?;
        let mut rows = select.query([directory])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let size = usize::try_from(row.get::<_, i64>(2)?)?;
            let n = usize::try_from(row.get::<_, i64>(3)?)?;
            decode_block(
                &mut decoder,
                &mut decoded,
                row.get_ref(1)?.as_blob()?,
                size,
                n,
                directory,
            )?;
            let mut keep = [false; BLOCK_SIZE];
            for (keep, name) in keep.iter_mut().zip(decoded[..size - 1].split(|&b| b == 0)) {
                *keep = changes.keep(name);
            }
            let unchanged = keep[..n].iter().all(|&value| value);
            if unchanged && n == BLOCK_SIZE {
                untouched.insert(id as u64);
                continue;
            }
            let block = PendingBlock {
                id,
                data: decoded.clone(),
                keep,
            };
            if unchanged {
                spare.push(block);
            } else {
                dirty.push(block);
            }
        }
    }

    let additions = changes.additions();
    let mut additions = additions.iter().map(|name| name.as_ref()).peekable();
    let mut delta = Delta {
        connection,
        directory,
        prefix,
        common: grams(prefix),
        encoder,
        batch,
        present: HashSet::new(),
        added: HashSet::new(),
        removed: HashSet::new(),
        data: Vec::new(),
    };
    let mut changed = false;
    let mut old = Vec::with_capacity(BLOCK_SIZE);
    let mut next = Vec::with_capacity(BLOCK_SIZE);
    for block in &dirty {
        old.clear();
        next.clear();
        old.extend(block.data[..block.data.len() - 1].split(|&b| b == 0));
        next.extend(
            old.iter()
                .copied()
                .zip(block.keep)
                .filter_map(|(name, keep)| keep.then_some(name)),
        );
        let capacity = BLOCK_SIZE - next.len();
        next.extend(additions.by_ref().take(capacity));
        next.sort_unstable();
        delta.rewrite(Some(block.id), &old, &next)?;
        changed = true;
    }
    for block in &spare {
        if additions.peek().is_none() {
            untouched.insert(block.id as u64);
            continue;
        }
        old.clear();
        next.clear();
        old.extend(block.data[..block.data.len() - 1].split(|&b| b == 0));
        next.extend(old.iter().copied());
        let capacity = BLOCK_SIZE - next.len();
        next.extend(additions.by_ref().take(capacity));
        next.sort_unstable();
        delta.rewrite(Some(block.id), &old, &next)?;
        changed = true;
    }
    while additions.peek().is_some() {
        let names: Vec<_> = additions.by_ref().take(BLOCK_SIZE).collect();
        delta.rewrite(None, &[], &names)?;
        changed = true;
    }
    if changed {
        delta.finish(codec, &untouched, &mut decoder, &mut decoded)?;
    }
    Ok(changed)
}

fn block_grams(prefix: &[u8], common: &[u32], names: &[&[u8]]) -> Vec<u32> {
    if names.is_empty() {
        return Vec::new();
    }
    let mut keys = common.to_vec();
    let mut suffix = Vec::new();
    for name in names {
        suffix.clear();
        suffix.extend_from_slice(&prefix[prefix.len().saturating_sub(2)..]);
        suffix.extend_from_slice(name);
        keys.extend(trigram_keys(&suffix));
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

fn difference<'a>(left: &'a [u32], right: &'a [u32]) -> impl Iterator<Item = u32> + 'a {
    let mut i = 0;
    left.iter().copied().filter(move |key| {
        while right.get(i).is_some_and(|other| other < key) {
            i += 1;
        }
        right.get(i) != Some(key)
    })
}

struct Delta<'a> {
    connection: &'a Connection,
    directory: i64,
    prefix: &'a [u8],
    common: Vec<u32>,
    encoder: &'a mut BlockEncoder,
    batch: &'a mut PostingBatch,
    present: HashSet<u64>,
    added: HashSet<u64>,
    removed: HashSet<u64>,
    data: Vec<u8>,
}

impl Delta<'_> {
    fn rewrite(&mut self, id: Option<i64>, old: &[&[u8]], names: &[&[u8]]) -> Result<()> {
        let old_keys = block_grams(self.prefix, &self.common, old);
        let new_keys = block_grams(self.prefix, &self.common, names);
        let block_id = if names.is_empty() {
            let Some(id) = id else {
                bail!("cannot insert an empty block");
            };
            self.connection
                .prepare_cached("DELETE FROM blocks WHERE id=?")?
                .execute([id])?;
            id
        } else {
            self.data.clear();
            for name in names {
                self.data.extend_from_slice(name);
                self.data.push(0);
            }
            if self.data.len() > MAX_BLOCK_BYTES {
                bail!("filename block exceeds size limit");
            }
            let encoder = &mut self.encoder;
            encoder.compressed.clear();
            encoder
                .compressed
                .reserve(zstd::zstd_safe::compress_bound(self.data.len()));
            encoder
                .compressor
                .compress_to_buffer(&self.data, &mut encoder.compressed)?;
            if let Some(id) = id {
                self.connection
                    .prepare_cached("UPDATE blocks SET data=?,size=?,n=? WHERE id=?")?
                    .execute(params![
                        &encoder.compressed,
                        self.data.len() as i64,
                        names.len() as i64,
                        id
                    ])?;
                id
            } else {
                self.connection
                    .prepare_cached("INSERT INTO blocks(directory,data,size,n) VALUES (?,?,?,?)")?
                    .execute(params![
                        self.directory,
                        &encoder.compressed,
                        self.data.len() as i64,
                        names.len() as i64
                    ])?;
                self.connection.last_insert_rowid()
            }
        } as u64;

        let removed: Vec<_> = difference(&old_keys, &new_keys).map(u64::from).collect();
        self.removed.extend(removed.iter().copied());
        self.batch.remove(self.connection, removed, &[block_id])?;
        for gram in difference(&new_keys, &old_keys) {
            self.added.insert(u64::from(gram));
            self.batch.lists.entry(gram).or_default().push(block_id);
            self.batch.count += 1;
        }
        self.present.extend(new_keys.into_iter().map(u64::from));
        if self.batch.count >= 262_144 {
            self.batch.flush(self.connection)?;
        }
        Ok(())
    }

    // Include buffered additions and removals for ID reuse and for multiple
    // patches in the same transaction.
    fn has_untouched(&self, gram: u32, untouched: &HashSet<u64>) -> Result<Option<bool>> {
        if untouched.is_empty() {
            return Ok(Some(false));
        }
        let added = self.batch.lists.get(&gram).map_or(&[][..], Vec::as_slice);
        let removed = self.batch.removed.get(&gram).map_or(&[][..], Vec::as_slice);
        // Bound global lookups by the number of local names we could scan.
        let Some(budget) = (untouched.len() * BLOCK_SIZE).checked_sub(added.len() + removed.len())
        else {
            return Ok(None);
        };
        if added.iter().any(|id| untouched.contains(id)) {
            return Ok(Some(true));
        }
        let mut select = self
            .connection
            .prepare_cached("SELECT CASE WHEN n <= ? THEN data END FROM postings WHERE gram=?")?;
        let mut rows = select.query(params![budget as i64, gram])?;
        let Some(row) = rows.next()? else {
            return Ok(Some(false));
        };
        let data = row.get_ref(0)?;
        if data == rusqlite::types::ValueRef::Null {
            return Ok(None);
        }
        let mut found = false;
        visit_packed_ids(data.as_blob()?, |id| {
            if !found && untouched.contains(&id) && !removed.contains(&id) {
                found = true;
            }
        })?;
        Ok(Some(found))
    }

    fn finish(
        self,
        codec: &mut DirectoryGrams,
        untouched: &HashSet<u64>,
        decoder: &mut zstd::bulk::Decompressor<'_>,
        decoded: &mut Vec<u8>,
    ) -> Result<()> {
        // Reverse gram lists are exact directory unions. Inspect only the possible losses.
        if self.added.is_empty() && self.removed.is_empty() {
            return Ok(());
        }
        let old = codec.read(self.connection, self.directory)?;
        let mut lost = HashSet::new();
        let mut dense = HashSet::new();
        for &gram in self.removed.difference(&self.present) {
            match self.has_untouched(gram as u32, untouched)? {
                Some(false) => {
                    lost.insert(gram);
                }
                Some(true) => {}
                None => {
                    dense.insert(gram);
                }
            }
        }
        if !dense.is_empty() {
            // Resolve dense postings in one local pass, without visiting other directories.
            let mut select = self.connection.prepare_cached(
                "SELECT id,data,size,n FROM blocks WHERE directory=? ORDER BY id",
            )?;
            let mut rows = select.query([self.directory])?;
            while !dense.is_empty() {
                let Some(row) = rows.next()? else { break };
                if !untouched.contains(&(row.get::<_, i64>(0)? as u64)) {
                    continue;
                }
                decode_block(
                    decoder,
                    decoded,
                    row.get_ref(1)?.as_blob()?,
                    usize::try_from(row.get::<_, i64>(2)?)?,
                    usize::try_from(row.get::<_, i64>(3)?)?,
                    self.directory,
                )?;
                let names: Vec<_> = decoded[..decoded.len() - 1].split(|&b| b == 0).collect();
                for gram in block_grams(self.prefix, &self.common, &names) {
                    dense.remove(&u64::from(gram));
                }
            }
            lost.extend(dense);
        }
        let mut next: Vec<_> = old
            .iter()
            .copied()
            .filter(|gram| !lost.contains(gram))
            .chain(self.added.iter().copied())
            .collect();
        next.sort_unstable();
        next.dedup();
        if next != old {
            self.connection
                .prepare_cached("DELETE FROM directory_grams WHERE directory=?")?
                .execute([self.directory])?;
            codec.store(self.connection, self.directory, next)?;
        }
        Ok(())
    }
}
