use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

use crate::{
    config::{Config, IndexConfig},
    ui::{self, Tone},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
#[path = "plocate.rs"]
mod plocate;

const MAX_SCAN_THREADS: u16 = 256;

fn clamp_jobs(jobs: u16) -> u16 {
    if jobs > MAX_SCAN_THREADS {
        ui::log(
            Tone::Warning,
            format_args!(
                "-j {jobs} exceeds {MAX_SCAN_THREADS}; using {MAX_SCAN_THREADS} scan threads"
            ),
        );
        MAX_SCAN_THREADS
    } else {
        jobs.max(1)
    }
}

pub fn build_indexes(
    cfg: &Config,
    names: &[String],
    folders: &[PathBuf],
    progress: bool,
    native: bool,
    jobs: u16,
) -> Result<()> {
    if !native {
        if jobs > 1 {
            ui::log(
                Tone::Warning,
                format_args!("-j applies to the Rust engine only; plocate ignores it"),
            );
        }
        #[cfg(unix)]
        return plocate::build_indexes(cfg, names, folders, progress);
        #[cfg(windows)]
        bail!("plocate is unavailable on Windows; use --engine rust");
    }
    let jobs = clamp_jobs(jobs);
    if folders.is_empty() {
        for idx in cfg.select(names)? {
            build_one(idx, progress, jobs)?;
        }
        return Ok(());
    }
    let mut indexes: Vec<_> = cfg
        .index
        .iter()
        .filter_map(|idx| Some((idx, fs::canonicalize(&idx.root).ok()?, BTreeSet::new())))
        .collect();
    for folder in folders {
        let folder = fs::canonicalize(folder)
            .with_context(|| format!("cannot resolve folder {}", folder.display()))?;
        if !folder.is_dir() {
            bail!("not a directory: {}", folder.display());
        }
        let (owner, root, scopes) = indexes
            .iter_mut()
            .filter(|(_, root, _)| folder.starts_with(root))
            .max_by_key(|(_, root, _)| root.components().count())
            .with_context(|| {
                format!(
                    "folder {} is outside all available index roots",
                    folder.display()
                )
            })?;
        let relative = folder.strip_prefix(root.as_path())?;
        if !relative.as_os_str().is_empty() {
            if relative.components().any(|part| {
                owner
                    .filters
                    .exclude_dirs
                    .iter()
                    .any(|name| part.as_os_str() == name.as_str())
            }) {
                bail!(
                    "folder is excluded by directory rules: {}",
                    folder.display()
                );
            }
            for excluded in &owner.filters.exclude_paths {
                let excluded = if excluded.is_absolute() {
                    excluded.clone()
                } else {
                    root.join(excluded)
                };
                let excluded = fs::canonicalize(&excluded).unwrap_or(excluded);
                if folder.starts_with(excluded) {
                    bail!("folder is excluded by path rules: {}", folder.display());
                }
            }
            if !owner.database.is_file() {
                bail!("build the main DB first: fs updatedb {}", owner.name);
            }
        }
        scopes.insert(owner.root.join(relative));
    }
    for (idx, _, mut scopes) in indexes {
        if scopes.is_empty() {
            continue;
        }
        if scopes.contains(&idx.root) && !idx.database.is_file() {
            build_one(idx, progress, jobs)?;
            continue;
        }
        let _lock = lock_database(&idx.database)?;
        while !scopes.is_empty() {
            let start = Instant::now();
            let report =
                crate::index_builder::update_folders(idx, &mut scopes, progress, jobs.into(), &[])?;
            report.log_timings(start.elapsed());
        }
    }
    Ok(())
}

/// Rescan the parents after an external move, even when one is outside the index.
pub fn refresh_moved(cfg: &Config, source: &Path, target: Option<&Path>, jobs: u16) -> Result<()> {
    let mut seen = Vec::new();
    let mut errors = Vec::new();
    for path in std::iter::once(source).chain(target) {
        let parent = path.parent().context("moved path has no parent")?;
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if seen.contains(&parent) {
            continue;
        }
        if let Err(error) =
            build_indexes(cfg, &[], std::slice::from_ref(&parent), false, true, jobs)
        {
            errors.push(format!("{}: {error:#}", parent.display()));
        }
        seen.push(parent);
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
    Ok(())
}

// The OS releases this advisory lock even if the process crashes.
fn lock_database(database: &Path) -> Result<fs::File> {
    if let Some(parent) = database.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut path = database.as_os_str().to_os_string();
    path.push(".lock");
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    let lock = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock.try_lock()
        .with_context(|| format!("database is already being updated: {}", database.display()))?;
    Ok(lock)
}

struct Workspace(PathBuf);

impl Workspace {
    fn new(database: &Path) -> Result<Self> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = database
            .parent()
            .context("database has no parent")?
            .join(format!(".fs-{}-{nonce}", std::process::id()));
        let builder = &mut fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn build_one(idx: &IndexConfig, progress: bool, jobs: u16) -> Result<()> {
    if !idx.root.is_dir() {
        bail!(
            "index root does not exist or is not a directory: {}",
            idx.root.display()
        );
    }
    let _lock = lock_database(&idx.database)?;
    let start = Instant::now();
    if crate::platform::path_starts_with(&idx.database, &idx.root) {
        ui::log(
            Tone::Info,
            format_args!(
                "database is inside {}; excluding it and sqlite sidecars",
                idx.root.display()
            ),
        );
    }
    ui::log(
        Tone::Info,
        format_args!(
            "indexing {} [rust, {} threads]: {}",
            idx.name,
            jobs,
            idx.root.display()
        ),
    );
    let report = if idx.database.exists() {
        crate::index_builder::update_with_jobs(idx, None, progress, jobs.into())?
    } else {
        let workspace = Workspace::new(&idx.database)?;
        let mut temporary = idx.clone();
        temporary.database = workspace.0.join("index.db");
        // The lock file already sits beside the final database. Exclude it
        // without recording it in the stored user-filter key.
        let report = crate::index_builder::update_with_exclusions(
            &temporary,
            None,
            progress,
            jobs.into(),
            &crate::index_builder::artifact_paths(&idx.database),
        )?;
        fs::OpenOptions::new()
            .write(true)
            .open(&temporary.database)?
            .sync_all()?;
        fs::rename(&temporary.database, &idx.database)?;
        report
    };
    report.log_timings(start.elapsed());
    Ok(())
}
