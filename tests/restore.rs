//! Integration tests for `rgit restore`.

mod common;

use common::Pair;

#[test]
fn restore_worktree_uses_the_index_as_default_source() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.write("f.txt", "staged\n");
        repo.git_ok(&["add", "f.txt"]);
        repo.write("f.txt", "worktree\n");
    });

    pair.git.git_ok(&["restore", "f.txt"]);
    pair.rgit.rgit_ok(&["restore", "f.txt"]);

    pair.assert_parity("restored worktree diff", &["diff", "--", "f.txt"]);
    pair.assert_parity("restored staged diff", &["diff", "--cached", "--", "f.txt"]);
    pair.assert_parity("restore status", &["status", "--porcelain"]);
    pair.assert_parity("restore index", &["ls-files", "-s"]);
}

#[test]
fn restore_staged_reverts_the_index_to_head() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("tracked.txt", "base\n");
        repo.write("delete.txt", "delete\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.write("tracked.txt", "staged\n");
        repo.git_ok(&["add", "tracked.txt"]);
        repo.write("new.txt", "new\n");
        repo.git_ok(&["add", "new.txt"]);
        repo.git_ok(&["rm", "--cached", "delete.txt"]);
    });

    pair.git.git_ok(&["restore", "--staged", "."]);
    pair.rgit.rgit_ok(&["restore", "--staged", "."]);

    pair.assert_parity("unstaged index", &["ls-files", "-s"]);
    pair.assert_parity("unstaged status", &["status", "--porcelain"]);
    pair.assert_parity("unstaged cached diff", &["diff", "--cached"]);
}

#[test]
fn restore_staged_and_worktree_from_explicit_source_removes_absent_paths() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("base.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.write("new.txt", "new\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "add new"]);
    });

    pair.git.git_ok(&[
        "restore", "--staged", "--worktree", "--source=HEAD~1", "new.txt",
    ]);
    pair.rgit.rgit_ok(&[
        "restore", "--staged", "--worktree", "--source=HEAD~1", "new.txt",
    ]);

    pair.assert_parity("source-restore index", &["ls-files", "-s"]);
    pair.assert_parity("source-restore status", &["status", "--porcelain"]);
    pair.assert_parity("source-restore tree", &["ls-tree", "-r", "HEAD"]);
}

#[test]
fn restore_worktree_from_explicit_source_leaves_index_alone() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "old\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "old"]);
        repo.write("f.txt", "new\n");
        repo.git_ok(&["commit", "-qam", "new"]);
    });

    pair.git.git_ok(&["restore", "--source=HEAD~1", "f.txt"]);
    pair.rgit.rgit_ok(&["restore", "--source=HEAD~1", "f.txt"]);

    pair.assert_parity("explicit-source worktree diff", &["diff", "--", "f.txt"]);
    pair.assert_parity("explicit-source cached diff", &["diff", "--cached", "--", "f.txt"]);
    pair.assert_parity("explicit-source status", &["status", "--porcelain"]);
}
