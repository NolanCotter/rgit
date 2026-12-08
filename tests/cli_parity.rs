//! CLI parity between rgit and system git for `init`, `add`, `commit`, `log`
//! and `status`.
//!
//! Each test drives two identical repositories with the same fixture: system
//! git in one, rgit in the other. Observable state is then read back with
//! system git only (as the verifier) and compared byte for byte.
//!
//! These tests encode the target contract, so they fail while the matching
//! rgit command is still a stub.

mod common;

use common::{Pair, TestRepo, assert_same, assert_success};

fn batch_command(script: &mut Vec<u8>, words: &[&str]) {
    for word in words {
        script.extend_from_slice(word.as_bytes());
        script.push(0);
    }
    script.push(0);
}

#[test]
fn batch_file_per_commit_matches_git_history() {
    let pair = Pair::new();
    let mut script = Vec::new();
    for index in 0..16 {
        let path = format!("sub/file-{index}.txt");
        let message = format!("bench: commit {index}");
        pair.both(|repo| repo.write(&path, format!("commit file {index}\n")));
        pair.git.git_ok(&["add", &path]);
        pair.git.git_ok(&["commit", "-m", &message]);
        batch_command(&mut script, &["add", &path]);
        batch_command(&mut script, &["commit", "-m", &message]);
    }

    let out = pair.rgit.try_rgit_batch(&script);
    assert_success("rgit batch file-per-commit import", &out);

    pair.assert_parity("batch exact HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("batch exact commit ids", &["log", "--format=%H"]);
    pair.assert_parity("batch exact tree ids", &["log", "--format=%T"]);
    pair.assert_parity("batch index entries", &["ls-files", "-s"]);
    pair.assert_parity("batch reflog subjects", &["reflog", "--format=%gs"]);
    pair.assert_parity("batch clean status", &["status", "--porcelain"]);
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn batch_root_import_matches_git_bulk_commit() {
    let pair = Pair::new();
    pair.both(|repo| {
        for dir in 0..4 {
            for index in 0..12 {
                let path = format!("dir{dir}/file-{index}.txt");
                repo.write(&path, format!("bulk file {dir}/{index}\n"));
            }
        }
        repo.write_exec("run.sh", "#!/bin/sh\nexit 0\n");
        #[cfg(unix)]
        repo.symlink("linked.txt", "dir0/file-0.txt");
    });

    pair.git.git_ok(&["add", "."]);
    pair.git.git_ok(&["commit", "-m", "bench: many files"]);
    let mut script = Vec::new();
    batch_command(&mut script, &["add", "."]);
    batch_command(&mut script, &["commit", "-m", "bench: many files"]);
    let out = pair.rgit.try_rgit_batch(&script);
    assert_success("rgit batch root import", &out);

    pair.assert_parity("bulk batch exact HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("bulk batch index entries", &["ls-files", "-s"]);
    pair.assert_parity("bulk batch tree listing", &["ls-tree", "-r", "HEAD"]);
    pair.assert_parity("bulk batch clean status", &["status", "--porcelain"]);
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn batch_second_invocation_reads_packed_parent() {
    // The first batch publishes its objects as a pack, so the second
    // invocation's parent commit exists only inside that pack.
    let pair = Pair::new();
    pair.both(|repo| repo.write("one.txt", "one\n"));
    pair.git.git_ok(&["add", "one.txt"]);
    pair.git.git_ok(&["commit", "-m", "one"]);

    let mut first = Vec::new();
    batch_command(&mut first, &["add", "one.txt"]);
    batch_command(&mut first, &["commit", "-m", "one"]);
    assert_success(
        "rgit batch first invocation",
        &pair.rgit.try_rgit_batch(&first),
    );

    pair.both(|repo| repo.write("two.txt", "two\n"));
    pair.git.git_ok(&["add", "two.txt"]);
    pair.git.git_ok(&["commit", "-m", "two"]);

    let mut second = Vec::new();
    batch_command(&mut second, &["add", "two.txt"]);
    batch_command(&mut second, &["commit", "-m", "two"]);
    assert_success(
        "rgit batch second invocation",
        &pair.rgit.try_rgit_batch(&second),
    );

    pair.assert_parity("two-batch exact HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("two-batch commit ids", &["log", "--format=%H"]);
    pair.assert_parity("two-batch clean status", &["status", "--porcelain"]);
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn batch_on_git_packed_repo_with_deltas() {
    // History is created by git and then repacked with deltas and loose
    // objects pruned, so the parent commit and trees the batch needs are
    // reachable only through pack entries (including delta chains).
    let pair = Pair::new();
    let mut body = String::new();
    for line in 0..120 {
        body.push_str(&format!("line {line} common content here\n"));
    }
    for version in 0..4 {
        let content = format!("{body}version {version}\n");
        pair.both(|repo| repo.write("big.txt", content.clone()));
        pair.git.git_ok(&["add", "big.txt"]);
        let message = format!("v{version}");
        pair.git.git_ok(&["commit", "-m", &message]);
        // Mirror the same commits on the rgit side with system git so both
        // repositories carry identical packed history.
        pair.rgit.git_ok(&["add", "big.txt"]);
        pair.rgit.git_ok(&["commit", "-m", &message]);
    }
    pair.both(|repo| {
        repo.git_ok(&["repack", "-a", "-d", "-f", "--depth=50", "--window=50"]);
        repo.git_ok(&["prune-packed"]);
    });

    pair.both(|repo| repo.write("new.txt", "new\n"));
    pair.git.git_ok(&["add", "new.txt"]);
    pair.git.git_ok(&["commit", "-m", "add new"]);

    let mut script = Vec::new();
    batch_command(&mut script, &["add", "new.txt"]);
    batch_command(&mut script, &["commit", "-m", "add new"]);
    assert_success(
        "rgit batch on packed repo",
        &pair.rgit.try_rgit_batch(&script),
    );

    pair.assert_parity("packed batch exact HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("packed batch commit ids", &["log", "--format=%H"]);
    pair.assert_parity("packed batch tree listing", &["ls-tree", "-r", "HEAD"]);
    pair.assert_parity("packed batch clean status", &["status", "--porcelain"]);
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn init_matches_git_repository_shape() {
    let git = TestRepo::new();
    let rgit = TestRepo::new();
    git.git_ok(&["init"]);
    rgit.rgit_ok(&["init"]);

    for repo in [&git, &rgit] {
        assert!(
            repo.path().join(".git").is_dir(),
            "init must create a .git directory"
        );
        assert!(
            repo.path().join(".git").join("HEAD").is_file(),
            "init must create .git/HEAD"
        );
        // An unborn repository is still a valid repository.
        repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    }

    assert_same(
        "HEAD ref after init",
        &git.git_ok(&["symbolic-ref", "HEAD"]),
        &rgit.git_ok(&["symbolic-ref", "HEAD"]),
    );
    assert_same(
        "work-tree detection after init",
        &git.git_ok(&["rev-parse", "--is-inside-work-tree"]),
        &rgit.git_ok(&["rev-parse", "--is-inside-work-tree"]),
    );
    assert_same(
        "bare detection after init",
        &git.git_ok(&["rev-parse", "--is-bare-repository"]),
        &rgit.git_ok(&["rev-parse", "--is-bare-repository"]),
    );
    assert_same(
        "git dir name after init",
        &git.git_ok(&["rev-parse", "--git-dir"]),
        &rgit.git_ok(&["rev-parse", "--git-dir"]),
    );
    assert_same(
        "porcelain status after init",
        &git.git_out(&["status", "--porcelain"]),
        &rgit.git_out(&["status", "--porcelain"]),
    );
}

#[test]
fn init_with_directory_argument() {
    let git = TestRepo::new();
    let rgit = TestRepo::new();
    git.git_ok(&["init", "project"]);
    rgit.rgit_ok(&["init", "project"]);

    for repo in [&git, &rgit] {
        assert!(
            repo.path().join("project").join(".git").is_dir(),
            "init <dir> must create <dir>/.git"
        );
    }

    let git_project = git.path().join("project");
    let rgit_project = rgit.path().join("project");
    assert_same(
        "HEAD ref in init <dir>",
        &git.git_in_ok(&git_project, &["symbolic-ref", "HEAD"]),
        &rgit.git_in_ok(&rgit_project, &["symbolic-ref", "HEAD"]),
    );
    assert_same(
        "git-dir in init <dir>",
        &git.git_in_ok(&git_project, &["rev-parse", "--git-dir"]),
        &rgit.git_in_ok(&rgit_project, &["rev-parse", "--git-dir"]),
    );
    assert_same(
        "porcelain status in init <dir>",
        &git.git_in_ok(&git_project, &["status", "--porcelain"]),
        &rgit.git_in_ok(&rgit_project, &["status", "--porcelain"]),
    );
}

#[test]
fn add_stages_index_like_git() {
    let pair = Pair::new();
    let files = [
        "a.txt",
        "nested/b.txt",
        "nested/deeper/c.txt",
        "space dir/file name.txt",
    ];
    pair.both(|repo| {
        for file in files {
            repo.write(file, format!("contents of {file}\n"));
        }
    });

    for file in ["a.txt", "nested/b.txt"] {
        pair.git.git_ok(&["add", file]);
        pair.rgit.rgit_ok(&["add", file]);
        pair.assert_parity("staged index after add <file>", &["ls-files", "-s"]);
    }

    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.assert_parity("index after add .", &["ls-files", "-s"]);
    pair.assert_parity("porcelain status after add .", &["status", "--porcelain"]);
    pair.assert_parity("long status after add .", &["status"]);
}

#[test]
fn add_re_stages_modified_file_like_git() {
    let pair = Pair::new();
    pair.both(|repo| repo.write("tracked.txt", "one\n"));
    pair.git.git_ok(&["add", "tracked.txt"]);
    pair.rgit.rgit_ok(&["add", "tracked.txt"]);

    pair.both(|repo| repo.write("tracked.txt", "two\n"));
    pair.assert_parity("porcelain status before re-add", &["status", "--porcelain"]);

    pair.git.git_ok(&["add", "tracked.txt"]);
    pair.rgit.rgit_ok(&["add", "tracked.txt"]);
    pair.assert_parity("index after re-add", &["ls-files", "-s"]);
    pair.assert_parity("porcelain status after re-add", &["status", "--porcelain"]);
}

#[test]
fn commit_creates_equivalent_history() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("a.txt", "one\n");
        repo.write("dir/b.txt", "two\n");
    });
    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);
    pair.git.git_ok(&["commit", "-m", "first commit"]);
    pair.rgit.rgit_ok(&["commit", "-m", "first commit"]);

    pair.both(|repo| repo.write("a.txt", "one changed\n"));
    pair.git.git_ok(&["add", "a.txt"]);
    pair.rgit.rgit_ok(&["add", "a.txt"]);
    pair.git.git_ok(&["commit", "-m", "second commit"]);
    pair.rgit.rgit_ok(&["commit", "-m", "second commit"]);

    pair.assert_parity("commit count", &["rev-list", "--count", "HEAD"]);
    pair.assert_parity("commit subjects", &["log", "--format=%s"]);
    pair.assert_parity("root tree hashes", &["log", "--format=%T"]);
    pair.assert_parity("commit messages", &["log", "--format=%B"]);
    pair.assert_parity(
        "author identities and dates",
        &["log", "--format=%an <%ae> %ad"],
    );
    pair.assert_parity(
        "committer identities and dates",
        &["log", "--format=%cn <%ce> %cd"],
    );

    // Parent hashes may legitimately differ if commit objects differ, but the
    // shape of the history (number of parents per commit) must match.
    let parent_counts = |raw: &str| -> Vec<usize> {
        raw.lines()
            .map(|line| line.split_whitespace().count())
            .collect()
    };
    let git_parents = pair.git.git_out(&["log", "--format=%p"]);
    let rgit_parents = pair.rgit.git_out(&["log", "--format=%p"]);
    assert_eq!(
        parent_counts(&git_parents),
        parent_counts(&rgit_parents),
        "history shape (parents per commit) differs from system git"
    );

    pair.assert_parity("porcelain status after commits", &["status", "--porcelain"]);
}

#[test]
fn log_output_matches_git() {
    // rgit reads a repository written entirely by system git and must print the
    // same default log format, including a multi-line commit message.
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first"]);
    repo.write("b.txt", "b\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second", "-m", "with a body"]);

    assert_same(
        "rgit log output",
        &repo.git_out(&["log"]),
        &repo.rgit_out(&["log"]),
    );
}

#[test]
fn status_output_matches_git() {
    // rgit reads a repository written by system git in every interesting state.
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("tracked.txt", "one\n");
    repo.write("modified.txt", "one\n");
    repo.write("deleted.txt", "one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    repo.write("modified.txt", "two\n");
    repo.remove("deleted.txt");
    repo.write("untracked.txt", "new\n");
    repo.write("staged.txt", "staged\n");
    repo.git_ok(&["add", "staged.txt"]);

    assert_same(
        "rgit status --porcelain",
        &repo.git_out(&["status", "--porcelain"]),
        &repo.rgit_out(&["status", "--porcelain"]),
    );
    assert_same(
        "rgit status",
        &repo.git_out(&["status"]),
        &repo.rgit_out(&["status"]),
    );
}
