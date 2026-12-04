use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use super::{DirEntry, Result, WalkDir};

struct Tree(PathBuf);

impl Tree {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "walkdir-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Tree(path),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => panic!("could not create {:?}: {}", path, err),
            }
        }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let path = self.0.join(rel);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn file(&self, rel: &str) -> PathBuf {
        let path = self.0.join(rel);
        fs::write(&path, "sample").unwrap();
        path
    }

    fn walker(&self) -> WalkDir {
        WalkDir::new(&self.0).sort_by_file_name()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn assert_paths(
    entries: impl IntoIterator<Item = Result<DirEntry>>,
    root: &Path,
    expected: &[&str],
) {
    let paths: Vec<_> = entries
        .into_iter()
        .map(|entry| {
            let entry = entry.unwrap();
            let rel = entry.path().strip_prefix(root).unwrap();
            assert_eq!(entry.depth(), rel.components().count());
            rel.to_owned()
        })
        .collect();
    let expected: Vec<_> = expected.iter().map(PathBuf::from).collect();
    assert_eq!(expected, paths);
}

fn not_a(entry: &DirEntry) -> bool {
    entry.file_name() != "a"
}

#[test]
fn postorder_rejection_and_direct_skip_keep_siblings() {
    let tree = Tree::new();
    tree.dir("a");
    tree.file("a/file");
    tree.file("b");

    let walker = || tree.walker().contents_first(true).into_iter();
    assert_paths(
        walker().filter_entry(not_a),
        &tree.0,
        &["a/file", "b", ""],
    );
    let mut it = walker();
    for expected in &["a/file", "a"] {
        assert_eq!(
            it.next().unwrap().unwrap().path(),
            tree.0.join(expected)
        );
    }
    it.skip_current_dir();
    assert_paths(it, &tree.0, &["b", ""]);
}

#[test]
fn max_depth_boundary_cannot_prune_parent() {
    let tree = Tree::new();
    tree.dir("a");
    tree.file("a/file");
    tree.file("b");
    let mut it = tree.walker().max_depth(1).into_iter();
    assert_eq!(it.next().unwrap().unwrap().path(), tree.0);
    assert_eq!(it.next().unwrap().unwrap().file_name(), "a");
    it.skip_current_dir();
    assert_paths(it, &tree.0, &["b"]);
    assert_paths(
        tree.walker().max_depth(1).into_iter().filter_entry(not_a),
        &tree.0,
        &["", "b"],
    );
}

#[cfg(windows)]
#[test]
fn filesystem_boundary_cannot_prune_parent() {
    let tree = Tree::new();
    tree.file("a");
    tree.dir("b");
    tree.file("b/child");
    tree.file("c");

    let walk_to_boundary = || {
        let mut it = tree.walker().same_file_system(true).into_iter();
        assert_eq!(it.next().unwrap().unwrap().path(), tree.0);
        assert_eq!(it.next().unwrap().unwrap().file_name(), "a");
        let device = it.root_device.unwrap();
        // Force just the identity mismatch without requiring a second
        // Windows volume. Everything else uses real directory traversal.
        it.root_device = Some(device ^ 1);
        it
    };

    let mut it = walk_to_boundary();
    assert_eq!(it.next().unwrap().unwrap().file_name(), "b");
    it.skip_current_dir();
    assert_paths(it, &tree.0, &["c"]);

    assert_paths(
        walk_to_boundary().filter_entry(|entry| entry.file_name() != "b"),
        &tree.0,
        &["c"],
    );
}

#[test]
fn chained_filters_short_circuit_and_prune() {
    let tree = Tree::new();
    tree.dir("a");
    tree.file("a/inner");
    tree.dir("b");
    tree.file("b/inner");
    tree.file("c");

    let p: fn(&DirEntry) -> bool = not_a;
    assert_paths(
        tree.walker().into_iter().filter_entry(p).filter_entry(p),
        &tree.0,
        &["", "b", "b/inner", "c"],
    );

    let mut first = Vec::new();
    let mut second = Vec::new();
    let it = tree
        .walker()
        .into_iter()
        .filter_entry(|entry| {
            first.push(entry.file_name().to_owned());
            not_a(entry)
        })
        .filter_entry(|entry| {
            second.push(entry.file_name().to_owned());
            entry.file_name() != "b"
        });
    assert_paths(it, &tree.0, &["", "c"]);
    assert_eq!(
        first[1..],
        [OsStr::new("a"), OsStr::new("b"), OsStr::new("c")]
    );
    assert_eq!(second[1..], [OsStr::new("b"), OsStr::new("c")]);

    let mut it = tree.walker().into_iter().filter_entry(p).filter_entry(p);
    assert_eq!(it.next().unwrap().unwrap().path(), tree.0);
    assert_eq!(it.next().unwrap().unwrap().file_name(), "b");
    it.skip_current_dir();
    assert_paths(it, &tree.0, &["c"]);
}

#[test]
fn pruning_avoids_sorting_excluded_children() {
    let tree = Tree::new();
    for subdir in &["a", "b"] {
        tree.dir(subdir);
        tree.file(&format!("{}/first", subdir));
        tree.file(&format!("{}/second", subdir));
    }

    let root_comparisons = Arc::new(AtomicUsize::new(0));
    let a_comparisons = Arc::new(AtomicUsize::new(0));
    let b_comparisons = Arc::new(AtomicUsize::new(0));
    let walker = || {
        let root = tree.0.clone();
        let counts = [
            root_comparisons.clone(),
            a_comparisons.clone(),
            b_comparisons.clone(),
        ];
        WalkDir::new(&tree.0).sort_by(move |a, b| {
            let parent = a.path().parent().unwrap();
            let index = if parent == root {
                0
            } else if parent.file_name() == Some(OsStr::new("a")) {
                1
            } else {
                2
            };
            counts[index].fetch_add(1, Ordering::Relaxed);
            a.file_name().cmp(b.file_name())
        })
    };

    assert_paths(walker().max_depth(0), &tree.0, &[""]);
    assert_eq!(root_comparisons.load(Ordering::Relaxed), 0);
    assert_paths(
        walker().contents_first(true).max_depth(1),
        &tree.0,
        &["a", "b", ""],
    );
    assert!(root_comparisons.load(Ordering::Relaxed) > 0);
    assert_eq!(a_comparisons.load(Ordering::Relaxed), 0);
    assert_eq!(b_comparisons.load(Ordering::Relaxed), 0);

    assert_paths(
        walker().into_iter().filter_entry(not_a),
        &tree.0,
        &["", "b", "b/first", "b/second"],
    );
    assert_eq!(a_comparisons.load(Ordering::Relaxed), 0);
    assert!(b_comparisons.load(Ordering::Relaxed) > 0);
}

#[test]
fn opening_after_yield_surfaces_unpruned_error_once() {
    let tree = Tree::new();
    let a = tree.dir("a");
    tree.file("b");
    let mut it = tree.walker().into_iter().filter_entry(|_| true);
    assert_eq!(it.next().unwrap().unwrap().path(), tree.0);
    assert_eq!(it.next().unwrap().unwrap().path(), a);
    fs::remove_dir(&a).unwrap();
    let err = it.next().unwrap().unwrap_err();
    assert_eq!(err.depth(), 1);
    assert_eq!(err.path(), Some(a.as_path()));
    assert_eq!(err.io_error().unwrap().kind(), io::ErrorKind::NotFound);
    it.skip_current_dir();
    assert_paths(&mut it, &tree.0, &["b"]);
    assert!(it.next().is_none());
}

#[test]
fn max_open_one_handles_nested_and_sibling_frames() {
    let tree = Tree::new();
    tree.dir("a/b/c");
    tree.file("a/b/file");
    tree.dir("sibling/inner");
    tree.file("other");
    let walk = |max_open| {
        let mut paths: Vec<_> = WalkDir::new(&tree.0)
            .contents_first(true)
            .max_open(max_open)
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .collect();
        paths.sort();
        paths
    };

    assert_eq!(walk(1), walk(10));
    assert_eq!(walk(1).len(), 8);
}

#[cfg(windows)]
#[test]
fn root_symlink_postorder_preserves_children_and_identity() {
    use std::os::windows::fs::symlink_dir;

    let tree = Tree::new();
    let root = tree.dir("root/a").parent().unwrap().to_owned();
    tree.file("root/a/file");
    tree.file("root/b");
    let link = tree.0.join("link");
    symlink_dir(&root, &link).unwrap();
    let expected: &[&[&str]] = &[
        &["a/file", "a", "b", ""],
        &["a/file", "a", "b"],
        &["a/file"],
    ];

    for (min_depth, expected) in expected.iter().enumerate() {
        for root in &[&root, &link] {
            assert_paths(
                WalkDir::new(root)
                    .contents_first(true)
                    .min_depth(min_depth)
                    .sort_by_file_name(),
                root,
                expected,
            );
        }
    }

    for follow_root_links in &[false, true] {
        for follow_links in &[false, true] {
            let entries: Vec<_> = WalkDir::new(&link)
                .follow_root_links(*follow_root_links)
                .follow_links(*follow_links)
                .same_file_system(true)
                .into_iter()
                .collect::<Result<_>>()
                .unwrap();
            let root = &entries[0];
            assert_eq!(root.path(), link);
            assert!(root.path_is_symlink());
            assert_eq!(root.file_type().is_symlink(), !follow_links);
            assert_eq!(
                root.metadata().unwrap().is_symlink(),
                !follow_links
            );
            let expected = if *follow_root_links || *follow_links {
                4
            } else {
                1
            };
            assert_eq!(entries.len(), expected);
        }
    }

    // The root is a traversable directory for pruning even when its
    // reported type remains a symlink.
    let mut it = WalkDir::new(&link).into_iter();
    assert!(it.next().unwrap().unwrap().file_type().is_symlink());
    it.skip_current_dir();
    assert!(it.next().is_none());
    let mut it = WalkDir::new(&link)
        .into_iter()
        .filter_entry(|e| e.depth() != 0);
    assert!(it.next().is_none());
}

#[cfg(windows)]
#[test]
fn dangling_unfollowed_root_with_same_file_system() {
    use std::os::windows::fs::symlink_dir;

    let tree = Tree::new();
    let link = tree.0.join("link");
    symlink_dir(tree.0.join("missing"), &link).unwrap();
    for same in &[false, true] {
        let mut it = WalkDir::new(&link)
            .follow_links(false)
            .follow_root_links(false)
            .same_file_system(*same)
            .into_iter();
        let entry = it.next().unwrap().unwrap();
        assert_eq!(entry.path(), link);
        assert!(entry.file_type().is_symlink());
        assert!(it.next().is_none());
    }
    let mut it = WalkDir::new(&link).same_file_system(true).into_iter();
    assert_eq!(
        it.next().unwrap().unwrap_err().path(),
        Some(link.as_path())
    );
    assert!(it.next().is_none());
}

#[cfg(windows)]
#[test]
fn followed_link_to_external_ancestor_is_reported_at_max_open_one() {
    use std::os::windows::fs::symlink_dir;

    let tree = Tree::new();
    let root = tree.dir("root");
    let link = root.join("a");
    symlink_dir(&tree.0, &link).unwrap();
    tree.file("root/b");
    let mut it = WalkDir::new(&root)
        .follow_links(true)
        .max_open(1)
        .sort_by_file_name()
        .into_iter();
    assert_eq!(it.next().unwrap().unwrap().path(), root);
    let err = it.next().unwrap().unwrap_err();
    assert_eq!(err.depth(), 1);
    assert_eq!(err.path(), Some(link.as_path()));
    assert_eq!(
        err.loop_ancestor().unwrap(),
        tree.0.canonicalize().unwrap()
    );
    assert_paths(it, &root, &["b"]);
}

#[cfg(windows)]
#[test]
fn windows_metadata_keeps_snapshot_unless_followed_link() {
    use std::os::windows::fs::symlink_file;

    let tree = Tree::new();
    let file = tree.file("file");
    let snapshot = tree
        .walker()
        .min_depth(1)
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    let link = tree.0.join("link");
    symlink_file(&file, &link).unwrap();
    let linked = WalkDir::new(&link)
        .follow_links(true)
        .into_iter()
        .next()
        .unwrap()
        .unwrap();

    fs::write(&file, "replacement").unwrap();
    assert_eq!(snapshot.metadata().unwrap().len(), 6);
    assert_eq!(linked.metadata().unwrap().len(), 11);
    fs::remove_file(&file).unwrap();
    assert_eq!(snapshot.metadata().unwrap().len(), 6);
    assert_eq!(
        linked.metadata().unwrap_err().io_error().unwrap().kind(),
        io::ErrorKind::NotFound,
    );
}
