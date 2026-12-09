//! Loud refusal for repository and index features rgit cannot safely mutate.

mod common;

use common::{TestRepo, assert_failure, stderr};

fn fixture() -> TestRepo {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "one\n");
    repo.git_ok(&["add", "a.txt"]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo
}

fn assert_loud_refusal(repo: &TestRepo, args: &[&str], needle: &str) {
    let out = repo.try_rgit(args);
    assert_failure(&format!("rgit {}", args.join(" ")), &out);
    assert!(
        stderr(&out).contains(needle),
        "expected stderr to contain {needle:?}\n--- stderr ---\n{}",
        stderr(&out)
    );
}

#[test]
fn split_index_is_refused_for_mutation() {
    let repo = fixture();
    repo.git_ok(&["update-index", "--split-index"]);
    repo.write("b.txt", "two\n");

    assert_loud_refusal(&repo, &["add", "b.txt"], "split index");
    assert_loud_refusal(&repo, &["commit", "-m", "x"], "split index");
}

#[test]
fn sparse_index_is_refused_for_mutation() {
    let repo = fixture();
    repo.git_ok(&["config", "core.sparseCheckout", "true"]);
    repo.write("b.txt", "two\n");

    assert_loud_refusal(&repo, &["add", "b.txt"], "sparse");
    assert_loud_refusal(&repo, &["commit", "-m", "x"], "sparse");
}

#[test]
fn index_v4_is_refused_for_mutation() {
    let repo = fixture();
    repo.git_ok(&["update-index", "--index-version", "4"]);
    repo.write("b.txt", "two\n");

    assert_loud_refusal(&repo, &["add", "b.txt"], "index version 4");
    assert_loud_refusal(&repo, &["commit", "-m", "x"], "index version 4");
}

#[test]
fn sha256_repositories_interoperate_with_git() {
    let repo = TestRepo::new();
    let init = repo.try_git(&["init", "--object-format=sha256"]);
    if !init.status.success() {
        // The system Git oracle does not support SHA-256 on this host.
        return;
    }
    repo.write("a.txt", "one
");
    repo.rgit_ok(&["add", "a.txt"]);
    repo.rgit_ok(&["commit", "-m", "sha256 commit"]);

    let head = repo.git_ok(&["rev-parse", "HEAD"]);
    assert_eq!(head.len(), 64, "SHA-256 HEAD must be 64 hex chars: {head}");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);

    repo.write("a.txt", "two\n");
    assert_eq!(repo.rgit_ok(&["diff", "--name-status"]), "M\ta.txt");
    assert_eq!(repo.rgit_ok(&["cat-file", "-t", "HEAD"]), "commit");

    // rgit can create the same format itself, and the result remains a
    // valid repository to system Git.
    let created = TestRepo::new();
    created.rgit_ok(&["init", "--object-format=sha256"]);
    created.write("created.txt", "created\n");
    created.rgit_ok(&["add", "created.txt"]);
    created.rgit_ok(&["commit", "-m", "created sha256"]);
    assert_eq!(created.git_ok(&["rev-parse", "HEAD"]).len(), 64);
    created.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn partial_clone_repositories_are_refused() {
    let repo = fixture();
    repo.git_ok(&["config", "extensions.partialClone", "origin"]);
    repo.write("b.txt", "two\n");

    assert_loud_refusal(&repo, &["add", "b.txt"], "partial clone");
}
