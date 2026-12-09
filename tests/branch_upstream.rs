//! Integration tests for branch upstream configuration.

mod common;

use common::{Pair, assert_same, stdout};

#[test]
fn set_and_unset_local_upstream_matches_git() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["branch", "feature"]);
    });

    let git = pair.git.git_out(&["branch", "-u", "master", "feature"]);
    let rgit = pair.rgit.rgit_out(&["branch", "-u", "master", "feature"]);
    assert_same("set upstream output", &git, &rgit);
    pair.assert_parity("upstream remote", &["config", "branch.feature.remote"]);
    pair.assert_parity("upstream merge", &["config", "branch.feature.merge"]);

    pair.git.git_ok(&["branch", "--unset-upstream", "feature"]);
    pair.rgit.rgit_ok(&["branch", "--unset-upstream", "feature"]);
    let git = pair.git.try_git(&["config", "--get-regexp", "^branch\\.feature\\."]);
    let rgit = pair.rgit.try_git(&["config", "--get-regexp", "^branch\\.feature\\."]);
    assert_eq!(git.status.success(), rgit.status.success());
    assert_same("unset upstream config", &stdout(&git), &stdout(&rgit));
}

#[test]
fn set_remote_tracking_upstream_matches_git() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["branch", "feature"]);
        repo.git_ok(&["remote", "add", "origin", "."]);
        repo.git_ok(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    });

    let git = pair
        .git
        .git_out(&["branch", "--set-upstream-to=origin/main", "feature"]);
    let rgit = pair
        .rgit
        .rgit_out(&["branch", "--set-upstream-to=origin/main", "feature"]);
    assert_same("set remote upstream output", &git, &rgit);
    pair.assert_parity("remote upstream remote", &["config", "branch.feature.remote"]);
    pair.assert_parity("remote upstream merge", &["config", "branch.feature.merge"]);
}
