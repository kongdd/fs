use super::*;
use crate::config::Filters;
use fs_locate::{
    index_search::{Query, visit},
    search::SearchOptions,
};
use std::path::PathBuf;

struct Fixture {
    workspace: PathBuf,
    idx: IndexConfig,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let workspace =
            std::env::temp_dir().join(format!("fs-mover-{}-{nonce}", std::process::id()));
        let root = workspace.join("files");
        std::fs::create_dir_all(&root).unwrap();
        Self {
            idx: IndexConfig {
                name: "mover".into(),
                root,
                database: workspace.join("mover.db"),
                update_database: None,
                search_database: None,
                filters: Filters::default(),
            },
            workspace,
        }
    }

    fn paths(&self, patterns: &[&str], basename: bool) -> Vec<Vec<u8>> {
        let options = SearchOptions {
            patterns: patterns.iter().map(Into::into).collect(),
            basename,
            ignore_case: false,
            regex: false,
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
        std::fs::remove_dir_all(&self.workspace).ok();
    }
}

fn bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_encoded_bytes().to_vec()
}

#[test]
fn moved_file_is_indexed_at_the_new_path_only() {
    let fixture = Fixture::new();
    let source_dir = fixture.idx.root.join("a");
    let target_dir = fixture.idx.root.join("b");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(source_dir.join("data.txt"), b"x").unwrap();
    std::fs::write(fixture.idx.root.join("keep.txt"), b"y").unwrap();
    crate::index_builder::update(&fixture.idx, None, false).unwrap();
    assert_eq!(
        fixture.paths(&["data.txt"], true),
        [bytes(&source_dir.join("data.txt"))]
    );

    let source = source_dir.join("data.txt");
    let target = target_dir.join("data.txt");
    std::fs::rename(&source, &target).unwrap();
    assert!(move_entry(&fixture.idx, &source, &target).unwrap());

    assert!(fixture.paths(&["a/data"], false).is_empty());
    assert_eq!(fixture.paths(&["data.txt"], true), [bytes(&target)]);
    assert_eq!(
        fixture.paths(&["b/data"], false),
        [bytes(&target)],
        "path trigrams of the new directory must be searchable"
    );
    assert_eq!(
        fixture.paths(&["keep.txt"], true),
        [bytes(&fixture.idx.root.join("keep.txt"))]
    );
}

#[test]
fn renamed_file_keeps_one_entry_in_its_directory() {
    let fixture = Fixture::new();
    std::fs::write(fixture.idx.root.join("old.txt"), b"x").unwrap();
    crate::index_builder::update(&fixture.idx, None, false).unwrap();

    let source = fixture.idx.root.join("old.txt");
    let target = fixture.idx.root.join("new.txt");
    std::fs::rename(&source, &target).unwrap();
    assert!(move_entry(&fixture.idx, &source, &target).unwrap());

    assert!(fixture.paths(&["old.txt"], true).is_empty());
    assert_eq!(fixture.paths(&["new.txt"], true), [bytes(&target)]);
}

#[test]
fn overwritten_target_is_not_indexed_twice() {
    let fixture = Fixture::new();
    let directory = fixture.idx.root.join("a");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("one.txt"), b"x").unwrap();
    std::fs::write(directory.join("two.txt"), b"x").unwrap();
    crate::index_builder::update(&fixture.idx, None, false).unwrap();

    let source = directory.join("one.txt");
    let target = directory.join("two.txt");
    std::fs::rename(&source, &target).unwrap();
    assert!(move_entry(&fixture.idx, &source, &target).unwrap());

    assert_eq!(fixture.paths(&["txt"], true), [bytes(&target)]);
}

#[test]
fn files_outside_the_index_are_left_alone() {
    let fixture = Fixture::new();
    std::fs::write(fixture.idx.root.join("kept.txt"), b"x").unwrap();
    crate::index_builder::update(&fixture.idx, None, false).unwrap();

    let outside = fixture.workspace.join("outside.txt");
    std::fs::write(&outside, b"x").unwrap();
    let moved = fixture.workspace.join("moved.txt");
    std::fs::rename(&outside, &moved).unwrap();
    assert!(!move_entry(&fixture.idx, &outside, &moved).unwrap());

    assert_eq!(
        fixture.paths(&["txt"], true),
        [bytes(&fixture.idx.root.join("kept.txt"))]
    );
}
