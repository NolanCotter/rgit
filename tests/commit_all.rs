//! Integration tests for `rgit commit -a` / `--all`.

mod common;

use common::Pair;

#[test]
fn commit_all_stages_tracked_changes_and_deletions_only() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("modify.txt", "before\n");
        repo.write("delete.txt", "delete me\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.write("modify.txt", "after\n");
        std::fs::remove_file(repo.path_of("delete.txt")).expect("remove fixture file");
        repo.write("untracked.txt", "not staged by -a\n");
    });

    pair.git.git_ok(&["commit", "-am", "tracked update"]);
    pair.rgit.rgit_ok(&["commit", "-am", "tracked update"]);

    pair.assert_parity("commit -a object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("commit -a tree", &["ls-tree", "-r", "HEAD"]);
    pair.assert_parity("commit -a index", &["ls-files", "-s"]);
    pair.assert_parity("commit -a status", &["status", "--porcelain"]);
    pair.assert_parity("commit -a reflog", &["reflog", "--format=%gs"]);
}
