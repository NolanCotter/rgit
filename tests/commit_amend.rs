//! Integration tests for `rgit commit --amend`.
//!
//! System git creates deterministic fixtures and verifies the resulting
//! object-level state. The operation under test is performed by rgit in one
//! repository and by system git in the paired oracle repository.

mod common;

use common::{Pair, assert_failure};

#[test]
fn amend_tip_commit_matches_git_and_preserves_author() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("base.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.write("tip.txt", "tip\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&[
            "commit",
            "--author=Original Author <original@example.com>",
            "--date=2006-05-08T10:20:30+0200",
            "-m",
            "tip",
        ]);
        repo.write("tip.txt", "tip amended\n");
    });
    pair.git.git_ok(&["add", "tip.txt"]);
    pair.rgit.rgit_ok(&["add", "tip.txt"]);

    pair.git.git_ok(&["commit", "--amend", "-m", "replacement"]);
    pair.rgit.rgit_ok(&["commit", "--amend", "-m", "replacement"]);

    pair.assert_parity("amended commit object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("amended history ids", &["log", "--format=%H"]);
    pair.assert_parity("amended commit count", &["rev-list", "--count", "HEAD"]);
    pair.assert_parity("amended parent count", &["log", "--format=%P"]);
    pair.assert_parity("amend reflog messages", &["reflog", "--format=%gs"]);
    pair.assert_parity("status after amend", &["status", "--porcelain"]);
}

#[test]
fn amend_no_edit_reuses_original_message() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("base.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "original subject", "-m", "original body"]);
        repo.write("base.txt", "base changed\n");
    });
    pair.git.git_ok(&["add", "base.txt"]);
    pair.rgit.rgit_ok(&["add", "base.txt"]);

    pair.git.git_ok(&["commit", "--amend", "--no-edit"]);
    pair.rgit.rgit_ok(&["commit", "--amend", "--no-edit"]);

    pair.assert_parity("no-edit amended object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("no-edit message", &["log", "--format=%B", "-1"]);
    pair.assert_parity("no-edit root shape", &["log", "--format=%P"]);
    pair.assert_parity("no-edit reflog messages", &["reflog", "--format=%gs"]);
}

#[test]
fn amend_on_unborn_head_is_refused() {
    let pair = Pair::new();
    let git = pair.git.try_git(&["commit", "--amend", "--no-edit"]);
    let rgit = pair.rgit.try_rgit(&["commit", "--amend", "--no-edit"]);
    assert_failure("git amend unborn", &git);
    assert_failure("rgit amend unborn", &rgit);
}
