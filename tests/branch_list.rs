//! Integration tests for branch list pattern filtering.

mod common;

use common::{Pair, assert_same, stderr, stdout};

#[test]
fn list_patterns_match_git_for_local_branches() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        for branch in ["feature-one", "feature-two", "topic"] {
            repo.git_ok(&["branch", branch]);
        }
    });

    for args in [
        &["branch", "--list", "feature-*"][..],
        &["branch", "--list", "feature-one", "topic"][..],
        &["branch", "-v", "--list", "feature-*"][..],
    ] {
        let git = pair.git.try_git(args);
        let rgit = pair.rgit.try_rgit(args);
        assert_eq!(git.status.success(), rgit.status.success(), "args: {args:?}");
        assert_same("branch list stdout", &stdout(&git), &stdout(&rgit));
        assert_same("branch list stderr", &stderr(&git), &stderr(&rgit));
    }
}

#[test]
fn list_patterns_match_git_for_remote_branches() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git_ok(&["update-ref", "refs/remotes/origin/dev", "HEAD"]);
    });

    let args = ["branch", "-a", "--list", "origin/main"];
    let git = pair.git.try_git(&args);
    let rgit = pair.rgit.try_rgit(&args);
    assert_eq!(git.status.success(), rgit.status.success());
    assert_same("remote pattern stdout", &stdout(&git), &stdout(&rgit));
    assert_same("remote pattern stderr", &stderr(&git), &stderr(&rgit));
}

fn ancestry_fixture(pair: &Pair) {
    pair.both(|repo| {
        let main = repo.git_ok(&["symbolic-ref", "--short", "HEAD"]);
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["branch", "feature"]);
        repo.git_ok(&["branch", "topic"]);
        repo.git_ok(&["checkout", "-q", "topic"]);
        repo.write("topic.txt", "topic\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "topic"]);
        repo.git_ok(&["checkout", "-q", &main]);
        repo.write("main.txt", "main\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "main"]);
    });
}

#[test]
fn contains_and_no_contains_match_git() {
    let pair = Pair::new();
    ancestry_fixture(&pair);

    for args in [
        &["branch", "--contains"][..],
        &["branch", "--contains", "HEAD"][..],
        &["branch", "--contains=HEAD"][..],
        &["branch", "--contains", "feature"][..],
        &["branch", "--no-contains", "feature"][..],
        &["branch", "--no-contains", "HEAD"][..],
    ] {
        let git = pair.git.try_git(args);
        let rgit = pair.rgit.try_rgit(args);
        assert_eq!(git.status.success(), rgit.status.success(), "args: {args:?}");
        assert_same("contains stdout", &stdout(&git), &stdout(&rgit));
        assert_same("contains stderr", &stderr(&git), &stderr(&rgit));
    }
}

#[test]
fn merged_and_no_merged_match_git() {
    let pair = Pair::new();
    ancestry_fixture(&pair);

    for args in [
        &["branch", "--merged"][..],
        &["branch", "--merged", "HEAD"][..],
        &["branch", "--merged=HEAD"][..],
        &["branch", "--no-merged"][..],
        &["branch", "--list", "fea*", "--merged"][..],
        &["branch", "-v", "--no-merged"][..],
    ] {
        let git = pair.git.try_git(args);
        let rgit = pair.rgit.try_rgit(args);
        assert_eq!(git.status.success(), rgit.status.success(), "args: {args:?}");
        assert_same("merged stdout", &stdout(&git), &stdout(&rgit));
        assert_same("merged stderr", &stderr(&git), &stderr(&rgit));
    }
}
