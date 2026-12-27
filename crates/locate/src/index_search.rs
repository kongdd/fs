//! Trigram candidate selection with exact byte-safe matching.
use anyhow::Result;
pub use fs_core::index_store::{directory_counts, is_rust_index};
use fs_core::{config::IndexConfig, index_store::grams, platform::normalize, query::SearchOptions};

/// Recover the indexed root when a copied database has no local mount mapping.
pub fn index_root(db: &std::path::Path) -> Result<std::path::PathBuf> {
    use fs_core::{index_store, platform};

    let connection = index_store::open_read(db)?;
    index_store::validate(&connection)?;
    let paths = index_store::DirectoryPaths::load(&connection)?;
    Ok(platform::path_from_bytes(&paths.resolve(Vec::new())?)?.into_owned())
}

pub struct Query {
    matcher: crate::matching::Query,
    grams: Vec<u32>,
    basename: bool,
}

impl Query {
    pub fn new(options: &SearchOptions) -> Result<Self> {
        let matcher = crate::matching::Query::new(options)?;
        let mut candidates = Vec::new();
        // Regex alternatives/quantifiers need a full scan. For globs, only
        // literal runs outside character classes are mandatory.
        if !options.regex {
            for pattern in &options.patterns {
                let mut run = Vec::new();
                let mut in_class = false;
                for &byte in normalize(pattern.as_encoded_bytes()).iter() {
                    if byte == b'[' {
                        candidates.extend(grams(&run));
                        run.clear();
                        in_class = true;
                    } else if byte == b']' && in_class {
                        in_class = false;
                    } else if in_class {
                        continue;
                    } else if matches!(byte, b'*' | b'?') {
                        candidates.extend(grams(&run));
                        run.clear();
                    } else {
                        run.push(byte);
                    }
                }
                candidates.extend(grams(&run));
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        Ok(Self {
            matcher,
            grams: candidates,
            basename: options.basename,
        })
    }

    pub(crate) fn add_grams(&mut self, grams: &[u32]) {
        if grams.is_empty() {
            return;
        }
        self.grams.extend_from_slice(grams);
        self.grams.sort_unstable();
        self.grams.dedup();
    }

    pub fn matches(&self, path: &[u8]) -> bool {
        self.matcher.matches(path)
    }
}

pub fn visit(
    idx: &IndexConfig,
    query: &Query,
    visitor: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<bool> {
    fs_core::index_store::visit(
        idx,
        &query.grams,
        query.basename,
        |path| query.matches(path),
        visitor,
    )
}

/// Use bounded workers for large, unindexed scans; small scans stay serial.
pub fn visit_filtered(
    idx: &IndexConfig,
    query: &Query,
    name_matches: impl Fn(&[u8]) -> bool + Sync,
    visitor: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<bool> {
    // Only full scans need workers. Leave one core for SQLite/output;
    // the scan module owns the bounds and serial warmup.
    let workers = if query.grams.is_empty() {
        std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1))
    } else {
        1
    };
    fs_core::index_store::visit_filtered(
        idx,
        &query.grams,
        query.basename,
        |path| query.matches(path),
        name_matches,
        visitor,
        workers,
    )
}
