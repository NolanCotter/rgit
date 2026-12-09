//! Integration tests for tag containment filters.

mod common;

use common::{Pair, assert_same, stderr, stdout};

fn fixture(pair: &Pair) {
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["tag", "base-light"]);
        repo.git_ok(&["tag", "-a", "base-note", "-m", "base note"]);
        repo.write("f.txt", "base\nsecond\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "second"]);
        repo.git_ok(&["tag", "head-light"]);
        repo.git_ok(&["tag", "-a", "head-note", "-m", "head note"]);
    });
}

#[test]
fn contains_filters_match_git_for_lightweight_and_annotated_tags() {
    let pair = Pair::new();
    fixture(&pair);

    for args in [
        &["tag", "--contains"][..],
        &["tag", "--contains", "HEAD"][..],
        &["tag", "--contains=HEAD"][..],
        &["tag", "--contains", "base-light"][..],
        &["tag", "--no-contains", "base-light"][..],
        &["tag", "--no-contains", "HEAD"][..],
        &["tag", "-l", "--contains", "HEAD", "head-*"][..],
    ] {
        let git = pair.git.try_git(args);
        let rgit = pair.rgit.try_rgit(args);
        assert_eq!(git.status.success(), rgit.status.success(), "args: {args:?}");
        assert_same("tag contains stdout", &stdout(&git), &stdout(&rgit));
        assert_same("tag contains stderr", &stderr(&git), &stderr(&rgit));
    }
}
