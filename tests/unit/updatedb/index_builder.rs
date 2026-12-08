use super::*;
use crate::config::Filters;
use fs_core::index_store::{BlockReader, open_read};
use fs_locate::{
    index_search::{Query, visit},
    search::SearchOptions,
};
use std::os::unix::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, PermissionsExt},
};

// Incremental-update tests mutate in a later second: subsecond changes are
// intentionally outside the directory stamp's detection guarantee.
fn next_stamp_second() {
    std::thread::sleep(Duration::from_millis(1100));
}

struct Fixture {
    _workspace: PathBuf,
    idx: IndexConfig,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let workspace =
            std::env::temp_dir().join(format!("nasfind-native-{}-{nonce}", std::process::id()));
        let root = workspace.join("files");
        fs::create_dir_all(&root).unwrap();
        Self {
            idx: IndexConfig {
                name: "native".into(),
                root,
                database: workspace.join("native.db"),
                update_database: None,
                search_database: None,
                filters: Filters::default(),
            },
            _workspace: workspace,
        }
    }
    fn query(
        &self,
        patterns: &[&str],
        basename: bool,
        ignore_case: bool,
        regex: bool,
    ) -> Vec<Vec<u8>> {
        let options = SearchOptions {
            patterns: patterns.iter().map(Into::into).collect(),
            basename,
            ignore_case,
            regex,
            ..Default::default()
        };
        let mut result = Vec::new();
        visit(&self.idx, &Query::new(&options).unwrap(), |path| {
            result.push(path.to_vec());
            Ok(true)
        })
        .unwrap();
        result.sort();
        result
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self._workspace).ok();
    }
}

#[test]
fn basename_predicate_runs_before_full_paths_and_keeps_block_validation() {
    let fixture = Fixture::new();
    for name in ["report.csv", "report.csv.bak", "other.txt"] {
        fs::write(fixture.idx.root.join(name), b"").unwrap();
    }
    update(&fixture.idx, None, false).unwrap();
    use std::sync::atomic::{AtomicUsize, Ordering};
    let full_checks = AtomicUsize::new(0);
    let mut result = Vec::new();
    fs_core::index_store::visit_filtered(
        &fixture.idx,
        &[],
        false,
        |_| {
            full_checks.fetch_add(1, Ordering::Relaxed);
            true
        },
        |name| name.ends_with(b".csv"),
        |path| {
            result.push(path.to_vec());
            Ok(true)
        },
        1,
    )
    .unwrap();
    assert_eq!(full_checks.load(Ordering::Relaxed), 1);
    assert_eq!(
        result,
        [fixture
            .idx
            .root
            .join("report.csv")
            .as_os_str()
            .as_bytes()
            .to_vec()]
    );
    let connection = rusqlite::Connection::open(&fixture.idx.database).unwrap();
    connection.execute("UPDATE blocks SET n=n+1", []).unwrap();
    assert!(
        fs_core::index_store::visit_filtered(
            &fixture.idx,
            &[],
            true,
            |_| true,
            |_| false,
            |_| Ok(true),
            1,
        )
        .is_err()
    );
}

#[test]
fn varints_roundtrip_and_reject_corruption() {
    let ids = [1, 127, 128, 99999, u32::MAX as u64, u64::MAX];
    assert_eq!(unpack(&pack(&ids)).unwrap(), ids);
    assert!(unpack(&[128]).is_err());
    assert!(unpack(&[255; 11]).is_err());
    assert!(unpack(&[1, 0]).is_err());
}

#[test]
fn byte_safe_search_matches_reference_for_literals_globs_and_regex() {
    let fixture = Fixture::new();
    for name in [
        "soil_ERA5.nc",
        "SOIL.csv",
        "a.txt",
        "rain_2019.tif",
        "rain_2020.tif",
        "中文.nc",
        "line\nfile.nc",
    ] {
        fs::write(fixture.idx.root.join(name), b"").unwrap();
    }
    // APFS rejects non-UTF-8 names; the codec test below still covers raw bytes.
    let invalid = if cfg!(target_os = "macos") {
        std::ffi::OsString::from("bad_apfs.nc")
    } else {
        std::ffi::OsString::from_vec(b"bad_\xff.nc".to_vec())
    };
    fs::write(fixture.idx.root.join(invalid), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    let mut all: Vec<_> = fs::read_dir(&fixture.idx.root)
        .unwrap()
        .map(|entry| entry.unwrap().path().as_os_str().as_bytes().to_vec())
        .collect();
    all.push(fixture.idx.root.as_os_str().as_bytes().to_vec());
    for (patterns, regex) in [
        (vec!["soil"], false),
        (vec!["SOIL"], false),
        (vec!["nc"], false),
        (vec!["*.nc"], false),
        (vec!["*rain_20[12]?*.tif"], false),
        (vec!["*rain_20[!0]?*.tif"], false),
        (vec!["nc", "soil"], false),
        (vec!["bad"], false),
        (vec!["中文"], false),
        (vec!["line"], false),
        (vec!["a"], false),
        (vec![""], false),
        (vec!["rain_20(19|20)[.]tif$"], true),
    ] {
        for basename in [false, true] {
            for ignore_case in [false, true] {
                let options = SearchOptions {
                    patterns: patterns.iter().map(Into::into).collect(),
                    basename,
                    ignore_case,
                    regex,
                    ..Default::default()
                };
                let query = Query::new(&options).unwrap();
                let mut expected: Vec<_> =
                    all.iter().filter(|p| query.matches(p)).cloned().collect();
                expected.sort();
                assert_eq!(
                    fixture.query(&patterns, basename, ignore_case, regex),
                    expected,
                    "{patterns:?} basename={basename} ignore_case={ignore_case}"
                );
            }
        }
    }
    assert_eq!(fixture.query(&["bad"], true, false, false).len(), 1);
    assert_eq!(fixture.query(&["SOIL"], true, true, false).len(), 2);
}

#[test]
fn bulk_build_creates_complete_indexes_and_deduplicated_postings() {
    let fixture = Fixture::new();
    for name in ["zzzzzz.nc", "ZZZzzz.txt", "aaaaaaa.dat"] {
        fs::write(fixture.idx.root.join(name), b"").unwrap();
    }
    update(&fixture.idx, None, false).unwrap();
    let zzz = trigram_keys(b"zzz").next().unwrap();
    for removed in [false, true] {
        if removed {
            next_stamp_second();
            fs::remove_file(fixture.idx.root.join("zzzzzz.nc")).unwrap();
            update(&fixture.idx, None, false).unwrap();
        }
        let connection = open_read(&fixture.idx.database).unwrap();
        let indexed: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='directory_blocks'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexed, 1);
        let frequency: i64 = connection
            .query_row("SELECT n FROM postings WHERE gram=?", [zzz], |r| r.get(0))
            .unwrap();
        assert_eq!(frequency, 1); // Repeated/folded grams counted once per block.
        let mut statement = connection.prepare("SELECT data,n FROM postings").unwrap();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            assert_eq!(
                unpack(row.get_ref(0).unwrap().as_blob().unwrap())
                    .unwrap()
                    .len(),
                row.get::<_, i64>(1).unwrap() as usize
            );
        }
    }
    assert_eq!(fixture.query(&["zzz"], true, true, false).len(), 1);
}

#[test]
fn reuse_checks_descendants_and_handles_deletion_and_rename() {
    let fixture = Fixture::new();
    let nested = fixture.idx.root.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("before.nc"), b"").unwrap();
    let first = update(&fixture.idx, None, false).unwrap();
    assert_eq!(first.scanned, 2);
    let second = update(&fixture.idx, None, false).unwrap();
    assert_eq!(second.scanned, 0);
    assert_eq!(second.reused, 2);
    next_stamp_second();
    fs::rename(nested.join("before.nc"), nested.join("after.nc")).unwrap();
    let changed = update(&fixture.idx, None, false).unwrap();
    assert_eq!(changed.scanned, 1);
    assert_eq!(changed.reused, 1);
    assert!(fixture.query(&["before.nc"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["after.nc"], true, false, false).len(), 1);
    next_stamp_second();
    fs::remove_dir_all(nested).unwrap();
    update(&fixture.idx, None, false).unwrap();
    assert!(fixture.query(&["after.nc"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["*"], false, false, false).len(), 1);
}

#[test]
fn no_change_update_preserves_database_fingerprint() {
    let fixture = Fixture::new();
    fs::write(fixture.idx.root.join("file.nc"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    let before = fs::metadata(&fixture.idx.database).unwrap();
    let bytes = fs::read(&fixture.idx.database).unwrap();
    for jobs in [1, 4] {
        let report = update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        let after = fs::metadata(&fixture.idx.database).unwrap();
        assert_eq!(report.entries, 2);
        assert_eq!(report.scanned, 0);
        assert_eq!(report.reused, 1);
        assert_eq!(
            (before.len(), before.mtime(), before.mtime_nsec()),
            (after.len(), after.mtime(), after.mtime_nsec())
        );
        assert_eq!(fs::read(&fixture.idx.database).unwrap(), bytes);
    }
}

#[test]
fn old_database_without_optional_count_cache_stays_unchanged() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.idx.root.join("nested/deep")).unwrap();
    fs::write(fixture.idx.root.join("nested/deep/file.nc"), b"").unwrap();
    let first = update(&fixture.idx, None, false).unwrap();
    Connection::open(&fixture.idx.database)
        .unwrap()
        .execute_batch(
            "DROP TRIGGER fs_count_insert; DROP TRIGGER fs_count_delete;
         DROP TRIGGER fs_count_update; DELETE FROM meta WHERE key='entry_count';",
        )
        .unwrap();
    let before = fs::read(&fixture.idx.database).unwrap();
    let metadata = fs::metadata(&fixture.idx.database).unwrap();
    for jobs in [1, 4] {
        let report = update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(report.entries, first.entries);
        assert_eq!(report.scanned, 0);
        assert_eq!(report.reused, 3);
        assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
        assert_eq!(
            fs::metadata(&fixture.idx.database)
                .unwrap()
                .modified()
                .unwrap(),
            metadata.modified().unwrap()
        );
    }
}

#[test]
fn count_cache_tracks_scoped_changes_and_full_directory_deletions() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.idx.root.join("left/deep")).unwrap();
    fs::create_dir_all(fixture.idx.root.join("right/deep")).unwrap();
    fs::write(fixture.idx.root.join("left/deep/old.nc"), b"").unwrap();
    fs::write(fixture.idx.root.join("right/deep/keep.nc"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    next_stamp_second();
    fs::write(fixture.idx.root.join("left/deep/new.nc"), b"").unwrap();
    let scoped =
        update_with_jobs(&fixture.idx, Some(&fixture.idx.root.join("left")), false, 4).unwrap();
    assert_eq!(
        scoped.entries as usize,
        fixture.query(&["*"], false, false, false).len()
    );
    fs::remove_dir_all(fixture.idx.root.join("left")).unwrap();
    let deleted = update_with_jobs(&fixture.idx, None, false, 4).unwrap();
    assert_eq!(deleted.entries, 4);
    let before = fs::read(&fixture.idx.database).unwrap();
    let unchanged = update_with_jobs(&fixture.idx, None, false, 4).unwrap();
    assert_eq!(unchanged.entries, deleted.entries);
    assert_eq!(unchanged.scanned, 0);
    assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
    assert_eq!(
        incremental::cached_entry_count(&open_read(&fixture.idx.database).unwrap()).unwrap(),
        Some(deleted.entries)
    );
}

#[test]
fn exclusions_rebuild_when_changed_and_do_not_follow_symlinks() {
    let mut fixture = Fixture::new();
    fs::create_dir(fixture.idx.root.join("ignored dir")).unwrap();
    fs::write(fixture.idx.root.join("ignored dir/hidden.nc"), b"").unwrap();
    fs::write(fixture.idx.root.join("kept.nc"), b"").unwrap();
    std::os::unix::fs::symlink(&fixture.idx.root, fixture.idx.root.join("loop")).unwrap();
    fixture.idx.filters.exclude_dirs = vec!["ignored dir".into()];
    update(&fixture.idx, None, false).unwrap();
    assert!(fixture.query(&["hidden"], true, false, false).is_empty());
    fixture.idx.filters.exclude_dirs.clear();
    update(&fixture.idx, None, false).unwrap();
    assert_eq!(fixture.query(&["hidden"], true, false, false).len(), 1);
    assert_eq!(fixture.query(&["loop"], true, false, false).len(), 1);
    fs::create_dir(fixture.idx.root.join("ignored dir-other")).unwrap();
    fs::write(fixture.idx.root.join("ignored dir-other/kept.nc"), b"").unwrap();
    fixture.idx.filters.exclude_paths = vec![PathBuf::from("ignored dir")];
    update(&fixture.idx, None, false).unwrap();
    assert!(fixture.query(&["hidden"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["kept.nc"], true, false, false).len(), 2);
}

#[test]
fn stricter_exclusions_preserve_old_names_and_paths_regardless_of_order() {
    let mut fixture = Fixture::new();
    fixture.idx.filters.exclude_dirs = vec!["old".into()];
    fixture.idx.filters.exclude_paths = vec!["cache".into(), "中文".into()];
    let old = filter_key(&fixture.idx).unwrap();
    for (names, paths, expected) in [
        (vec!["old"], vec!["cache", "中文"], true),
        (vec!["new", "old"], vec!["cache", "中文"], true),
        (vec!["new"], vec!["cache", "中文"], false),
        (vec!["old"], vec!["中文", "cache"], true),
        (vec!["old"], vec!["cache", "other"], false),
        (vec!["old"], vec!["cache"], false),
        (vec!["old"], vec!["cache", "中文", "other"], true),
    ] {
        fixture.idx.filters.exclude_dirs = names.into_iter().map(String::from).collect();
        fixture.idx.filters.exclude_paths = paths.into_iter().map(PathBuf::from).collect();
        assert_eq!(
            added_path_exclusions(Some(&old), &fixture.idx).is_some(),
            expected
        );
    }
    assert!(added_path_exclusions(None, &fixture.idx).is_none());
    assert!(added_path_exclusions(Some(b"invalid"), &fixture.idx).is_none());
}

#[test]
fn added_directory_exclusions_prune_stored_subtrees_and_only_rescan_parents() {
    for jobs in [1, 4] {
        let mut fixture = Fixture::new();
        for name in ["raw/deep/raw", "kept/deep", "raw-other"] {
            fs::create_dir_all(fixture.idx.root.join(name)).unwrap();
            fs::write(fixture.idx.root.join(name).join("shared.nc"), b"").unwrap();
        }
        // A file with the excluded basename must remain indexed.
        fs::write(fixture.idx.root.join("kept/raw"), b"").unwrap();
        update(&fixture.idx, None, false).unwrap();
        let connection = Connection::open(&fixture.idx.database).unwrap();
        let kept_blocks = || {
            connection
                .prepare(
                    "SELECT b.id,b.data FROM blocks b JOIN directories d ON d.id=b.directory
                 WHERE d.path=x'6b657074' ORDER BY b.id",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let before = kept_blocks();
        assert!(!before.is_empty());
        fixture.idx.filters.exclude_dirs.push("raw".into());
        let report = update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(report.scanned, 1, "only root contains an excluded child");
        assert_eq!(report.reused, 3);
        assert_eq!(
            kept_blocks(),
            before,
            "unaffected blocks must not be rewritten"
        );
        assert_eq!(fixture.query(&["shared.nc"], true, false, false).len(), 2);
        assert_eq!(fixture.query(&["raw"], true, false, false).len(), 2);
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM directories", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            4
        );
        let all_blocks = connection
            .prepare("SELECT id FROM blocks")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0).map(|id| id as u64))
            .unwrap()
            .collect::<rusqlite::Result<HashSet<_>>>()
            .unwrap();
        let mut statement = connection.prepare("SELECT data,n FROM postings").unwrap();
        for row in statement
            .query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)? as usize))
            })
            .unwrap()
        {
            let (data, n) = row.unwrap();
            let ids = unpack(&data).unwrap();
            assert_eq!(ids.len(), n);
            assert!(ids.iter().all(|id| all_blocks.contains(id)));
        }
        let before_noop = fs::read(&fixture.idx.database).unwrap();
        assert_eq!(
            update_with_jobs(&fixture.idx, None, false, jobs)
                .unwrap()
                .scanned,
            0
        );
        assert_eq!(fs::read(&fixture.idx.database).unwrap(), before_noop);
        // Removing an exclusion must discover previously omitted descendants.
        fixture.idx.filters.exclude_dirs.clear();
        update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(fixture.query(&["shared.nc"], true, false, false).len(), 3);
    }
}

#[test]
fn added_path_exclusions_prune_subtrees_and_files_without_rewriting_other_directories() {
    for jobs in [1, 4] {
        let mut fixture = Fixture::new();
        for name in ["raw/deep", "kept/deep", "raw-other", "already"] {
            fs::create_dir_all(fixture.idx.root.join(name)).unwrap();
            fs::write(fixture.idx.root.join(name).join("shared.nc"), b"").unwrap();
        }
        fs::write(fixture.idx.root.join("kept/hidden.nc"), b"").unwrap();
        fs::write(fixture.idx.root.join("kept/visible.nc"), b"").unwrap();
        fixture.idx.filters.exclude_paths = vec!["already".into(), "kept/deep/absent.nc".into()];
        update(&fixture.idx, None, false).unwrap();
        let connection = Connection::open(&fixture.idx.database).unwrap();
        let untouched = || {
            connection
                .prepare(
                    "SELECT b.id,b.data FROM blocks b JOIN directories d ON d.id=b.directory
                 WHERE d.path IN (?1,?2) ORDER BY b.id",
                )
                .unwrap()
                .query_map(
                    params![b"kept/deep".as_slice(), b"raw-other".as_slice()],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
                )
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let before = untouched();
        assert!(!before.is_empty());
        // Mix relative/absolute paths, nested exclusions and a file exclusion.
        fixture.idx.filters.exclude_paths.extend([
            "raw".into(),
            fixture.idx.root.join("raw/deep"),
            fixture.idx.root.join("kept/hidden.nc"),
        ]);
        let report = update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(report.scanned, 2, "only root and kept need rereading");
        assert_eq!(report.reused, 2);
        assert_eq!(untouched(), before);
        assert!(fixture.query(&["hidden.nc"], true, false, false).is_empty());
        assert_eq!(fixture.query(&["shared.nc"], true, false, false).len(), 2);
        assert_eq!(fixture.query(&["visible.nc"], true, false, false).len(), 1);
        assert_eq!(fixture.query(&["raw"], true, false, false).len(), 1);
        // Compare all filenames and indexed queries to an independent fresh build.
        let mut fresh = fixture.idx.clone();
        fresh.database = fixture.idx.database.with_file_name("fresh.db");
        let built = update_with_jobs(&fresh, None, false, jobs).unwrap();
        assert_eq!(report.entries, built.entries);
        for pattern in ["*", "shared.nc", "raw", "visible", "hidden.nc"] {
            let options = SearchOptions {
                patterns: vec![pattern.into()],
                basename: true,
                ..Default::default()
            };
            let mut expected = Vec::new();
            visit(&fresh, &Query::new(&options).unwrap(), |path| {
                expected.push(path.to_vec());
                Ok(true)
            })
            .unwrap();
            expected.sort();
            assert_eq!(fixture.query(&[pattern], true, false, false), expected);
        }
        fixture.idx.filters.exclude_paths.reverse();
        let reordered = update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(reordered.scanned, 0);
        assert_eq!(reordered.reused, 4);
        let before_noop = fs::read(&fixture.idx.database).unwrap();
        assert_eq!(
            update_with_jobs(&fixture.idx, None, false, jobs)
                .unwrap()
                .scanned,
            0
        );
        assert_eq!(fs::read(&fixture.idx.database).unwrap(), before_noop);
        fixture.idx.filters.exclude_paths = vec!["already".into(), "kept/deep/absent.nc".into()];
        update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(fixture.query(&["shared.nc"], true, false, false).len(), 3);
        assert_eq!(fixture.query(&["hidden.nc"], true, false, false).len(), 1);
    }
}

#[test]
fn added_nonexistent_directory_exclusion_does_not_rescan() {
    let mut fixture = Fixture::new();
    fs::write(fixture.idx.root.join("kept.nc"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    fixture.idx.filters.exclude_dirs.push("not-present".into());
    assert_eq!(update(&fixture.idx, None, false).unwrap().scanned, 0);
    let before = fs::read(&fixture.idx.database).unwrap();
    assert_eq!(update(&fixture.idx, None, false).unwrap().scanned, 0);
    assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
}

#[test]
fn partial_update_preserves_other_subtrees_and_rollback_preserves_old_index() {
    let fixture = Fixture::new();
    for name in ["left", "right"] {
        fs::create_dir(fixture.idx.root.join(name)).unwrap();
        fs::write(fixture.idx.root.join(name).join("old.nc"), b"").unwrap();
    }
    update(&fixture.idx, None, false).unwrap();
    next_stamp_second();
    fs::write(fixture.idx.root.join("left/new.nc"), b"").unwrap();
    fs::write(fixture.idx.root.join("right/new.nc"), b"").unwrap();
    update(&fixture.idx, Some(&fixture.idx.root.join("left")), false).unwrap();
    assert_eq!(fixture.query(&["new.nc"], true, false, false).len(), 1);
    let before = fs::read(&fixture.idx.database).unwrap();
    assert!(update(&fixture.idx, Some(&fixture.idx.root.join("missing")), false).is_err());
    assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
    assert_eq!(fixture.query(&["old.nc"], true, false, false).len(), 2);
}

#[test]
fn symbolic_root_preserves_logical_paths_without_following_child_links() {
    let mut fixture = Fixture::new();
    fs::write(fixture.idx.root.join("file.nc"), b"").unwrap();
    let alias = fixture._workspace.join("alias");
    std::os::unix::fs::symlink(&fixture.idx.root, &alias).unwrap();
    fixture.idx.root = alias.clone();
    update(&fixture.idx, None, false).unwrap();
    assert_eq!(
        fixture.query(&["file.nc"], true, false, false),
        vec![alias.join("file.nc").as_os_str().as_bytes().to_vec()]
    );
    assert_eq!(update(&fixture.idx, None, false).unwrap().scanned, 0);
}

#[test]
fn malformed_queries_fail_and_limits_stop_visiting() {
    let fixture = Fixture::new();
    fs::write(fixture.idx.root.join("file.txt"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    assert!(
        Query::new(&SearchOptions {
            patterns: vec!["(".into()],
            regex: true,
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        Query::new(&SearchOptions {
            patterns: vec!["[bad".into()],
            ..Default::default()
        })
        .is_err()
    );
    let query = Query::new(&SearchOptions {
        patterns: vec!["*".into()],
        ..Default::default()
    })
    .unwrap();
    let mut count = 0;
    assert!(
        !visit(&fixture.idx, &query, |_| {
            count += 1;
            Ok(false)
        })
        .unwrap()
    );
    assert_eq!(count, 1);
}

#[test]
fn blocks_cover_boundaries_and_never_combine_different_filenames() {
    let fixture = Fixture::new();
    for number in 0..65 {
        fs::write(fixture.idx.root.join(format!("entry_{number:03}.nc")), b"").unwrap();
    }
    fs::write(fixture.idx.root.join("soil.txt"), b"").unwrap();
    fs::write(fixture.idx.root.join("rain.csv"), b"").unwrap();
    assert_eq!(update(&fixture.idx, None, false).unwrap().entries, 68);
    let connection = open_read(&fixture.idx.database).unwrap();
    let blocks: i64 = connection
        .query_row("SELECT count(*) FROM blocks WHERE directory!=0", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(blocks, 3);
    drop(connection);
    assert!(
        fixture
            .query(&["soil", "csv"], true, false, false)
            .is_empty()
    );
    for number in [0, 31, 32, 63, 64] {
        let name = format!("entry_{number:03}.nc");
        assert_eq!(fixture.query(&[&name], true, false, false).len(), 1);
        assert_eq!(
            fixture
                .query(&[&format!("files/{name}")], false, false, false)
                .len(),
            1
        );
    }
    next_stamp_second();
    fs::remove_file(fixture.idx.root.join("entry_032.nc")).unwrap();
    fs::rename(
        fixture.idx.root.join("entry_064.nc"),
        fixture.idx.root.join("renamed.nc"),
    )
    .unwrap();
    update(&fixture.idx, None, false).unwrap();
    assert!(fixture.query(&["entry_032"], true, false, false).is_empty());
    assert!(fixture.query(&["entry_064"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["renamed"], true, false, false).len(), 1);
    assert_eq!(fixture.query(&["entry"], true, false, false).len(), 63);
}

#[test]
fn block_codec_preserves_raw_bytes_and_rejects_corruption() {
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    connection
        .execute("INSERT INTO meta(key,value) VALUES ('root',?)", [b"/root"])
        .unwrap();
    connection
        .execute(
            "INSERT INTO directories(path,stamp) VALUES (?,?)",
            params![b"", b""],
        )
        .unwrap();
    let mut encoder = BlockEncoder::new().unwrap();
    let mut postings = HashMap::new();
    let data = b"bad_\xff.nc\0line\nfile.txt\0";
    write_block(
        &connection,
        1,
        data,
        2,
        b"/root/",
        &mut postings,
        &mut encoder,
    )
    .unwrap();
    let query = Query::new(&SearchOptions {
        patterns: vec!["*".into()],
        ..Default::default()
    })
    .unwrap();
    let mut reader = BlockReader::new().unwrap();
    let mut read = || {
        let mut found = Vec::new();
        let mut statement = connection
            .prepare("SELECT data,directory,size,n FROM blocks")
            .unwrap();
        let mut rows = statement.query([]).unwrap();
        reader.visit(
            rows.next().unwrap().unwrap(),
            &connection,
            false,
            &|path| query.matches(path),
            &mut |path| {
                found.push(path.to_vec());
                Ok(true)
            },
        )?;
        Ok::<_, anyhow::Error>(found)
    };
    assert_eq!(
        read().unwrap(),
        vec![
            b"/root/bad_\xff.nc".to_vec(),
            b"/root/line\nfile.txt".to_vec()
        ]
    );
    for sql in [
        "UPDATE blocks SET n=3",
        "UPDATE blocks SET n=2,size=-1",
        "UPDATE blocks SET size=4194305",
        "UPDATE blocks SET size=1",
        "UPDATE blocks SET size=25,data=X'ff'",
    ] {
        connection.execute_batch(sql).unwrap();
        assert!(read().is_err(), "{sql}");
    }
}

#[test]
fn posting_batch_flushes_and_merges_sorted_unique_ids() {
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    let mut batch = PostingBatch::default();
    let mut codec = DirectoryGrams::new(&connection).unwrap();
    batch
        .add(
            &connection,
            1,
            HashMap::from([(123, (1..=262_144).collect())]),
            &mut codec,
        )
        .unwrap();
    assert_eq!(batch.count, 0);
    batch
        .add(
            &connection,
            2,
            HashMap::from([(123, vec![262_145])]),
            &mut codec,
        )
        .unwrap();
    batch.flush(&connection).unwrap();
    let (data, n): (Vec<u8>, i64) = connection
        .query_row("SELECT data,n FROM postings WHERE gram=123", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(n, 262_145);
    assert_eq!(unpack(&data).unwrap(), (1..=262_145).collect::<Vec<_>>());
}

#[test]
fn posting_batch_merges_removals_and_reused_ids_in_order() {
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    for (gram, ids) in [(1, vec![1, 2]), (2, vec![2])] {
        connection
            .execute(
                "INSERT INTO postings VALUES (?,?,?)",
                params![gram, pack(&ids), ids.len() as i64],
            )
            .unwrap();
    }
    let mut batch = PostingBatch::default();
    let mut codec = DirectoryGrams::new(&connection).unwrap();
    batch.remove(&connection, vec![1, 2], &[2]).unwrap();
    batch
        .add(
            &connection,
            1,
            HashMap::from([(1, vec![2, 3]), (3, vec![2])]),
            &mut codec,
        )
        .unwrap();
    // Remove an addition that has not been flushed, then reuse the ID again.
    batch.remove(&connection, vec![1, 3], &[2]).unwrap();
    batch
        .add(
            &connection,
            2,
            HashMap::from([(1, vec![2]), (4, vec![2])]),
            &mut codec,
        )
        .unwrap();
    let original: Vec<u8> = connection
        .query_row("SELECT data FROM postings WHERE gram=1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        unpack(&original).unwrap(),
        vec![1, 2],
        "writes must be batched"
    );
    batch.flush(&connection).unwrap();
    let postings = connection
        .prepare("SELECT gram,data FROM postings ORDER BY gram")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .unwrap()
        .map(|row| {
            let (gram, data) = row.unwrap();
            (gram, unpack(&data).unwrap())
        })
        .collect::<Vec<_>>();
    assert_eq!(postings, vec![(1, vec![1, 2, 3]), (4, vec![2])]);
    assert_eq!(batch.count, 0);
    assert!(batch.lists.is_empty());
    assert!(batch.removed.is_empty());
}

#[test]
fn fresh_posting_table_keeps_slots_stable_across_growth() {
    let mut table = FreshPostingTable::default();
    let keys = [0, 1, 255, 256, 257, 65535, 65536, 0xffff00, 0xffffff];
    for (index, gram) in keys.into_iter().enumerate() {
        assert!(table.get(gram).is_none());
        table.get_or_insert(gram).last = index as u64 + 1;
    }
    // Grow the entry vector without moving any slot's logical index.
    for gram in 0x120000..0x120200 {
        table.get_or_insert(gram).last = u64::from(gram);
    }
    for (index, gram) in keys.into_iter().enumerate() {
        assert_eq!(table.get(gram).unwrap().last, index as u64 + 1);
        table.get_or_insert(gram).count += 1;
        assert_eq!(table.get(gram).unwrap().count, 1);
    }
    for gram in 0x120000..0x120200 {
        assert_eq!(table.get(gram).unwrap().last, u64::from(gram));
    }
    assert_eq!(table.entries.len(), keys.len() + 512);
    assert!(table.get(2).is_none()); // Empty slot in an allocated page.
    assert!(table.get(0x800000).is_none()); // Unallocated page.
    assert!(table.get(1 << 24).is_none());
}

#[test]
fn block_encoder_reuses_buffers_without_retaining_previous_bytes() {
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    let mut encoder = BlockEncoder::new().unwrap();
    let mut large = vec![b'A'; 4096];
    large.push(0);
    let mut compressed_capacity = 0;
    let mut suffix_capacity = 0;
    for (index, data) in [large.as_slice(), b"x\0", b"bad_\xff\0line\nname\0"]
        .into_iter()
        .enumerate()
    {
        let mut postings = HashMap::new();
        let n = data.iter().filter(|&&byte| byte == 0).count();
        write_block(&connection, 0, data, n, b"", &mut postings, &mut encoder).unwrap();
        let compressed: Vec<u8> = connection
            .query_row(
                "SELECT data FROM blocks WHERE id=?",
                [connection.last_insert_rowid()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            zstd::bulk::decompress(&compressed, data.len()).unwrap(),
            data
        );
        let expected: HashSet<_> = data[..data.len() - 1]
            .split(|&byte| byte == 0)
            .flat_map(trigram_keys)
            .collect();
        assert_eq!(postings.keys().copied().collect::<HashSet<_>>(), expected);
        if index == 0 {
            compressed_capacity = encoder.compressed.capacity();
            suffix_capacity = encoder.suffix.capacity();
        }
        assert_eq!(encoder.compressed.capacity(), compressed_capacity);
        assert_eq!(encoder.suffix.capacity(), suffix_capacity);
    }
}

#[test]
fn fresh_postings_encode_once_and_publish_only_at_finish() {
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    let mut fresh = FreshPostings::default();
    fresh
        .add(&connection, HashMap::from([(123, vec![1, 127, 128])]))
        .unwrap();
    fresh
        .add(
            &connection,
            HashMap::from([(123, vec![99999]), (456, vec![200000])]),
        )
        .unwrap();
    assert_eq!(fresh.segments, 0);
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM postings", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    fresh.finish(&connection).unwrap();
    for (gram, ids) in [(123, vec![1, 127, 128, 99999]), (456, vec![200000])] {
        let (data, n): (Vec<u8>, i64) = connection
            .query_row("SELECT data,n FROM postings WHERE gram=?", [gram], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(data, pack(&ids));
        assert_eq!(n as usize, ids.len());
    }
}

#[test]
fn fresh_posting_spills_concatenate_delta_streams_without_reencoding() {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch("PRAGMA temp_store=FILE;").unwrap();
    schema(&connection).unwrap();
    let mut fresh = FreshPostings {
        byte_limit: 4,
        ..Default::default()
    };
    fresh
        .add(
            &connection,
            HashMap::from([(123, vec![1, 127, 128, 99999])]),
        )
        .unwrap();
    assert_eq!(fresh.segments, 1);
    assert_eq!(fresh.buffered_bytes, 0);
    fresh
        .add(
            &connection,
            HashMap::from([(123, vec![u32::MAX as u64]), (456, vec![10, 20])]),
        )
        .unwrap();
    assert_eq!(fresh.segments, 2);
    fresh
        .add(&connection, HashMap::from([(123, vec![u64::MAX])]))
        .unwrap();
    assert_eq!(fresh.segments, 3);
    // Leave an unspilled tail and a gram that was absent from the middle spill.
    fresh
        .add(&connection, HashMap::from([(456, vec![21])]))
        .unwrap();
    assert_eq!(fresh.buffered_bytes, 1);
    fresh.finish(&connection).unwrap();
    for (gram, ids) in [
        (123, vec![1, 127, 128, 99999, u32::MAX as u64, u64::MAX]),
        (456, vec![10, 20, 21]),
    ] {
        let (data, n): (Vec<u8>, i64) = connection
            .query_row("SELECT data,n FROM postings WHERE gram=?", [gram], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(data, pack(&ids));
        assert_eq!(unpack(&data).unwrap(), ids);
        assert_eq!(n as usize, ids.len());
    }
    let temporary: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_temp_master WHERE name='fresh_posting_segments'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(temporary, 0);
}

#[test]
fn fresh_directory_stream_matches_full_path_grams_across_spills() {
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    let mut writer = PostingWriter::Fresh(FreshPostings {
        byte_limit: 1,
        ..Default::default()
    });
    let mut encoder = BlockEncoder::new().unwrap();
    let mut oracle: HashMap<u32, Vec<u64>> = HashMap::new();
    for directory in 1..=3 {
        let prefix = format!("/root/shared_{directory}/").into_bytes();
        let common = grams(&prefix);
        let mut postings = writer.directory(&common);
        let mut directory_keys = HashSet::new();
        // The last directory is empty; it must still have a reverse-gram row.
        if directory != 3 {
            for data in [
                b"shared_shared_abc\0bad_\xff.nc\0".as_slice(),
                b"shared_abc\0xyz\0".as_slice(),
            ] {
                write_block(
                    &connection,
                    directory,
                    data,
                    2,
                    &prefix,
                    &mut postings,
                    &mut encoder,
                )
                .unwrap();
                let id = connection.last_insert_rowid() as u64;
                let mut block_keys = HashSet::new();
                for name in data[..data.len() - 1].split(|&byte| byte == 0) {
                    let mut path = prefix.clone();
                    path.extend_from_slice(name);
                    block_keys.extend(trigram_keys(&path));
                }
                for gram in block_keys {
                    directory_keys.insert(u64::from(gram));
                    oracle.entry(gram).or_default().push(id);
                }
            }
        }
        postings
            .finish(
                &connection,
                directory,
                &mut DirectoryGrams::new(&connection).unwrap(),
            )
            .unwrap();
        let data: Vec<u8> = connection
            .query_row(
                "SELECT data FROM directory_grams WHERE directory=?",
                [directory],
                |row| row.get(0),
            )
            .unwrap();
        let mut expected: Vec<_> = directory_keys.into_iter().collect();
        expected.sort_unstable();
        assert_eq!(unpack(&data).unwrap(), expected);
    }
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM postings", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    writer.flush(&connection).unwrap();
    let mut select = connection
        .prepare("SELECT gram,data,n FROM postings")
        .unwrap();
    let mut rows = select.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let gram: u32 = row.get(0).unwrap();
        let expected = oracle.remove(&gram).unwrap();
        let data: Vec<u8> = row.get(1).unwrap();
        assert_eq!(data, pack(&expected));
        assert_eq!(row.get::<_, i64>(2).unwrap() as usize, expected.len());
    }
    assert!(oracle.is_empty());
}

#[test]
fn fresh_postings_reject_nonmonotonic_ids_even_after_spilling() {
    for limit in [1, usize::MAX] {
        for invalid in [9, 10] {
            let connection = Connection::open_in_memory().unwrap();
            schema(&connection).unwrap();
            let mut fresh = FreshPostings {
                byte_limit: limit,
                ..Default::default()
            };
            fresh
                .add(&connection, HashMap::from([(123, vec![10])]))
                .unwrap();
            assert!(
                fresh
                    .add(&connection, HashMap::from([(123, vec![invalid])]))
                    .is_err()
            );
        }
    }
}

#[test]
fn fresh_posting_spills_and_final_rows_roll_back_together() {
    let mut connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    {
        let transaction = connection.transaction().unwrap();
        let mut fresh = FreshPostings {
            byte_limit: 1,
            ..Default::default()
        };
        fresh
            .add(&transaction, HashMap::from([(123, vec![1, 2])]))
            .unwrap();
        fresh.finish(&transaction).unwrap();
        // Drop the transaction without commit, as on a scan failure.
    }
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM postings", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM sqlite_temp_master", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn fresh_build_bulk_directory_index_preserves_unique_paths() {
    let fixture = Fixture::new();
    update(&fixture.idx, None, false).unwrap();
    let connection = Connection::open(&fixture.idx.database).unwrap();
    assert!(
        connection
            .execute(
                "INSERT INTO directories(path,stamp) VALUES (?,?)",
                params![b"", b""]
            )
            .is_err()
    );
    let indexed: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='directory_paths'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(indexed, 1);
}

#[test]
fn fresh_scanner_preserves_order_filters_and_symlink_rules() {
    let mut fixture = Fixture::new();
    for name in ["a", "b", "z", "z/child", "hidden", "blocked"] {
        fs::create_dir_all(fixture.idx.root.join(name)).unwrap();
    }
    std::os::unix::fs::symlink(&fixture.idx.root, fixture.idx.root.join("loop")).unwrap();
    fixture.idx.filters.exclude_dirs = vec!["hidden".into()];
    fixture.idx.filters.exclude_paths = vec![PathBuf::from("blocked")];
    let mut scanner = scan::Scanner::new(
        &fixture.idx.root,
        &fixture.idx.root,
        ScanRules::new(&fixture.idx),
    )
    .unwrap();
    let mut paths = Vec::new();
    while let Some(directory) = scanner.next().unwrap() {
        assert_eq!(
            directory.before,
            scan::read_stamp(&directory.path, &fixture.idx.root).unwrap()
        );
        assert!(
            directory
                .entries
                .windows(2)
                .all(|pair| pair[0].0 < pair[1].0)
        );
        paths.push(
            directory
                .path
                .strip_prefix(&fixture.idx.root)
                .unwrap()
                .to_path_buf(),
        );
    }
    assert_eq!(paths, ["", "z", "z/child", "b", "a"].map(PathBuf::from));
    // The writer applies the same filters to stored records as the producer
    // applies to traversal. A symlink remains a record, never a traversal child.
    let report = update(&fixture.idx, None, false).unwrap();
    assert_eq!(report.scanned, 5);
    assert!(fixture.query(&["hidden"], false, false, false).is_empty());
    assert!(fixture.query(&["blocked"], false, false, false).is_empty());
    assert_eq!(fixture.query(&["loop"], true, false, false).len(), 1);
}

#[test]
fn fresh_scanner_batches_large_directories_and_cancels_cleanly() {
    let fixture = Fixture::new();
    let mut expected = Vec::new();
    for i in (0..600).rev() {
        let name = format!("entry_{i:04}_{}", "x".repeat(220));
        fs::write(fixture.idx.root.join(&name), b"").unwrap();
        expected.push(std::ffi::OsString::from(name));
    }
    expected.sort();
    let mut scanner = scan::Scanner::new(
        &fixture.idx.root,
        &fixture.idx.root,
        ScanRules::new(&fixture.idx),
    )
    .unwrap();
    let directory = scanner.next().unwrap().unwrap();
    assert_eq!(
        directory
            .entries
            .into_iter()
            .map(|(name, is_dir)| {
                assert!(!is_dir);
                name
            })
            .collect::<Vec<_>>(),
        expected
    );
    assert!(scanner.next().unwrap().is_none());
    // Error/early-return cleanup must disconnect before joining the worker.
    drop(
        scan::Scanner::new(
            &fixture.idx.root,
            &fixture.idx.root,
            ScanRules::new(&fixture.idx),
        )
        .unwrap(),
    );
    let mut missing = scan::Scanner::new(
        &fixture.idx.root,
        &fixture.idx.root.join("missing"),
        ScanRules::new(&fixture.idx),
    )
    .unwrap();
    assert!(missing.next().is_err());
}

#[test]
fn compressed_reverse_grams_support_replacement_and_rollback() {
    let fixture = Fixture::new();
    fs::write(fixture.idx.root.join("old.nc"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    {
        let connection = Connection::open(&fixture.idx.database).unwrap();
        // Use the existing raw lists as a dictionary to exercise compressed
        // incremental updates even in a deliberately small filesystem fixture.
        let dictionary: Vec<u8> = connection
            .query_row(
                "SELECT data FROM directory_grams WHERE directory=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO meta(key,value) VALUES ('directory_grams_dictionary',?)",
                [&dictionary],
            )
            .unwrap();
        let mut codec = DirectoryGrams::new(&connection).unwrap();
        let mut rows = connection
            .prepare("SELECT directory,data FROM directory_grams")
            .unwrap();
        let data = rows
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for (directory, raw) in data {
            connection
                .execute("DELETE FROM directory_grams WHERE directory=?", [directory])
                .unwrap();
            codec
                .store(&connection, directory, unpack(&raw).unwrap())
                .unwrap();
        }
        assert!(
            connection
                .query_row(
                    "SELECT count(*) FROM directory_grams WHERE size>0",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap()
                > 0
        );
    }
    let before = fs::read(&fixture.idx.database).unwrap();
    assert!(update(&fixture.idx, Some(&fixture.idx.root.join("missing")), false).is_err());
    assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
    next_stamp_second();
    fs::rename(
        fixture.idx.root.join("old.nc"),
        fixture.idx.root.join("new.nc"),
    )
    .unwrap();
    update(&fixture.idx, None, false).unwrap();
    assert!(fixture.query(&["old.nc"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["new.nc"], true, false, false).len(), 1);
    next_stamp_second();
    fs::remove_file(fixture.idx.root.join("new.nc")).unwrap();
    update(&fixture.idx, None, false).unwrap();
    assert!(fixture.query(&["new.nc"], true, false, false).is_empty());
}

#[test]
fn root_is_stored_once_and_relative_paths_preserve_full_path_search() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.idx.root.join("nested/deep")).unwrap();
    fs::write(fixture.idx.root.join("nested/deep/file.nc"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    let connection = open_read(&fixture.idx.database).unwrap();
    let stored: Vec<Vec<u8>> = connection
        .prepare("SELECT path FROM directories ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        stored,
        [b"".to_vec(), b"nested".to_vec(), b"nested/deep".to_vec()]
    );
    let (data, size): (Vec<u8>, i64) = connection
        .query_row("SELECT data,size FROM blocks WHERE directory=0", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(size, 1);
    assert_eq!(zstd::bulk::decompress(&data, 1).unwrap(), b"\0");
    let filters: Vec<u8> = connection
        .query_row("SELECT value FROM meta WHERE key='filters'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&filters)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let full = fixture.idx.root.join("nested/deep/file.nc");
    assert_eq!(
        fixture.query(&[full.to_str().unwrap()], false, false, false),
        [path_bytes(&full).to_vec()]
    );
    assert_eq!(
        fixture
            .query(&[fixture.idx.root.to_str().unwrap()], false, false, false)
            .len(),
        4
    );
    let before = fs::read(&fixture.idx.database).unwrap();
    assert_eq!(update(&fixture.idx, None, false).unwrap().scanned, 0);
    assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
    next_stamp_second();
    fs::remove_dir_all(fixture.idx.root.join("nested/deep")).unwrap();
    update(&fixture.idx, Some(&fixture.idx.root.join("nested")), false).unwrap();
    assert!(fixture.query(&["file.nc"], true, false, false).is_empty());
}

#[test]
fn relative_paths_validate_components_and_handle_root_boundaries() {
    for root in [b"/".as_slice(), b"/data", b"/data/"] {
        let paths = DirectoryPaths::relative(root.to_vec()).unwrap();
        assert_eq!(paths.resolve(Vec::new()).unwrap(), root);
        let full = Path::new(std::str::from_utf8(root).unwrap()).join("child");
        assert_eq!(paths.encode(&full).unwrap().as_ref(), b"child");
        assert_eq!(
            paths.resolve(b"child".to_vec()).unwrap(),
            path_bytes(&full).as_ref()
        );
        for invalid in [
            b"/absolute".as_slice(),
            b"../outside",
            b"a/../b",
            b"a//b",
            b"./child",
            b"bad\0path",
        ] {
            assert!(paths.resolve(invalid.to_vec()).is_err());
        }
    }
    let paths = DirectoryPaths::relative(b"/data".to_vec()).unwrap();
    assert!(paths.encode(Path::new("/data-other/child")).is_err());
    assert_eq!(
        paths.resolve(b"bad_\xff".to_vec()).unwrap(),
        b"/data/bad_\xff"
    );
}

#[test]
fn unsupported_schemas_are_rejected_without_overwriting() {
    for version in [1, 2, 3, VERSION + 1] {
        let fixture = Fixture::new();
        update(&fixture.idx, None, false).unwrap();
        Connection::open(&fixture.idx.database)
            .unwrap()
            .execute_batch(&format!("PRAGMA user_version={version};"))
            .unwrap();
        let before = fs::read(&fixture.idx.database).unwrap();
        assert!(
            is_rust_index(&fixture.idx.database)
                .unwrap_err()
                .to_string()
                .contains("rebuild")
        );
        let connection = open_read(&fixture.idx.database).unwrap();
        assert!(
            validate(&connection)
                .unwrap_err()
                .to_string()
                .contains("rebuild")
        );
        assert!(update(&fixture.idx, None, false).is_err());
        let options = SearchOptions {
            patterns: vec!["*".into()],
            ..Default::default()
        };
        assert!(visit(&fixture.idx, &Query::new(&options).unwrap(), |_| Ok(true)).is_err());
        assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
    }
}

#[test]
fn database_inside_root_is_excluded_and_can_be_updated() {
    let mut fixture = Fixture::new();
    fixture.idx.database = fixture.idx.root.join("index.db");
    fs::write(fixture.idx.root.join("keep.txt"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    assert!(fixture.query(&["index.db"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["keep.txt"], true, false, false).len(), 1);
    next_stamp_second();
    fs::write(fixture.idx.root.join("next.txt"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    assert_eq!(fixture.query(&["next.txt"], true, false, false).len(), 1);
    assert!(
        fixture
            .query(&["index.db-journal"], true, false, false)
            .is_empty()
    );
}

#[test]
fn unreadable_directory_is_skipped_and_previous_entries_are_kept() {
    let fixture = Fixture::new();
    let blocked = fixture.idx.root.join("blocked");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("hidden.txt"), b"").unwrap();
    fs::write(fixture.idx.root.join("visible.txt"), b"").unwrap();
    update(&fixture.idx, None, false).unwrap();
    let mut perms = fs::metadata(&blocked).unwrap().permissions();
    perms.set_mode(0o0);
    fs::set_permissions(&blocked, perms).unwrap();
    let readable = fs::read_dir(&blocked).is_ok();
    if readable {
        let mut perms = fs::metadata(&blocked).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&blocked, perms).unwrap();
        return;
    }
    next_stamp_second();
    fs::write(fixture.idx.root.join("later.txt"), b"").unwrap();
    let result = update(&fixture.idx, None, false);
    let mut perms = fs::metadata(&blocked).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&blocked, perms).unwrap();
    result.unwrap();
    assert_eq!(fixture.query(&["hidden.txt"], true, false, false).len(), 1);
    assert_eq!(fixture.query(&["later.txt"], true, false, false).len(), 1);
}

#[test]
fn unreadable_new_directories_do_not_leave_unindexed_rows_or_write_on_retry() {
    for jobs in [1, 4] {
        let fixture = Fixture::new();
        let blocked = fixture.idx.root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("hidden.txt"), b"").unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o0)).unwrap();
        if fs::read_dir(&blocked).is_ok() {
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();
            continue;
        }
        let result = (|| -> Result<_> {
            update_with_jobs(&fixture.idx, None, false, jobs)?;
            let before = fs::read(&fixture.idx.database)?;
            let first = update_with_jobs(&fixture.idx, None, false, jobs)?;
            let second = update_with_jobs(&fixture.idx, None, false, jobs)?;
            Ok((before, first, second))
        })();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();
        let (before, first, second) = result.unwrap();
        for report in [first, second] {
            assert_eq!(report.scanned, 0);
            assert_eq!(report.reused, 1);
            assert_eq!(report.skipped, 1);
        }
        assert_eq!(fs::read(&fixture.idx.database).unwrap(), before);
        let connection = open_read(&fixture.idx.database).unwrap();
        let directories: i64 = connection
            .query_row("SELECT COUNT(*) FROM directories", [], |row| row.get(0))
            .unwrap();
        assert_eq!(directories, 1);
        assert!(
            fixture
                .query(&["hidden.txt"], true, false, false)
                .is_empty()
        );
        update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(fixture.query(&["hidden.txt"], true, false, false).len(), 1);
    }
}

#[test]
fn incremental_updates_do_not_follow_replaced_child_symlinks() {
    for jobs in [1, 4] {
        let fixture = Fixture::new();
        let nested = fixture.idx.root.join("nested");
        let outside = fixture._workspace.join("outside");
        fs::create_dir(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("old.nc"), b"").unwrap();
        fs::write(outside.join("secret.nc"), b"").unwrap();
        update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        fs::remove_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&outside, &nested).unwrap();
        // Simulate the cached parent stamp matching after a same-second change.
        let connection = Connection::open(&fixture.idx.database).unwrap();
        connection
            .execute(
                "UPDATE directories SET stamp=? WHERE path=?",
                params![
                    stamp(&fs::metadata(&fixture.idx.root).unwrap()),
                    b"".as_slice()
                ],
            )
            .unwrap();
        drop(connection);
        let report = update_with_jobs(&fixture.idx, None, false, jobs).unwrap();
        assert_eq!(report.reused, 1);
        assert_eq!(report.skipped, 1);
        assert!(fixture.query(&["secret.nc"], true, false, false).is_empty());
        assert!(fixture.query(&["old.nc"], true, false, false).is_empty());
    }
}

#[test]
fn scoped_directory_ranges_match_component_prefixes_with_raw_bytes() {
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    connection
        .execute(
            "CREATE UNIQUE INDEX directory_paths ON directories(path)",
            [],
        )
        .unwrap();
    let paths: &[&[u8]] = &[
        b"",
        b"a",
        b"a/child",
        b"a/bad_\xff",
        b"a-other",
        b"ab/child",
        b"a0",
        b"\xff",
        b"\xff/child",
        b"\xff-other",
    ];
    for path in paths {
        connection
            .execute(
                "INSERT INTO directories(path,stamp) VALUES (?,?)",
                params![path, b"".as_slice()],
            )
            .unwrap();
    }
    for scope in [
        b"".as_slice(),
        b"a",
        b"a/",
        b"a///",
        b"a/child",
        b"a/bad_\xff",
        b"\xff",
        b"missing",
    ] {
        let mut actual = scoped_directories(&connection, scope).unwrap();
        actual.sort_unstable_by_key(|(id, _)| *id);
        let expected: Vec<_> = paths
            .iter()
            .enumerate()
            .filter(|(_, path)| {
                path_from_bytes(path)
                    .unwrap()
                    .starts_with(path_from_bytes(scope).unwrap().as_ref())
            })
            .map(|(n, path)| ((n + 1) as i64, path.to_vec()))
            .collect();
        assert_eq!(actual, expected, "scope: {scope:?}");
    }
}

#[test]
fn bounded_parallel_stats_keep_wide_tree_updates_complete() {
    let fixture = Fixture::new();
    for n in 0..256 {
        let directory = fixture.idx.root.join(format!("d{n:02}/child"));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("old.nc"), b"").unwrap();
    }
    update(&fixture.idx, None, false).unwrap();
    let report = update_with_jobs(&fixture.idx, None, false, 4).unwrap();
    assert_eq!(report.reused, 513);
    assert_eq!(report.scanned, 0);
    next_stamp_second();
    fs::remove_file(fixture.idx.root.join("d00/child/old.nc")).unwrap();
    fs::write(fixture.idx.root.join("d00/child/new.nc"), b"").unwrap();
    fs::remove_dir_all(fixture.idx.root.join("d01")).unwrap();
    update_with_jobs(&fixture.idx, None, false, 4).unwrap();
    assert_eq!(fixture.query(&["old.nc"], true, false, false).len(), 254);
    assert_eq!(fixture.query(&["new.nc"], true, false, false).len(), 1);
}

#[test]
fn parallel_scan_visits_the_same_directories() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.idx.root.join("a/child")).unwrap();
    fs::create_dir_all(fixture.idx.root.join("b")).unwrap();
    fs::write(fixture.idx.root.join("a/file.txt"), b"").unwrap();
    let collect = |jobs| {
        let mut scanner = scan::Scanner::with_jobs(
            &fixture.idx.root,
            &fixture.idx.root,
            ScanRules::new(&fixture.idx),
            jobs,
        )
        .unwrap();
        let mut paths = Vec::new();
        while let Some(directory) = scanner.next().unwrap() {
            paths.push(directory.path);
        }
        paths.sort();
        paths
    };
    assert_eq!(collect(1), collect(4));
}
#[test]
fn posting_merge_handles_reused_ids_without_rewriting_identical_lists() {
    assert_eq!(
        merge_posting(&[1, 3, 5, 7], &[1, 3, 7], &[0, 3, 4, 8]),
        vec![0, 3, 4, 5, 8]
    );
    let connection = Connection::open_in_memory().unwrap();
    schema(&connection).unwrap();
    connection
        .execute("INSERT INTO postings VALUES (1,?,2)", [pack(&[1, 2])])
        .unwrap();
    let mut batch = PostingBatch::default();
    batch.remove(&connection, vec![1], &[2]).unwrap();
    batch.lists.insert(1, vec![2]);
    let before = connection.total_changes();
    batch.flush(&connection).unwrap();
    assert_eq!(connection.total_changes(), before);
}

#[test]
fn scoped_rename_preserves_unchanged_blocks_and_exact_postings() {
    use std::collections::BTreeMap;

    let fixture = Fixture::new();
    let root = &fixture.idx.root;
    for n in 0..96 {
        let name = if n == 0 {
            "file_000_shared_oldonly.nc".into()
        } else {
            format!("file_{n:03}_shared.nc")
        };
        fs::write(root.join(name), b"").unwrap();
    }
    update(&fixture.idx, None, false).unwrap();
    let connection = Connection::open(&fixture.idx.database).unwrap();
    let blocks = || {
        connection
            .prepare("SELECT id,data,size,n FROM blocks WHERE directory=1 ORDER BY id")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    (
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ),
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()
            .unwrap()
    };
    let before = blocks();
    assert_eq!(before.len(), 3);
    fs::rename(
        root.join("file_000_shared_oldonly.nc"),
        root.join("unique_newonly.nc"),
    )
    .unwrap();
    update(&fixture.idx, Some(root), false).unwrap();
    let after = blocks();
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        before
            .iter()
            .filter(|(id, data)| after.get(*id) != Some(*data))
            .count(),
        1
    );
    assert_eq!(fixture.query(&["shared"], true, false, false).len(), 95);
    assert!(fixture.query(&["oldonly"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["newonly"], true, false, false).len(), 1);

    // Verify every posting and reverse gram independently, including the root
    // marker and grams shared with untouched blocks.
    let check_postings = || {
        let mut expected = BTreeMap::<u32, Vec<u64>>::new();
        let mut reverse = HashSet::new();
        let root_id: i64 = connection
            .query_row("SELECT id FROM blocks WHERE directory=0", [], |row| {
                row.get(0)
            })
            .unwrap();
        for gram in grams(&path_bytes(root)) {
            expected.entry(gram).or_default().push(root_id as u64);
        }
        for (id, (data, size, n)) in blocks() {
            let mut keys = HashSet::new();
            for name in fs_core::index_store::block_names(&data, size, n).unwrap() {
                let mut full = path_bytes(root).into_owned();
                full.push(b'/');
                full.extend(name);
                keys.extend(grams(&full));
            }
            reverse.extend(keys.iter().copied().map(u64::from));
            for gram in keys {
                expected.entry(gram).or_default().push(id as u64);
            }
        }
        let actual = connection
            .prepare("SELECT gram,data,n FROM postings ORDER BY gram")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .unwrap()
            .map(|row| {
                let (gram, data, n) = row.unwrap();
                let ids = unpack(&data).unwrap();
                assert_eq!(ids.len() as i64, n);
                (gram, ids)
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(actual, expected);
        let mut codec = DirectoryGrams::new(&connection).unwrap();
        assert_eq!(
            codec
                .read(&connection, 1)
                .unwrap()
                .into_iter()
                .collect::<HashSet<_>>(),
            reverse
        );
    };
    check_postings();
    fs::remove_file(root.join("unique_newonly.nc")).unwrap();
    update(&fixture.idx, Some(root), false).unwrap();
    check_postings();
    fs::write(root.join("another_unique.nc"), b"").unwrap();
    update(&fixture.idx, Some(root), false).unwrap();
    check_postings();
    assert_eq!(blocks().len(), 3);
}

#[test]
fn borrowed_listing_diff_reuses_sparse_blocks_with_raw_names() {
    let fixture = Fixture::new();
    let root = &fixture.idx.root;
    for n in (0..96).rev() {
        fs::write(root.join(format!("file_{n:03}.nc")), b"").unwrap();
    }
    update(&fixture.idx, None, false).unwrap();

    // Leave spare space in three distinct blocks, then fill only two holes.
    for n in [0, 32, 64] {
        fs::remove_file(root.join(format!("file_{n:03}.nc"))).unwrap();
    }
    update(&fixture.idx, Some(root), false).unwrap();
    let names = if cfg!(target_os = "macos") {
        ["file_数据.nc".as_bytes(), "file_水文.nc".as_bytes()]
    } else {
        [b"file_\xff.nc".as_slice(), b"file_\xfe.nc".as_slice()]
    };
    for name in names {
        fs::write(root.join(std::ffi::OsString::from_vec(name.to_vec())), b"").unwrap();
    }
    update(&fixture.idx, Some(root), false).unwrap();

    let connection = Connection::open(&fixture.idx.database).unwrap();
    let (blocks, names): (i64, i64) = connection
        .query_row(
            "SELECT count(*), sum(n) FROM blocks WHERE directory=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((blocks, names), (3, 95));
    let mut expected: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| path_bytes(&entry.unwrap().path()).into_owned())
        .collect();
    expected.sort_unstable();
    assert_eq!(fixture.query(&["file_"], true, false, false), expected);
    update(&fixture.idx, Some(root), false).unwrap();
    assert_eq!(fixture.query(&["file_"], true, false, false), expected);
}

#[test]
fn streaming_posting_validation_matches_unpack() {
    use fs_core::index_store::visit_packed_ids;

    let ids = [0, 1, 127, 128, 8192, u64::MAX];
    let encoded = pack(&ids);
    let mut actual = Vec::new();
    visit_packed_ids(&encoded, |id| actual.push(id)).unwrap();
    assert_eq!(actual, ids);
    let mut invalid = pack(&[1, 2, 3]);
    invalid.push(0x80);
    assert!(visit_packed_ids(&invalid, |_| {}).is_err());
    assert!(visit_packed_ids(&[1, 0], |_| {}).is_err());
}

#[test]
fn large_directory_cache_is_lossless_and_invalidated_by_old_writers() {
    let fixture = Fixture::new();
    let root = &fixture.idx.root;
    for n in 0..8192 {
        fs::write(root.join(format!("soil_station_{n:08}_2024.nc")), b"").unwrap();
    }
    update(&fixture.idx, None, false).unwrap();
    let connection = Connection::open(&fixture.idx.database).unwrap();
    let schema_count = |name: &str| -> i64 {
        connection
            .query_row("SELECT count(*) FROM sqlite_schema WHERE name=?", [name], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert_eq!(schema_count("update_block_cache"), 0, "Init remains unchanged");
    update(&fixture.idx, Some(root), false).unwrap();

    let groups = || -> i64 {
        connection
            .query_row("SELECT count(*) FROM update_block_cache", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    let initial_groups = groups();
    assert!(initial_groups > 0, "repetitive filenames should fit the cache budget");
    let mut names = HashSet::new();
    let usage = block_cache::visit(&connection, 1, |_, data, _| {
        for name in data[..data.len() - 1].split(|&b| b == 0) {
            names.insert(name.to_vec());
        }
    })
    .unwrap();
    assert!(usage.hits > 0);
    assert!(usage.block_decodes < 256);
    assert_eq!(names.len(), 8192);
    assert!(names.contains(b"soil_station_00000001_2024.nc".as_slice()));

    fs::rename(
        root.join("soil_station_00000000_2024.nc"),
        root.join("new_unique_name.nc"),
    )
    .unwrap();
    update(&fixture.idx, Some(root), false).unwrap();
    assert!(fixture.query(&["soil_station_00000000"], true, false, false).is_empty());
    assert_eq!(fixture.query(&["new_unique_name"], true, false, false).len(), 1);
    assert_eq!(fixture.query(&["soil_station_"], true, false, false).len(), 8191);

    // Simulate a legacy writer modifying a canonical block. The trigger
    // invalidates only that group, even without any new-code participation.
    let group: i64 = connection
        .query_row("SELECT bucket FROM update_block_cache LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    connection
        .execute(
            "UPDATE blocks SET data=data WHERE id=(SELECT min(id) FROM blocks
             WHERE directory=1 AND id/64=?)",
            [group],
        )
        .unwrap();
    let stale: i64 = connection
        .query_row(
            "SELECT count(*) FROM update_block_cache WHERE directory=1 AND bucket=?",
            [group],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale, 0);
    let usage = block_cache::visit(&connection, 1, |_, _, _| {}).unwrap();
    assert!(usage.misses >= 1);
    assert!(usage.block_decodes >= 1);

    // A broken auxiliary snapshot is repaired from canonical blocks.
    connection
        .execute("UPDATE update_block_cache SET data=x'00' WHERE directory=1", [])
        .unwrap();
    let usage = block_cache::visit(&connection, 1, |_, _, _| {}).unwrap();
    assert_eq!(usage.hits, 0);
    assert_eq!(usage.block_decodes, 256);
    assert_eq!(fixture.query(&["new_unique_name"], true, false, false).len(), 1);

    // Missing invalidation guards invalidate every cache before reuse.
    connection.execute_batch("DROP TRIGGER fs_bc_update;").unwrap();
    let usage = block_cache::visit(&connection, 1, |_, _, _| {}).unwrap();
    assert_eq!(usage.hits, 0);
    assert_eq!(usage.block_decodes, 256);
    assert_eq!(schema_count("fs_bc_update"), 1);
}
