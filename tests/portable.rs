use fs_locate::index_search;
use fs_locate::{
    config::{Config, Filters, IndexConfig, Tools},
    platform::path_bytes,
    search::{self, SearchOptions},
    stats,
};
use fs_updatedb::index_builder::update;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture {
    base: PathBuf,
    cfg: Config,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "nasfind-portable-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&base).unwrap();
        let root = base.join("files");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        for name in ["soil.nc", "SOIL.csv", "中文🌧.nc", "nested/rain.nc"] {
            fs::write(root.join(name), b"").unwrap();
        }
        let cfg = Config {
            tools: Tools::default(),
            engine: None,
            index: vec![IndexConfig {
                name: "test".into(),
                root,
                database: base.join("index.db"),
                update_database: None,
                search_database: None,
                filters: Filters::default(),
            }],
        };
        fs_updatedb::indexer::build_indexes(&cfg, &[], &[], false, true, 1).unwrap();
        Self { base, cfg }
    }

    fn paths(&self, options: SearchOptions) -> Vec<Vec<u8>> {
        let mut paths = Vec::new();
        search::visit_paths(&self.cfg, &options, |path| {
            paths.push(path.to_vec());
            Ok(())
        })
        .unwrap();
        paths
    }

    fn query(&self, pattern: &str) -> Vec<Vec<u8>> {
        self.paths(SearchOptions {
            patterns: vec![pattern.into()],
            basename: true,
            ..Default::default()
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[cfg(unix)]
#[test]
fn split_configs_use_matching_databases_with_local_roots() {
    let load = |name| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join(name);
        Config::load(Some(&path)).unwrap().0
    };
    let nas = load("updatedb_nas.toml");
    let mac = load("updatedb_mac.toml");
    let search = load("seach.toml");
    assert_eq!(nas.engine.as_deref(), Some("rust"));
    assert_eq!(mac.engine.as_deref(), Some("rust"));
    assert!(search.engine.is_none());
    for selected in &search.index {
        let idx = nas
            .index
            .iter()
            .chain(&mac.index)
            .find(|idx| idx.name == selected.name)
            .unwrap();
        assert!(selected.root.is_absolute());
        // /mnt/x mounts /volume2/GitHub, not the whole /volume2 volume.
        let database = if let Ok(relative) = idx.update_database().strip_prefix("/volume2/GitHub") {
            PathBuf::from("/mnt/x").join(relative)
        } else {
            idx.update_database().to_path_buf()
        };
        assert_eq!(
            selected.search_database(),
            database,
            "index {}",
            selected.name
        );
    }
}

#[test]
fn queries_resolve_relative_paths_against_configured_root() {
    let mut fixture = Fixture::new();
    let original = fixture.cfg.index[0].root.clone();
    let local = fixture.base.join("local-MounT");
    fs::rename(&original, &local).unwrap();
    fixture.cfg.index[0].root = local.clone();
    let expected = path_bytes(&local.join("nested/rain.nc")).into_owned();
    for pattern in [
        "rain.nc".to_owned(),
        local.join("nested/rain.nc").to_string_lossy().into_owned(),
    ] {
        assert_eq!(
            fixture.paths(SearchOptions {
                patterns: vec![pattern.into()],
                existing: true,
                path: Some(local.join("nested")),
                ..Default::default()
            }),
            vec![expected.clone()]
        );
    }
    assert!(
        fixture
            .paths(SearchOptions {
                patterns: vec!["*".into()],
                path: Some(original),
                ..Default::default()
            })
            .is_empty()
    );
    let paths = fixture.query("*");
    assert!(paths.contains(&path_bytes(&local).into_owned()));
    assert!(
        paths
            .iter()
            .all(|path| path.starts_with(path_bytes(&local).as_ref()))
    );
    fixture.cfg.index[0]
        .filters
        .exclude_paths
        .push("nested".into());
    assert!(fixture.query("rain.nc").is_empty());
    let mut counts = Vec::new();
    let root = index_search::directory_counts(&fixture.cfg.index[0], |path, _| {
        counts.push(path.to_vec());
        Ok(())
    })
    .unwrap();
    assert_eq!(root, path_bytes(&local).as_ref());
    assert!(counts.iter().all(|path| path.starts_with(&root)));
}

#[test]
fn native_unicode_glob_regex_and_reuse() {
    let fixture = Fixture::new();
    assert_eq!(fixture.query("中文🌧.nc").len(), 1);
    assert_eq!(fixture.query("*.nc").len(), 3);
    assert_eq!(
        fixture
            .paths(SearchOptions {
                patterns: vec!["^soil[.]nc$".into()],
                basename: true,
                regex: true,
                ..Default::default()
            })
            .len(),
        1
    );
    let idx = &fixture.cfg.index[0];
    assert!(index_search::is_rust_index(&idx.database).unwrap());
    assert_eq!(update(idx, None, false).unwrap().scanned, 0);
}

#[test]
fn scoped_updates_limits_and_offline_queries() {
    let fixture = Fixture::new();
    let idx = &fixture.cfg.index[0];
    // Directory change detection intentionally uses whole seconds.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::rename(
        idx.root.join("nested/rain.nc"),
        idx.root.join("nested/new.nc"),
    )
    .unwrap();
    fs::write(idx.root.join("later.nc"), b"").unwrap();
    fs_updatedb::indexer::build_indexes(
        &fixture.cfg,
        &[],
        &[idx.root.join("nested")],
        false,
        true,
        1,
    )
    .unwrap();
    assert!(fixture.query("rain.nc").is_empty());
    assert_eq!(fixture.query("new.nc").len(), 1);
    assert!(fixture.query("later.nc").is_empty());
    let all = fixture.query("*");
    let limited = fixture.paths(SearchOptions {
        patterns: vec!["*".into()],
        basename: true,
        offset: 1,
        limit: Some(2),
        ..Default::default()
    });
    assert_eq!(limited, all[1..3]);
    fs::rename(&idx.root, fixture.base.join("offline")).unwrap();
    assert_eq!(fixture.query("*"), all);
    assert!(update(idx, None, false).is_err());
}

#[test]
fn refresh_after_external_moves_ignores_reused_parent_stamps() {
    let fixture = Fixture::new();
    let idx = &fixture.cfg.index[0];
    let stamp_as_current = |parents: &[&str]| {
        let db = rusqlite::Connection::open(&idx.database).unwrap();
        for parent in parents {
            let stamp =
                fs_locate::platform::directory_stamp(&fs::metadata(idx.root.join(parent)).unwrap());
            let path = path_bytes(std::path::Path::new(parent));
            assert_eq!(
                db.execute(
                    "UPDATE directories SET stamp=? WHERE path=?",
                    (stamp, path.as_ref())
                )
                .unwrap(),
                1
            );
        }
    };
    let refresh = |source, target| {
        fs_updatedb::indexer::refresh_moved(&fixture.cfg, source, target, 1).unwrap()
    };

    let source = idx.root.join("soil.nc");
    let target = idx.root.join("nested/moved.nc");
    fs::rename(&source, &target).unwrap();
    stamp_as_current(&["", "nested"]);
    refresh(&source, Some(&target));
    assert!(fixture.query("soil.nc").is_empty());
    assert_eq!(
        fixture.query("moved.nc"),
        [path_bytes(&target).into_owned()]
    );

    let source = idx.root.join("nested");
    let target = idx.root.join("renamed");
    fs::rename(&source, &target).unwrap();
    stamp_as_current(&[""]);
    refresh(&source, Some(&target));
    assert_eq!(
        fixture.query("rain.nc"),
        [path_bytes(&target.join("rain.nc")).into_owned()]
    );
    assert!(!source.exists());
    assert!(target.is_dir());

    let source = target.join("moved.nc");
    fs::rename(&source, fixture.base.join("outside.nc")).unwrap();
    stamp_as_current(&["renamed"]);
    refresh(&source, None);
    assert!(fixture.query("moved.nc").is_empty());
}

#[test]
fn statistics_match_paths_and_survive_offline_roots() {
    let fixture = Fixture::new();
    let idx = &fixture.cfg.index[0];
    let mut n = 1; // The indexed root itself.
    index_search::directory_counts(idx, |_, count| {
        n += count;
        Ok(())
    })
    .unwrap();
    assert_eq!(n as usize, fixture.query("*").len());
    stats::refresh(&fixture.cfg, &[]).unwrap();
    let connection = rusqlite::Connection::open(fixture.base.join("stats.db")).unwrap();
    let total: i64 = connection
        .query_row(
            "SELECT total FROM selections WHERE key='[\"test\"]'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(total, n);
    let root: Vec<u8> = connection
        .query_row(
            "SELECT path FROM directories WHERE path=?",
            [path_bytes(&idx.root).as_ref()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(root, path_bytes(&idx.root).as_ref());
    drop(connection);
    fs::rename(&idx.root, fixture.base.join("offline")).unwrap();
    stats::refresh(&fixture.cfg, &[]).unwrap();
}

#[cfg(windows)]
#[test]
fn windows_path_patterns_and_scopes() {
    let fixture = Fixture::new();
    let idx = &fixture.cfg.index[0];
    let paths = fixture.paths(SearchOptions {
        patterns: vec!["*".into()],
        path: Some(idx.root.join("nested")),
        ..Default::default()
    });
    assert_eq!(
        paths,
        [
            path_bytes(&idx.root.join("nested")).into_owned(),
            path_bytes(&idx.root.join("nested/rain.nc")).into_owned(),
        ]
    );
    let query = index_search::Query::new(&SearchOptions {
        patterns: vec![idx.root.join("nested").into_os_string()],
        ..Default::default()
    })
    .unwrap();
    let mut count = 0;
    index_search::visit(idx, &query, |_| {
        count += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(count, 2); // Directory record and its file.
    assert!(fs_updatedb::indexer::build_indexes(&fixture.cfg, &[], &[], false, false, 1).is_err());
}
