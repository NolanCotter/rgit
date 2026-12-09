//! Integration tests for branch copy/rename metadata preservation.

mod common;

use common::{Pair, assert_same, stderr, stdout};

fn fixture_with_topic(pair: &Pair) {
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["branch", "topic"]);
        repo.git_ok(&["config", "branch.topic.remote", "."]);
        repo.git_ok(&["config", "branch.topic.merge", "refs/heads/master"]);
    });
}

#[test]
fn copy_preserves_tip_config_and_reflog() {
    let pair = Pair::new();
    fixture_with_topic(&pair);

    let git = pair.git.try_git(&["branch", "-c", "topic", "copy"]);
    let rgit = pair.rgit.try_rgit(&["branch", "-c", "topic", "copy"]);
    assert_eq!(git.status.success(), rgit.status.success());
    assert_same("copy stdout", &stdout(&git), &stdout(&rgit));
    assert_same("copy stderr", &stderr(&git), &stderr(&rgit));

    pair.assert_parity("branch list after copy", &["branch"]);
    pair.assert_parity("copy tip", &["rev-parse", "copy"]);
    pair.assert_parity(
        "copied branch config",
        &["config", "--get-regexp", "^branch\\.copy\\."],
    );
    pair.assert_parity(
        "copied branch reflog subjects",
        &["reflog", "--format=%gs", "copy"],
    );
    pair.assert_parity(
        "source branch reflog subjects",
        &["reflog", "--format=%gs", "topic"],
    );
}

#[test]
fn rename_moves_config_and_reflog() {
    let pair = Pair::new();
    fixture_with_topic(&pair);

    let git = pair.git.try_git(&["branch", "-m", "topic", "moved"]);
    let rgit = pair.rgit.try_rgit(&["branch", "-m", "topic", "moved"]);
    assert_eq!(git.status.success(), rgit.status.success());
    assert_same("rename stdout", &stdout(&git), &stdout(&rgit));
    assert_same("rename stderr", &stderr(&git), &stderr(&rgit));

    pair.assert_parity("branch list after rename", &["branch"]);
    pair.assert_parity("moved tip", &["rev-parse", "moved"]);
    pair.assert_parity(
        "renamed branch config",
        &["config", "--get-regexp", "^branch\\.moved\\."],
    );
    pair.assert_parity(
        "renamed branch reflog subjects",
        &["reflog", "--format=%gs", "moved"],
    );

    let git_old = pair
        .git
        .try_git(&["config", "--get-regexp", "^branch\\.topic\\."]);
    let rgit_old = pair
        .rgit
        .try_git(&["config", "--get-regexp", "^branch\\.topic\\."]);
    assert_eq!(git_old.status.success(), rgit_old.status.success());
    assert_same(
        "old branch config removed",
        &stdout(&git_old),
        &stdout(&rgit_old),
    );
}

#[test]
fn force_copy_replaces_destination_tip_and_reflog() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "one\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "one"]);
        repo.write("f.txt", "two\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "two"]);
        repo.git_ok(&["branch", "topic"]);
        repo.git_ok(&["branch", "dest", "HEAD~1"]);
    });

    let git = pair.git.try_git(&["branch", "-C", "topic", "dest"]);
    let rgit = pair.rgit.try_rgit(&["branch", "-C", "topic", "dest"]);
    assert_eq!(git.status.success(), rgit.status.success());
    assert_same("force copy stdout", &stdout(&git), &stdout(&rgit));
    assert_same("force copy stderr", &stderr(&git), &stderr(&rgit));
    pair.assert_parity("force-copied tip", &["rev-parse", "dest"]);
    pair.assert_parity(
        "force-copied reflog subjects",
        &["reflog", "--format=%gs", "dest"],
    );
}

#[test]
fn copy_with_one_operand_copies_current_branch() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
    });

    let git = pair.git.try_git(&["branch", "-c", "current-copy"]);
    let rgit = pair.rgit.try_rgit(&["branch", "-c", "current-copy"]);
    assert_eq!(git.status.success(), rgit.status.success());
    assert_same("current copy stdout", &stdout(&git), &stdout(&rgit));
    assert_same("current copy stderr", &stderr(&git), &stderr(&rgit));
    pair.assert_parity("current copy tip", &["rev-parse", "current-copy"]);
    pair.assert_parity("branch list after current copy", &["branch"]);
}
