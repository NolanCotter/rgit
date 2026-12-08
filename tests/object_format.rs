//! Object-format verification: every repository rgit writes must be a valid
//! Git repository.
//!
//! System git is used here only as the verifier (`git fsck`, `git cat-file`,
//! `git status`, `git ls-files`, `git ls-tree`), never to perform an operation
//! that is attributed to rgit.

mod common;

use common::{Pair, TestRepo};

/// Build a small history entirely with rgit.
fn rgit_repo_with_history() -> TestRepo {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("a.txt", "alpha\n");
    repo.write("dir/b.txt", "beta\n");
    #[cfg(unix)]
    {
        repo.write_exec("run.sh", "#!/bin/sh\nexit 0\n");
    }
    repo.rgit_ok(&["add", "."]);
    repo.rgit_ok(&["commit", "-m", "first"]);
    repo.write("a.txt", "alpha changed\n");
    repo.rgit_ok(&["add", "a.txt"]);
    repo.rgit_ok(&["commit", "-m", "second"]);
    repo
}

#[test]
fn rgit_repository_passes_git_fsck() {
    let repo = rgit_repo_with_history();
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    // Every object reachable from HEAD must be present and parseable.
    let objects = repo.git_out(&["rev-list", "--objects", "HEAD"]);
    assert!(
        objects.lines().count() >= 4,
        "expected commits, trees and blobs reachable from HEAD, got:\n{objects}"
    );
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
}

#[test]
fn rgit_objects_are_readable_with_git_cat_file() {
    let repo = rgit_repo_with_history();

    assert_eq!(repo.git_ok(&["cat-file", "-t", "HEAD"]), "commit");
    assert_eq!(repo.git_ok(&["cat-file", "-t", "HEAD^{tree}"]), "tree");

    let commit = repo.git_out(&["cat-file", "-p", "HEAD"]);
    assert!(
        commit.starts_with("tree "),
        "commit object must start with a tree header:\n{commit}"
    );
    assert!(
        commit.contains("\nauthor "),
        "commit object must have an author header:\n{commit}"
    );
    assert!(
        commit.contains("\ncommitter "),
        "commit object must have a committer header:\n{commit}"
    );
    assert!(
        commit.contains("\n\nsecond\n") || commit.ends_with("\nsecond\n"),
        "commit object must carry the commit message:\n{commit}"
    );

    // Every tree entry resolves to an object of the right type.
    let tree = repo.git_out(&["ls-tree", "-r", "HEAD"]);
    assert!(!tree.is_empty(), "HEAD tree must not be empty");
    for line in tree.lines() {
        let path = line
            .split('\t')
            .nth(1)
            .unwrap_or_else(|| panic!("malformed ls-tree line: {line}"));
        let spec = format!("HEAD:{path}");
        let oid = repo.git_ok(&["rev-parse", &spec]);
        let kind = repo.git_ok(&["cat-file", "-t", &oid]);
        assert!(
            kind == "blob",
            "{path} should be a blob, got {kind} ({oid})"
        );
        let size: u64 = repo
            .git_ok(&["cat-file", "-s", &oid])
            .parse()
            .expect("object size is a number");
        assert!(size > 0, "{path} must not be an empty blob");
    }

    // The index written by rgit is readable by git as well.
    let staged = repo.git_out(&["ls-files", "-s"]);
    assert_eq!(
        staged.lines().count(),
        tree.lines().count(),
        "index and HEAD tree must contain the same number of entries\nindex:\n{staged}\ntree:\n{tree}"
    );
}

#[test]
fn rgit_index_is_readable_by_git() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("staged.txt", "staged\n");
    repo.rgit_ok(&["add", "staged.txt"]);

    let entries = repo.git_out(&["ls-files", "-s"]);
    assert_eq!(
        entries.lines().count(),
        1,
        "expected one index entry, got:\n{entries}"
    );
    assert!(
        entries.starts_with("100644 "),
        "regular file must be staged as 100644:\n{entries}"
    );
    assert_eq!(
        repo.git_out(&["status", "--porcelain"]),
        "A  staged.txt\n",
        "git must see exactly the staged addition"
    );
}

#[test]
fn commit_object_bytes_match_git() {
    // Full-compatibility bar: identical content, identity, dates and message
    // must produce the same commit object (and therefore the same object id),
    // not merely an equivalent history.
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("a.txt", "one\n");
        repo.write("dir/b.txt", "two\n");
    });
    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.git.git_ok(&["commit", "-m", "first"]);
    pair.rgit.rgit_ok(&["commit", "-m", "first"]);

    pair.assert_parity("HEAD object id", &["rev-parse", "HEAD"]);
    pair.assert_parity("HEAD commit object", &["cat-file", "-p", "HEAD"]);
    pair.assert_parity("HEAD tree listing", &["ls-tree", "-r", "HEAD"]);
}
