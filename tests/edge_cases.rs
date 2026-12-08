//! Edge cases of the rgit contract: empty commits, unborn HEAD, executable
//! bits, nested paths and symlinks.
//!
//! Paired repositories are driven by system git and rgit respectively, then
//! inspected with system git as the verifier. Platform-specific cases are
//! compiled only where the platform supports them.

mod common;

use common::{Pair, TestRepo, assert_failure, assert_same, stdout};

#[test]
fn empty_commit_is_rejected_without_allow_empty() {
    let pair = Pair::new();
    pair.both(|repo| repo.write("a.txt", "one\n"));
    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.git.git_ok(&["commit", "-m", "first"]);
    pair.rgit.rgit_ok(&["commit", "-m", "first"]);

    // System git is the oracle for the rejection itself.
    assert_failure(
        "git commit with no changes",
        &pair.git.try_git(&["commit", "-m", "nothing changed"]),
    );

    let rgit = pair.rgit.try_rgit(&["commit", "-m", "nothing changed"]);
    assert_failure("rgit commit with no changes", &rgit);
    assert!(
        !rgit.stdout.is_empty() || !rgit.stderr.is_empty(),
        "rgit must explain why the empty commit was rejected"
    );
    assert_eq!(
        pair.rgit.git_ok(&["rev-list", "--count", "HEAD"]),
        "1",
        "a rejected commit must not create a commit object"
    );
    assert_eq!(
        pair.rgit.git_ok(&["status", "--porcelain"]),
        "",
        "a rejected commit must leave the index untouched"
    );
}

#[test]
fn allow_empty_creates_a_commit_with_the_parent_tree() {
    let pair = Pair::new();
    pair.both(|repo| repo.write("a.txt", "one\n"));
    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.git.git_ok(&["commit", "-m", "first"]);
    pair.rgit.rgit_ok(&["commit", "-m", "first"]);

    pair.git.git_ok(&["commit", "--allow-empty", "-m", "empty"]);
    pair.rgit
        .rgit_ok(&["commit", "--allow-empty", "-m", "empty"]);

    pair.assert_parity(
        "commit count after --allow-empty",
        &["rev-list", "--count", "HEAD"],
    );
    pair.assert_parity("subjects after --allow-empty", &["log", "--format=%s"]);
    assert_eq!(
        pair.rgit.git_ok(&["rev-parse", "HEAD^{tree}"]),
        pair.rgit.git_ok(&["rev-parse", "HEAD^^{tree}"]),
        "an --allow-empty commit must reuse its parent's tree"
    );
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn allow_empty_first_commit_works() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.rgit_ok(&["commit", "--allow-empty", "-m", "root"]);
    assert_eq!(repo.git_ok(&["rev-list", "--count", "HEAD"]), "1");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn unborn_head_status_matches_git() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);

    assert_same(
        "unborn status --porcelain",
        &repo.git_out(&["status", "--porcelain"]),
        &repo.rgit_out(&["status", "--porcelain"]),
    );
    assert_same(
        "unborn status",
        &repo.git_out(&["status"]),
        &repo.rgit_out(&["status"]),
    );

    repo.write("first.txt", "hello\n");
    assert_same(
        "unborn status with untracked file",
        &repo.git_out(&["status"]),
        &repo.rgit_out(&["status"]),
    );

    repo.rgit_ok(&["add", "first.txt"]);
    assert_same(
        "unborn status with staged file --porcelain",
        &repo.git_out(&["status", "--porcelain"]),
        &repo.rgit_out(&["status", "--porcelain"]),
    );
    assert_same(
        "unborn status with staged file",
        &repo.git_out(&["status"]),
        &repo.rgit_out(&["status"]),
    );
}

#[test]
fn unborn_head_log_fails_without_panicking() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);

    // System git is the oracle: log in an unborn repository is an error.
    assert_failure("git log in unborn repo", &repo.try_git(&["log"]));

    let rgit = repo.try_rgit(&["log"]);
    assert_failure("rgit log in unborn repo", &rgit);
    assert!(
        rgit.stdout.is_empty(),
        "rgit log must not print commits in an unborn repository, got:\n{}",
        stdout(&rgit)
    );
    assert!(
        !rgit.stderr.is_empty(),
        "rgit log must explain the unborn HEAD on stderr"
    );
    assert!(
        !String::from_utf8_lossy(&rgit.stderr).contains("panicked"),
        "rgit log must fail cleanly, not panic; stderr:\n{}",
        String::from_utf8_lossy(&rgit.stderr)
    );
}

#[cfg(unix)]
#[test]
fn executable_bit_is_recorded() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("plain.txt", "plain\n");
        repo.write_exec("run.sh", "#!/bin/sh\necho hi\n");
    });

    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.assert_parity("index modes after add", &["ls-files", "-s"]);

    pair.git.git_ok(&["commit", "-m", "modes"]);
    pair.rgit.rgit_ok(&["commit", "-m", "modes"]);
    pair.assert_parity("tree modes after commit", &["ls-tree", "-r", "HEAD"]);

    let tree = pair.rgit.git_out(&["ls-tree", "-r", "HEAD"]);
    assert!(
        tree.contains("100755 "),
        "executable file must be stored as 100755; tree:\n{tree}"
    );
    assert!(
        tree.contains("100644 "),
        "regular file must be stored as 100644; tree:\n{tree}"
    );
}

#[test]
fn nested_paths_and_spaces_round_trip() {
    let pair = Pair::new();
    let files = [
        "top.txt",
        "a/b/c/d/e/deep.txt",
        "with space/name with space.txt",
    ];
    pair.both(|repo| {
        for file in files {
            repo.write(file, format!("payload for {file}\n"));
        }
    });

    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.assert_parity("index after nested add", &["ls-files", "-s"]);

    pair.git.git_ok(&["commit", "-m", "nested"]);
    pair.rgit.rgit_ok(&["commit", "-m", "nested"]);
    pair.assert_parity("tree after nested commit", &["ls-tree", "-r", "HEAD"]);

    for file in files {
        let spec = format!("HEAD:{file}");
        assert_eq!(
            pair.rgit.git_out(&["cat-file", "blob", &spec]),
            format!("payload for {file}\n"),
            "blob content for {file} differs"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlink_is_recorded_with_mode_120000() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("target.txt", "target\n");
        repo.symlink("link.txt", "target.txt");
    });

    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.assert_parity("index after adding symlink", &["ls-files", "-s"]);

    pair.git.git_ok(&["commit", "-m", "symlink"]);
    pair.rgit.rgit_ok(&["commit", "-m", "symlink"]);
    pair.assert_parity("tree after adding symlink", &["ls-tree", "-r", "HEAD"]);

    let tree = pair.rgit.git_out(&["ls-tree", "-r", "HEAD"]);
    assert!(
        tree.contains("120000 "),
        "symlink must be stored as 120000; tree:\n{tree}"
    );
    assert_eq!(
        pair.rgit.git_out(&["cat-file", "blob", "HEAD:link.txt"]),
        "target.txt",
        "symlink blob must contain the link target"
    );
}
