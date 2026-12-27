//! Directories are the machine list. Only explicit sync operations contact the network.
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use fs_locate::{
    config::{self, IndexConfig},
    index_search,
};
use serde_json::json;

use crate::{Config, IndexEngine, roles_path};

#[derive(clap::Subcommand, Debug)]
pub(crate) enum MachineAction {
    /// Download a machine's indexes for the first time.
    Add { host: String },
    /// List locally available indexes without contacting the network.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Remove a local copy, never the remote indexes.
    #[command(visible_alias = "remove")]
    Rm { host: String },
}

#[derive(clap::Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct Options {
    #[command(subcommand)]
    action: Option<Action>,
    /// Refresh one machine, or all selected machines if omitted.
    host: Option<String>,
}

#[derive(clap::Subcommand, Debug)]
enum Action {
    List {
        #[arg(long)]
        json: bool,
    },
    /// Refresh these machines and use them for subsequent searches.
    Select {
        #[arg(required = true)]
        hosts: Vec<String>,
    },
}

struct Machine {
    host: String,
    dir: PathBuf,
    indexes: BTreeMap<String, PathBuf>,
    selected: bool,
}

fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    ensure!(!dir.is_symlink(), "refusing symlink: {}", dir.display());
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    Ok(fs::read_dir(dir)?.collect::<std::io::Result<_>>()?)
}

fn machines() -> Result<Vec<Machine>> {
    let base = roles_path()?;
    let mut dirs = vec![("local".into(), base.with_file_name("local"))];
    for entry in entries(&base.with_file_name("machines"))? {
        let Ok(host) = entry.file_name().into_string() else {
            continue;
        };
        if entry.file_type()?.is_dir() && !host.starts_with('.') && host != "local" {
            dirs.push((host, entry.path()));
        }
    }
    dirs[1..].sort();
    let mut list = Vec::new();
    for (host, dir) in dirs {
        let mut indexes = BTreeMap::new();
        for entry in entries(&dir)? {
            let Ok(file) = entry.file_name().into_string() else {
                continue;
            };
            if let Some(name) = file.strip_suffix(".db")
                && name != "stats"
                && !name.starts_with('.')
                && entry.file_type()?.is_file()
            {
                indexes.insert(name.to_owned(), entry.path());
            }
        }
        let selected = !dir.join(".disabled").exists();
        list.push(Machine {
            host,
            dir,
            indexes,
            selected,
        });
    }
    Ok(list)
}

// Preserve custom local databases and aliases without treating remote mount mappings as local.
fn include_local(local: &mut Machine, path: Option<&Path>) -> Result<Config> {
    let Some(path) = path
        .map(Path::to_owned)
        .or_else(config::default_config_path)
    else {
        return Ok(Config::default());
    };
    let config = Config::load(Some(&path))?.0.for_search();
    let remote = local.dir.with_file_name("machines");
    for i in &config.index {
        if !i.name.contains(':') && !i.database.starts_with(&remote) && i.database.is_file() {
            local.indexes.retain(|_, db| *db != i.database);
            local.indexes.insert(i.name.clone(), i.database.clone());
        }
    }
    Ok(config)
}

// UI and CLI must use identical -d names, even when one machine is disabled.
fn label(list: &[Machine], machine: &Machine, name: &str) -> String {
    if list
        .iter()
        .any(|m| m.host != machine.host && m.indexes.contains_key(name))
    {
        format!("{}:{name}", machine.host)
    } else {
        name.to_owned()
    }
}

fn fetch(host: &str) -> Result<()> {
    if host != "local" {
        let status = Command::new("sh")
            .args(["-c", include_str!("../config/sync.sh"), "fs-sync", host])
            .status()?;
        ensure!(status.success(), "sync {host} failed: {status}");
    }
    Ok(())
}

pub(crate) fn machine(action: MachineAction) -> Result<()> {
    let mut list = machines()?;
    match action {
        MachineAction::Add { host } => {
            ensure!(
                !list.iter().any(|m| m.host.eq_ignore_ascii_case(&host)),
                "machine already exists: {host}"
            );
            fetch(&host)?;
        }
        MachineAction::Rm { host } => {
            let m = list
                .iter()
                .find(|m| m.host == host && host != "local")
                .context("not a remote machine")?;
            let files = entries(&m.dir)?;
            for file in &files {
                let path = file.path();
                ensure!(
                    file.file_type()?.is_file()
                        && ((file.file_name() == ".disabled" && file.metadata()?.len() == 0)
                            || (m.indexes.values().any(|db| db == &path)
                                && index_search::is_rust_index(&path)?)),
                    "not a cached fs index: {}",
                    path.display()
                );
            }
            for file in files {
                fs::remove_file(file.path())?;
            }
            fs::remove_dir(&m.dir)?;
        }
        MachineAction::List { json } => {
            let path = crate::saved_role(crate::ConfigRole::Locate)?;
            include_local(&mut list[0], path.as_deref())?;
            let mut rows = Vec::new();
            for m in &list {
                let indexes: Vec<_> = m.indexes.keys().map(|n| label(&list, m, n)).collect();
                if json {
                    rows.push(json!({"host": m.host, "indexes": indexes, "selected": m.selected}));
                } else {
                    let mark = if m.selected { 'x' } else { ' ' };
                    println!("[{mark}] {}: {}", m.host, indexes.join(", "));
                }
            }
            if json {
                println!("{}", json!(rows));
            }
        }
    }
    Ok(())
}

pub(crate) fn run(options: Options) -> Result<()> {
    let hosts = match options.action {
        Some(Action::List { json }) => return machine(MachineAction::List { json }),
        Some(Action::Select { hosts }) => hosts,
        None => {
            if let Some(host) = options.host {
                return fetch(&host);
            }
            for m in machines()?.iter().filter(|m| m.selected) {
                fetch(&m.host)?;
            }
            return Ok(());
        }
    };
    let list = machines()?;
    for host in &hosts {
        ensure!(list.iter().any(|m| m.host == *host), "unknown host: {host}");
    }
    for host in &hosts {
        fetch(host)?;
    }
    for m in list {
        let flag = m.dir.join(".disabled");
        if hosts.contains(&m.host) == m.selected {
            continue;
        }
        if m.selected {
            fs::create_dir_all(&m.dir)?;
            fs::File::create_new(flag)?;
        } else {
            fs::remove_file(flag)?;
        }
    }
    Ok(())
}

pub(crate) fn update_remote(
    host: &str,
    jobs: u16,
    engine: Option<IndexEngine>,
    quiet: bool,
) -> Result<bool> {
    if !machines()?
        .iter()
        .any(|m| m.host == host && host != "local")
    {
        return Ok(false);
    }
    let mut cmd = format!("PATH=$PATH:$HOME/.cargo/bin fs updatedb -j{jobs}");
    if let Some(engine) = engine {
        cmd.push_str(&format!(" --engine={}", engine.as_str()));
    }
    if quiet {
        cmd.push_str(" --no-progress");
    }
    let status = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "--",
            host,
            &cmd,
        ])
        .status()?;
    ensure!(status.success(), "updatedb {host} failed: {status}");
    fetch(host)?;
    Ok(true)
}

/// The DB stores its original root. A local locate config can override it for mounted paths.
pub(crate) fn discover(mapping: Option<&Path>, host: Option<&str>) -> Result<Option<Config>> {
    let mut list = machines()?;
    if list.len() == 1 && list[0].indexes.is_empty() && host.is_none_or(|h| h == "local") {
        return Ok(None);
    }
    let mut config = include_local(&mut list[0], mapping)?;
    let mappings = std::mem::take(&mut config.index);
    for m in list
        .iter()
        .filter(|m| host.map_or(m.selected, |h| h == m.host))
    {
        for (name, database) in &m.indexes {
            let qualified = format!("{}:{name}", m.host);
            let label = label(&list, m, name);
            let mapping = mappings.iter().find(|i| i.name == qualified).or_else(|| {
                mappings
                    .iter()
                    .find(|i| i.database == *database || (label == *name && i.name == *name))
            });
            let (root, filters) = match mapping {
                Some(i) => (i.root.clone(), i.filters.clone()),
                None => (index_search::index_root(database)?, Default::default()),
            };
            config.index.push(IndexConfig {
                name: if host.is_none() { label } else { name.clone() },
                root,
                database: database.clone(),
                filters,
                update_database: None,
                search_database: None,
            });
        }
    }
    ensure!(!config.index.is_empty(), "no indexes; see fs machine list");
    config.validate()?;
    Ok(Some(config))
}
