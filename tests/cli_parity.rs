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

use common::{normalize_remote_messages, Pair, TestRepo, assert_failure, assert_same, assert_success, stderr, stdout};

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

#[test]
fn rev_parse_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first"]);
    repo.write("b.txt", "b\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second"]);

    for args in [
        &["rev-parse", "HEAD"][..],
        &["rev-parse", "HEAD^"],
        &["rev-parse", "HEAD~1"],
        &["rev-parse", "--verify", "HEAD"],
        &["rev-parse", "--short", "HEAD"],
        &["rev-parse", "--short=12", "HEAD"],
        &["rev-parse", "HEAD^{tree}"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    // Unborn HEAD: git echoes the literal name to stdout and fails; rgit matches.
    let fresh = TestRepo::new();
    fresh.git_ok(&["init"]);
    let git_unborn = fresh.try_git(&["rev-parse", "HEAD"]);
    let rgit_unborn = fresh.try_rgit(&["rev-parse", "HEAD"]);
    assert_failure("git rev-parse HEAD (unborn)", &git_unborn);
    assert_failure("rgit rev-parse HEAD (unborn)", &rgit_unborn);
    assert_same(
        "rgit rev-parse HEAD (unborn) stdout",
        &common::stdout(&git_unborn),
        &common::stdout(&rgit_unborn),
    );
}

#[test]
fn branch_lifecycle_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first"]);
    repo.write("b.txt", "b\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second"]);

    // Create via rgit, list via both: outputs must agree.
    assert_success(
        "rgit branch feature",
        &repo.try_rgit(&["branch", "feature"]),
    );
    assert_success(
        "rgit branch topic HEAD~1",
        &repo.try_rgit(&["branch", "topic", "HEAD~1"]),
    );
    assert_same(
        "rgit branch list",
        &repo.git_out(&["branch"]),
        &repo.rgit_out(&["branch"]),
    );
    assert_same(
        "rgit branch --show-current",
        &repo.git_out(&["branch", "--show-current"]),
        &repo.rgit_out(&["branch", "--show-current"]),
    );
    assert_same(
        "rgit branch -v",
        &repo.git_out(&["branch", "-v"]),
        &repo.rgit_out(&["branch", "-v"]),
    );
    // Duplicate creation must fail.
    assert!(common::stderr(&repo.try_rgit(&["branch", "feature"])).contains("already exists"));
    // `-d` deletes a merged branch; unmerged needs `-D`.
    assert_success("rgit branch -d topic", &repo.try_rgit(&["branch", "-d", "topic"]));
    assert_success("rgit branch -D feature", &repo.try_rgit(&["branch", "-D", "feature"]));
    assert_same(
        "rgit branch list after deletes",
        &repo.git_out(&["branch"]),
        &repo.rgit_out(&["branch"]),
    );
    // Rename a non-current branch, then verify via git.
    assert_success("rgit branch keep", &repo.try_rgit(&["branch", "keep"]));
    assert_success(
        "rgit branch -m keep kept",
        &repo.try_rgit(&["branch", "-m", "keep", "kept"]),
    );
    let shown = common::stdout(&repo.try_git(&["branch", "--list", "kept"]));
    assert!(shown.contains("kept"), "git does not see renamed branch: {shown}");
    assert!(common::stdout(&repo.try_git(&["branch", "--list", "keep"])).trim().is_empty());
    // Deleting the checked-out branch must fail.
    let current = repo.git_ok(&["branch", "--show-current"]);
    assert_failure(
        "rgit branch -D <current>",
        &repo.try_rgit(&["branch", "-D", &current]),
    );
    // Invalid names must fail.
    assert_failure("rgit branch bad..name", &repo.try_rgit(&["branch", "bad..name"]));
}

#[test]
fn checkout_switches_branches_and_preserves_local_state() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    let default_branch = repo.git_ok(&["branch", "--show-current"]);
    repo.write("shared.txt", "same\n");
    repo.write("changing.txt", "v1\n");
    repo.write("only-main.txt", "main only\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // Feature branch: change one file, delete one, add one.
    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.write("changing.txt", "v2\n");
    repo.remove("only-main.txt");
    repo.write("only-feature.txt", "feature only\n");
    repo.git_ok(&["add", "-A"]);
    repo.git_ok(&["commit", "-m", "feature work"]);
    repo.git_ok(&["checkout", &default_branch]);

    // Local state that must survive: unstaged edit to a file identical in
    // both branches, a staged new file, and an untracked file.
    repo.write("shared.txt", "locally edited\n");
    repo.write("staged.txt", "staged\n");
    repo.git_ok(&["add", "staged.txt"]);
    repo.write("untracked.txt", "untracked\n");

    assert_success("rgit switch feature", &repo.try_rgit(&["switch", "feature"]));
    assert_same(
        "HEAD branch after switch",
        "feature\n",
        &format!("{}\n", repo.git_ok(&["branch", "--show-current"])),
    );
    assert_same("changed file updated", "v2\n", &repo.read("changing.txt"));
    assert!(common::stdout(&repo.try_git(&["status", "--porcelain"])).contains("staged.txt"));
    // Carried local states are untouched.
    assert_same("carried unstaged edit", "locally edited\n", &repo.read("shared.txt"));
    assert_same("carried untracked file", "untracked\n", &repo.read("untracked.txt"));
    assert!(!repo.path_of("only-main.txt").exists(), "file deleted on feature branch still present");
    assert_same("feature-only file present", "feature only\n", &repo.read("only-feature.txt"));

    // Switching back restores the main-only file and the old contents.
    assert_success(
        "rgit checkout main",
        &repo.try_rgit(&["checkout", &default_branch]),
    );
    assert_same("changed file restored", "v1\n", &repo.read("changing.txt"));
    assert_same("main-only file restored", "main only\n", &repo.read("only-main.txt"));
    assert!(!repo.path_of("only-feature.txt").exists());
    assert_same(
        "status porcelain after round trip",
        &repo.git_out(&["status", "--porcelain"]),
        &repo.rgit_out(&["status", "--porcelain"]),
    );

    // Switching to the current branch is a successful no-op.
    assert_success(
        "rgit switch to current branch",
        &repo.try_rgit(&["switch", &default_branch]),
    );
}

#[test]
fn checkout_refuses_to_overwrite_local_changes() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    let default_branch = repo.git_ok(&["branch", "--show-current"]);
    repo.write("changing.txt", "v1\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.write("changing.txt", "v2\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feature work"]);
    repo.git_ok(&["checkout", &default_branch]);

    // Dirty the file that differs between branches: checkout must refuse.
    repo.write("changing.txt", "local edit\n");
    let refused = repo.try_rgit(&["checkout", "feature"]);
    assert_failure("rgit checkout over dirty file", &refused);
    assert!(
        common::stderr(&refused).contains("changing.txt"),
        "refusal should name the file: {}",
        common::stderr(&refused)
    );
    assert_same(
        "still on original branch after refusal",
        &default_branch,
        &repo.git_ok(&["branch", "--show-current"]),
    );
    assert_same("dirty content preserved", "local edit\n", &repo.read("changing.txt"));

    // `--force` discards the local change and switches.
    assert_success(
        "rgit checkout -f feature",
        &repo.try_rgit(&["checkout", "-f", "feature"]),
    );
    assert_same("forced checkout updated file", "v2\n", &repo.read("changing.txt"));

    // Detached checkout by commit id.
    repo.git_ok(&["checkout", &default_branch]);
    let base_id = repo.git_ok(&["rev-parse", "HEAD"]);
    assert_success(
        "rgit checkout <base id>",
        &repo.try_rgit(&["checkout", &base_id]),
    );
    assert_same("detached HEAD is base", &base_id, &repo.git_ok(&["rev-parse", "HEAD"]));
    assert!(
        !repo.try_git(&["symbolic-ref", "-q", "HEAD"]).status.success(),
        "HEAD should be detached"
    );
}

#[test]
fn checkout_b_creates_and_switches() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    let base = repo.git_ok(&["rev-parse", "HEAD"]);

    assert_success(
        "rgit checkout -b topic",
        &repo.try_rgit(&["checkout", "-b", "topic"]),
    );
    assert_same(
        "on new branch",
        "topic\n",
        &format!("{}\n", repo.git_ok(&["branch", "--show-current"])),
    );
    assert_same("new branch at base", &base, &repo.git_ok(&["rev-parse", "topic"]));
    // Creating an existing branch with -b (no -B) must fail.
    assert_failure("rgit checkout -b topic again", &repo.try_rgit(&["checkout", "-b", "topic"]));
}

fn checkout_paths_fixture(repo: &TestRepo) {
    repo.write("a.txt", "one\n");
    repo.write("dir/keep.txt", "keep one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first"]);
    repo.write("a.txt", "two\n");
    repo.write("dir/new.txt", "new two\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second"]);
}

#[test]
fn checkout_paths_restore_matches_git() {
    let pair = Pair::new();
    pair.both(checkout_paths_fixture);

    // `checkout -- path` restores worktree content from the index, not HEAD.
    pair.both(|repo| {
        repo.write("a.txt", "dirty worktree\n");
    });
    let git_out = pair.git.git_out(&["checkout", "--", "a.txt"]);
    let rgit_out = pair.rgit.rgit_out(&["checkout", "--", "a.txt"]);
    assert_same("checkout -- path stdout", &git_out, &rgit_out);
    pair.assert_parity("status after worktree restore", &["status", "--porcelain"]);
    assert_same("restored index content", "two\n", &pair.rgit.read("a.txt"));

    // If the index itself is changed, the same command restores that staged
    // content rather than the committed content.
    pair.both(|repo| {
        repo.write("a.txt", "staged contents\n");
        repo.git_ok(&["add", "a.txt"]);
        repo.write("a.txt", "unstaged contents\n");
    });
    pair.git.git_ok(&["checkout", "--", "a.txt"]);
    pair.rgit.rgit_ok(&["checkout", "--", "a.txt"]);
    pair.assert_parity("status after staged restore", &["status", "--porcelain"]);
    assert_same("staged contents restored", "staged contents\n", &pair.rgit.read("a.txt"));

    // A tree-ish plus pathspec updates both index and worktree for that path.
    let git_out = pair.git.git_out(&["checkout", "HEAD~1", "--", "a.txt"]);
    let rgit_out = pair.rgit.rgit_out(&["checkout", "HEAD~1", "--", "a.txt"]);
    assert_same("checkout tree -- path stdout", &git_out, &rgit_out);
    pair.assert_parity("status after tree path restore", &["status", "--porcelain"]);
    pair.assert_parity("index after tree path restore", &["ls-files", "-s"]);
    assert_same("tree contents restored", "one\n", &pair.rgit.read("a.txt"));

    // Directory pathspecs restore matching tree entries but do not delete
    // tracked files absent from the source tree.
    let git_out = pair.git.git_out(&["checkout", "HEAD~1", "--", "dir"]);
    let rgit_out = pair.rgit.rgit_out(&["checkout", "HEAD~1", "--", "dir"]);
    assert_same("checkout tree -- dir stdout", &git_out, &rgit_out);
    pair.assert_parity("status after tree dir restore", &["status", "--porcelain"]);
    pair.assert_parity("index after tree dir restore", &["ls-files", "-s"]);
    assert!(pair.rgit.path_of("dir/new.txt").exists());

    // Missing pathspecs fail in both implementations.
    assert_failure(
        "rgit checkout missing pathspec",
        &pair.rgit.try_rgit(&["checkout", "--", "missing.txt"]),
    );
}

#[test]
fn ls_files_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("tracked.txt", "one\n");
    repo.write("sub/inner.txt", "inner\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // One modified, one deleted, one staged-new file.
    repo.write("tracked.txt", "two\n");
    repo.remove("sub/inner.txt");
    repo.write("staged.txt", "staged\n");
    repo.git_ok(&["add", "staged.txt"]);
    // Untracked files exercise both forms of `--others`; ignored.txt is
    // omitted only with --exclude-standard.
    repo.write("untracked.txt", "untracked\n");
    repo.write("sub/untracked-inner.txt", "inner untracked\n");
    repo.write(".gitignore", "ignored.txt\n");
    repo.write("ignored.txt", "ignored\n");

    for args in [
        &["ls-files"][..],
        &["ls-files", "-s"],
        &["ls-files", "-t"],
        &["ls-files", "-d"],
        &["ls-files", "-m"],
        &["ls-files", "tracked.txt"],
        &["ls-files", "sub"],
        &["ls-files", "--others"],
        &["ls-files", "-o"],
        &["ls-files", "--others", "--exclude-standard"],
        &["ls-files", "-o", "-t"],
        &["ls-files", "-o", "-s"],
        &["ls-files", "-o", "-c"],
        &["ls-files", "-o", "-d"],
        &["ls-files", "-o", "-m"],
        &["ls-files", "-o", "-d", "-m", "-t"],
        &["ls-files", "--others", "sub"],
        &["ls-files", "--others", "--exclude-standard", "sub"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
}

#[test]
fn cat_file_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "hello\n");
    repo.write("dir/b.txt", "world\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    for args in [
        &["cat-file", "-t", "HEAD"][..],
        &["cat-file", "-t", "HEAD:a.txt"],
        &["cat-file", "-s", "HEAD:a.txt"],
        &["cat-file", "-p", "HEAD:a.txt"],
        &["cat-file", "-p", "HEAD"],
        &["cat-file", "-p", "HEAD^{tree}"],
        &["cat-file", "blob", "HEAD:dir/b.txt"],
        &["cat-file", "commit", "HEAD"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    assert_success("rgit cat-file -e existing", &repo.try_rgit(&["cat-file", "-e", "HEAD"]));
    assert_failure(
        "rgit cat-file -e missing",
        &repo.try_rgit(&["cat-file", "-e", "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"]),
    );
    assert_failure("rgit cat-file -p missing", &repo.try_rgit(&["cat-file", "-p", "no-such-ref"]));

    let input = b"HEAD\nHEAD:a.txt\nHEAD^{tree}\nno-such-ref\n";
    for args in [&["cat-file", "--batch"][..], &["cat-file", "--batch-check"][..]] {
        let git_out = repo.try_git_input(args, input);
        let rgit_out = repo.try_rgit_input(args, input);
        assert_same(
            &format!("rgit {} stdout", args.join(" ")),
            &common::stdout(&git_out),
            &common::stdout(&rgit_out),
        );
    }
}

#[test]
fn rm_and_mv_match_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("keep.txt", "keep\n");
    repo.write("remove-me.txt", "bye\n");
    repo.write("cached.txt", "cached\n");
    repo.write("dirty.txt", "clean\n");
    repo.write("rename-me.txt", "rename\n");
    repo.write("dir/inner.txt", "inner\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // rm refuses dirty files without -f.
    repo.write("dirty.txt", "dirty\n");
    assert_failure("rgit rm dirty file", &repo.try_rgit(&["rm", "dirty.txt"]));
    assert!(repo.path_of("dirty.txt").exists());
    assert_success("rgit rm -f dirty file", &repo.try_rgit(&["rm", "-f", "dirty.txt"]));
    assert!(!repo.path_of("dirty.txt").exists());

    // Clean rm removes worktree file and index entry.
    assert_success("rgit rm remove-me.txt", &repo.try_rgit(&["rm", "remove-me.txt"]));
    assert!(!repo.path_of("remove-me.txt").exists());

    // --cached keeps the worktree file but drops the index entry.
    assert_success(
        "rgit rm --cached cached.txt",
        &repo.try_rgit(&["rm", "--cached", "cached.txt"]),
    );
    assert!(repo.path_of("cached.txt").exists());
    let porcelain = common::stdout(&repo.try_git(&["status", "--porcelain"]));
    assert!(porcelain.contains("cached.txt"), "git status should show cached.txt untracked/deleted: {porcelain}");

    // Directory rm needs -r.
    assert_failure("rgit rm dir without -r", &repo.try_rgit(&["rm", "dir"]));
    assert_success("rgit rm -r dir", &repo.try_rgit(&["rm", "-r", "dir"]));
    assert!(!repo.path_of("dir").exists());

    // mv renames in worktree + index; verify through git.
    assert_success(
        "rgit mv rename-me.txt renamed.txt",
        &repo.try_rgit(&["mv", "rename-me.txt", "renamed.txt"]),
    );
    assert!(!repo.path_of("rename-me.txt").exists());
    assert_same("moved content", "rename\n", &repo.read("renamed.txt"));
    assert_failure("rgit mv untracked", &repo.try_rgit(&["mv", "cached.txt", "other.txt"]));
    assert_failure(
        "rgit mv onto existing tracked file",
        &repo.try_rgit(&["mv", "renamed.txt", "keep.txt"]),
    );

    // Final state must match what git reports for the same operations space:
    // fsck must pass and status must agree between git and rgit reads.
    let fsck = repo.try_git(&["fsck", "--strict"]);
    assert_success("git fsck after rm/mv", &fsck);
    assert_same(
        "rgit status after rm/mv",
        &repo.git_out(&["status", "--porcelain"]),
        &repo.rgit_out(&["status", "--porcelain"]),
    );
    assert_same(
        "rgit ls-files after rm/mv",
        &repo.git_out(&["ls-files", "-s"]),
        &repo.rgit_out(&["ls-files", "-s"]),
    );
}

#[test]
fn diff_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("tracked.txt", "one\ntwo\nthree\n");
    repo.write("deleted.txt", "gone\n");
    repo.write("bin.dat", "text\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.write("tracked.txt", "one\ntwo changed\nthree\nfour\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second"]);

    for args in [
        &["diff", "HEAD~1", "HEAD"][..],
        &["diff", "--stat", "HEAD~1", "HEAD"],
        &["diff", "--name-only", "HEAD~1", "HEAD"],
        &["diff", "--name-status", "HEAD~1", "HEAD"],
        &["diff", "-U1", "HEAD~1", "HEAD"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // Worktree vs index (unstaged), index vs HEAD (staged), and HEAD diff.
    repo.write("tracked.txt", "one\nworktree edit\nthree\nfour\n");
    repo.remove("deleted.txt");
    repo.write("bin.dat", "changed\n");
    repo.write("staged.txt", "staged new\n");
    repo.git_ok(&["add", "staged.txt", "bin.dat"]);
    repo.write("bin.dat", "changed again\n");

    for args in [
        &["diff"][..],
        &["diff", "--staged"],
        &["diff", "--cached"],
        &["diff", "HEAD"],
        &["diff", "--stat", "HEAD"],
        &["diff", "--name-status", "HEAD"],
        &["diff", "--", "tracked.txt"],
        &["diff", "tracked.txt"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // Clean tree: empty diff.
    repo.git_ok(&["add", "-A"]);
    repo.git_ok(&["commit", "-m", "third"]);
    assert_same(
        "rgit diff clean",
        &repo.git_out(&["diff", "HEAD"]),
        &repo.rgit_out(&["diff", "HEAD"]),
    );
    assert_same(
        "rgit diff --stat clean",
        &repo.git_out(&["diff", "--stat", "HEAD"]),
        &repo.rgit_out(&["diff", "--stat", "HEAD"]),
    );
}

#[test]
fn diff_binary_and_new_file_match_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // New staged text file: exercise new-file patch headers.
    repo.write("new.txt", "brand new\nlines\n");
    repo.git_ok(&["add", "new.txt"]);
    assert_same(
        "rgit diff --staged new file",
        &repo.git_out(&["diff", "--staged"]),
        &repo.rgit_out(&["diff", "--staged"]),
    );

    // Binary content (NUL byte), committed then changed.
    repo.git_ok(&["commit", "-m", "add new"]);
    repo.write("blob.bin", [0u8, 1, 2, 3, 255, 254]);
    repo.git_ok(&["add", "blob.bin"]);
    repo.git_ok(&["commit", "-m", "add binary"]);
    repo.write("blob.bin", [0u8, 9, 9, 9, 255, 254]);
    assert_same(
        "rgit diff binary worktree",
        &repo.git_out(&["diff"]),
        &repo.rgit_out(&["diff"]),
    );

    // Exact rename staged via git mv: similarity 100% rename patch.
    repo.git_ok(&["checkout", "--", "blob.bin"]);
    repo.git_ok(&["mv", "a.txt", "renamed.txt"]);
    assert_same(
        "rgit diff --staged rename",
        &repo.git_out(&["diff", "--staged"]),
        &repo.rgit_out(&["diff", "--staged"]),
    );
    assert_same(
        "rgit diff --staged --name-status rename",
        &repo.git_out(&["diff", "--staged", "--name-status"]),
        &repo.rgit_out(&["diff", "--staged", "--name-status"]),
    );
}

#[test]
fn diff_similarity_rename_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);

    let old_text: String = (0..20).map(|i| format!("line {i}\n")).collect();
    let mode_text: String = (0..10).map(|i| format!("m{i}\n")).collect();
    let sub_text: String = (0..10).map(|i| format!("x{i}\n")).collect();
    // Ends with LF so the final span-hash chunk is flushed by every
    // Git version (older Git ignores a trailing unterminated chunk).
    let bin_content: Vec<u8> = [0u8, 1, 2, 3, 255, 254, 20, 10].repeat(10);

    repo.write("old.txt", &old_text);
    repo.write("keep.txt", "keep\n");
    repo.write("empty.txt", "");
    repo.write("bin.dat", &bin_content);
    repo.write("mode.txt", &mode_text);
    repo.write("sub_old/x.txt", &sub_text);
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // Renames with edits at several similarity levels, an exact binary
    // rename, a mode-changing rename, an empty-file rename, and a
    // subdirectory rename (for --stat compaction).
    repo.remove("old.txt");
    repo.write("new.txt", old_text.replace("line 5\n", "line five changed\n"));
    repo.remove("empty.txt");
    repo.write("empty2.txt", "");
    repo.remove("bin.dat");
    repo.write("bin2.dat", &bin_content);
    repo.remove("mode.txt");
    repo.write_exec("mode2.txt", mode_text.replace("m3\n", "m3x\n"));
    repo.remove("sub_old/x.txt");
    repo.write(
        "sub_new/x.txt",
        sub_text.replace("x3\n", "x3 changed long\n"),
    );
    repo.git_ok(&["add", "-A"]);

    for args in [
        &["diff", "--staged"][..],
        &["diff", "--cached"],
        &["diff", "HEAD"],
        &["diff", "--staged", "--name-status"],
        &["diff", "--staged", "--name-only"],
        &["diff", "--staged", "--stat"],
        &["diff", "HEAD", "--name-status"],
        &["diff", "HEAD", "--stat"],
        &["diff", "--staged", "--", "old.txt"],
        &["diff", "--staged", "--", "new.txt"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // The same renames through tree-to-tree diff and `show`.
    repo.git_ok(&["commit", "-m", "rename stuff"]);
    for args in [
        &["diff", "HEAD~1", "HEAD"][..],
        &["diff", "HEAD~1", "HEAD", "--name-status"],
        &["diff", "HEAD~1", "HEAD", "--stat"],
        &["show"],
        &["show", "--stat"],
        &["show", "--name-status"],
        &["show", "--name-only"],
        &["show", "--", "old.txt"],
        &["show", "--", "new.txt"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // A dissimilar delete/add pair must not be paired as a rename.
    repo.remove("keep.txt");
    repo.write(
        "unrelated.txt",
        "zzz yyy xxx completely new content here\n".repeat(5),
    );
    repo.git_ok(&["add", "-A"]);
    for args in [
        &["diff", "--staged"][..],
        &["diff", "--staged", "--name-status"],
        &["diff", "--staged", "--stat"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    repo.git_ok(&["reset", "--hard", "HEAD"]);
    let _ = std::fs::remove_file(repo.path_of("unrelated.txt"));

    // Inexact binary rename: similarity header, then the Binary line.
    let mut mutated = bin_content.clone();
    for byte in &mut mutated[40..44] {
        *byte = b'X';
    }
    repo.remove("bin2.dat");
    repo.write("bin3.dat", &mutated);
    repo.git_ok(&["add", "-A"]);
    for args in [
        &["diff", "--staged"][..],
        &["diff", "--staged", "--name-status"],
        &["diff", "--staged", "--stat"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    repo.git_ok(&["reset", "--hard", "HEAD"]);
    let _ = std::fs::remove_file(repo.path_of("bin3.dat"));

    // A symlink whose target changed is not a rename (only exact
    // symlink renames pair up).
    repo.symlink("link1", "new.txt");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "add link"]);
    repo.remove("link1");
    repo.symlink("link2", "keep.txt");
    repo.git_ok(&["add", "-A"]);
    for args in [
        &["diff", "--staged"][..],
        &["diff", "--staged", "--name-status"],
        &["diff", "--staged", "--stat"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
}

#[test]
fn diff_rename_thresholds_and_config_match_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);

    let old_text: String = (0..20).map(|i| format!("line {i}\n")).collect();
    repo.write("old.txt", &old_text);
    repo.write("keep.txt", "keep\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // R088 rename: one of twenty lines changed.
    repo.remove("old.txt");
    repo.write("new.txt", old_text.replace("line 5\n", "line five changed\n"));
    repo.git_ok(&["add", "-A"]);

    for args in [
        &["diff", "--staged", "--name-status"][..],
        &["diff", "--staged", "-M", "--name-status"],
        &["diff", "--staged", "-M90", "--name-status"],
        &["diff", "--staged", "-M88", "--name-status"],
        &["diff", "--staged", "--find-renames=90", "--name-status"],
        &["diff", "--staged", "--find-renames", "--name-status"],
        &["diff", "--staged", "--no-renames", "--name-status"],
        &["diff", "--staged", "-M90", "--no-renames", "--name-status"],
        &["diff", "--staged", "--no-renames", "-M90", "--name-status"],
        &["diff", "--staged", "-M90", "--stat"],
        &["diff", "--staged", "--stat"],
        &["diff", "--staged"],
        &["diff", "--staged", "-M90"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    assert_failure(
        "git -Mabc",
        &repo.try_git(&["diff", "--staged", "-Mabc"]),
    );
    assert_failure(
        "rgit -Mabc",
        &repo.try_rgit(&["diff", "--staged", "-Mabc"]),
    );

    // diff.renames=false disables detection unless overridden.
    repo.git_ok(&["config", "diff.renames", "false"]);
    for args in [
        &["diff", "--staged", "--name-status"][..],
        &["diff", "--staged", "-M", "--name-status"],
        &["diff", "--staged", "--no-renames", "--name-status"],
        &["diff", "--staged", "-M90", "--stat"],
    ] {
        assert_same(
            &format!("rgit {} (renames=false)", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    repo.git_ok(&["config", "diff.renames", "true"]);
    assert_same(
        "diff.renames=true",
        &repo.git_out(&["diff", "--staged", "--name-status"]),
        &repo.rgit_out(&["diff", "--staged", "--name-status"]),
    );

    // An explicitly empty `diff.renames` value means false in Git.
    repo.git_ok(&["config", "diff.renames", ""]);
    assert_same(
        "empty diff.renames value",
        &repo.git_out(&["diff", "--staged", "--name-status"]),
        &repo.rgit_out(&["diff", "--staged", "--name-status"]),
    );

    // A valueless `diff.renames` key means true in Git (and overrides
    // an earlier false along with it).
    repo.git_ok(&["config", "diff.renames", "false"]);
    let config_path = repo.path_of(".git/config");
    let config_text = std::fs::read_to_string(&config_path).expect("read config");
    repo.write(
        ".git/config",
        format!("{config_text}\n[diff]\n\trenames\n"),
    );
    assert_same(
        "bare diff.renames key",
        &repo.git_out(&["diff", "--staged", "--name-status"]),
        &repo.rgit_out(&["diff", "--staged", "--name-status"]),
    );
    repo.git_ok(&["config", "--replace-all", "diff.renames", "true"]);

    // The same controls apply through `show`.
    repo.git_ok(&["commit", "-m", "rename old to new"]);
    for args in [
        &["show", "--name-status"][..],
        &["show", "-M90", "--name-status"],
        &["show", "--no-renames", "--name-status"],
        &["show", "-M90", "--stat"],
        &["show", "-M90"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
}

#[test]
fn diff_copy_detection_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);

    let orig_text: String = (0..20).map(|i| format!("orig {i}\n")).collect();
    let src_text: String = (0..20).map(|i| format!("src {i}\n")).collect();
    repo.write("orig.txt", &orig_text);
    repo.write("src.txt", &src_text);
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // src.txt is modified; src-copy.txt is its old content exactly and
    // src-copy2.txt is an edited copy of it. orig.txt is untouched, so
    // its copies are only found with --find-copies-harder.
    repo.write(
        "src.txt",
        src_text.replace("src 1\n", "src one changed\n"),
    );
    repo.write("src-copy.txt", &src_text);
    repo.write(
        "src-copy2.txt",
        src_text.replace("src 2\n", "src two changed\n"),
    );
    repo.write("orig-copy.txt", &orig_text);
    repo.write(
        "orig-copy2.txt",
        orig_text.replace("orig 3\n", "orig three changed\n"),
    );
    repo.git_ok(&["add", "-A"]);

    for args in [
        &["diff", "--staged", "--name-status"][..],
        &["diff", "--staged", "-C", "--name-status"],
        &["diff", "--staged", "-C", "--stat"],
        &["diff", "--staged", "-C"],
        &["diff", "--staged", "-C95", "--name-status"],
        &["diff", "--staged", "--find-copies", "--name-status"],
        &["diff", "--staged", "--find-copies-harder", "--name-status"],
        &["diff", "--staged", "--find-copies-harder", "--stat"],
        &["diff", "--staged", "--find-copies-harder"],
        &["diff", "--staged", "-C", "-C", "--name-status"],
        &["diff", "--staged", "-C", "-M", "--name-status"],
        &["diff", "--staged", "-M", "-C", "--name-status"],
        &["diff", "--staged", "-C", "--name-only"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // diff.renames=copies enables copy detection by default; a bare -C
    // on top of it behaves like -C -C (harder) in Git.
    repo.git_ok(&["config", "diff.renames", "copies"]);
    for args in [
        &["diff", "--staged", "--name-status"][..],
        &["diff", "--staged", "-C", "--name-status"],
        &["diff", "--staged", "--no-renames", "--name-status"],
        &["diff", "--staged", "-M", "--name-status"],
    ] {
        assert_same(
            &format!("rgit {} (renames=copies)", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
}

#[test]
fn diff_break_rewrites_match_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);

    let base: String = (0..100)
        .map(|i| format!("line {i:03} with some content\n"))
        .collect();
    let rewritten: String = (0..100)
        .map(|i| format!("brand {i:03} totally different\n"))
        .collect();
    repo.write("f.txt", &base);
    repo.write("keep.txt", "keep\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    // f.txt is completely rewritten while its old content moves to
    // g.txt: breaking the rewrite lets the old content be detected.
    repo.write("f.txt", &rewritten);
    repo.write("g.txt", &base);
    repo.git_ok(&["add", "-A"]);

    for args in [
        &["diff", "--staged", "--name-status"][..],
        &["diff", "--staged", "-B", "--name-status"],
        &["diff", "--staged", "-B", "-M", "--name-status"],
        &["diff", "--staged", "--break-rewrites", "--name-status"],
        &["diff", "--staged", "-B", "--stat"],
        &["diff", "--staged", "-B"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    assert_failure(
        "git -B50x",
        &repo.try_git(&["diff", "--staged", "-B50x"]),
    );
    assert_failure(
        "rgit -B50x",
        &repo.try_rgit(&["diff", "--staged", "-B50x"]),
    );

    // A lone complete rewrite merges back into one modification, now
    // carrying a dissimilarity index.
    repo.git_ok(&["reset", "--hard", "HEAD"]);
    let _ = std::fs::remove_file(repo.path_of("g.txt"));
    repo.write("f.txt", &rewritten);
    repo.git_ok(&["add", "f.txt"]);
    for args in [
        &["diff", "--staged", "--name-status"][..],
        &["diff", "--staged", "-B", "--name-status"],
        &["diff", "--staged", "-B"],
    ] {
        assert_same(
            &format!("rgit {} (lone rewrite)", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
}

#[test]
fn diff_rename_limit_warning_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);

    for name in ["a.txt", "b.txt"] {
        let text: String = (0..20).map(|i| format!("{name} line {i}\n")).collect();
        repo.write(name, text);
    }
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    for name in ["a.txt", "b.txt"] {
        repo.remove(name);
        let text: String = (0..20).map(|i| format!("{name} line {i}\n")).collect();
        repo.write(
            &format!("{name}2"),
            text.replace("line 5\n", "changed five here\n"),
        );
    }
    repo.git_ok(&["add", "-A"]);

    // -l1 is below the 2x2 candidate matrix: inexact detection is
    // skipped and both tools warn on stderr the same way.
    let git = repo.try_git(&["diff", "--staged", "-l1", "--name-status"]);
    let rgit = repo.try_rgit(&["diff", "--staged", "-l1", "--name-status"]);
    assert_success("git -l1", &git);
    assert_success("rgit -l1", &rgit);
    assert_same("rgit -l1 stdout", &stdout(&git), &stdout(&rgit));
    assert_same("rgit -l1 stderr", &stderr(&git), &stderr(&rgit));

    assert_same(
        "default rename limit",
        &repo.git_out(&["diff", "--staged", "--name-status"]),
        &repo.rgit_out(&["diff", "--staged", "--name-status"]),
    );
    assert_same(
        "-l0 is unlimited",
        &repo.git_out(&["diff", "--staged", "-l0", "--name-status"]),
        &repo.rgit_out(&["diff", "--staged", "-l0", "--name-status"]),
    );

    repo.git_ok(&["config", "diff.renameLimit", "1"]);
    let git = repo.try_git(&["diff", "--staged", "--name-status"]);
    let rgit = repo.try_rgit(&["diff", "--staged", "--name-status"]);
    assert_success("git renameLimit=1", &git);
    assert_success("rgit renameLimit=1", &rgit);
    assert_same("renameLimit=1 stdout", &stdout(&git), &stdout(&rgit));
    assert_same("renameLimit=1 stderr", &stderr(&git), &stderr(&rgit));

    // Degraded copies-harder: over the limit with unmodified sources
    // included but under it without them, so detection retries with
    // modified sources only (and warns differently).
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    let body = |tag: &str| -> String {
        (0..20).map(|i| format!("{tag} line {i}\n")).collect()
    };
    repo.write("u1.txt", body("u1"));
    repo.write("u2.txt", body("u2"));
    repo.write("m.txt", body("m"));
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.write("m.txt", body("m").replace("line 1\n", "line one changed\n"));
    // Inexact copy of u1: exact detection must not consume it first.
    repo.write("copy.txt", body("u1").replace("line 2\n", "line two changed\n"));
    repo.git_ok(&["add", "-A"]);

    let args = [
        "diff",
        "--staged",
        "--find-copies-harder",
        "-l1",
        "--name-status",
    ];
    let git = repo.try_git(&args);
    let rgit = repo.try_rgit(&args);
    assert_success("git degraded harder", &git);
    assert_success("rgit degraded harder", &rgit);
    assert_same("degraded harder stdout", &stdout(&git), &stdout(&rgit));
    assert_same("degraded harder stderr", &stderr(&git), &stderr(&rgit));
    assert!(
        stderr(&git).contains("only found copies from modified paths"),
        "expected degraded warning from git: {}",
        stderr(&git)
    );
}

#[test]
fn show_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first commit", "-m", "with a body\n\nand a second paragraph"]);
    repo.write("a.txt", "one\ntwo\n");
    repo.write("b.txt", "new file\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second commit"]);

    for args in [
        &["show"][..],
        &["show", "HEAD"],
        &["show", "HEAD~1"],
        &["show", "--stat", "HEAD"],
        &["show", "--name-only", "HEAD"],
        &["show", "--name-status", "HEAD~1"],
        &["show", "-U0", "HEAD"],
        &["show", "HEAD", "--", "a.txt"],
        &["show", "HEAD:a.txt"],
        &["show", "HEAD^{tree}"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // Annotated tag: tag header + tagged commit.
    repo.git_ok(&["tag", "-a", "v1", "-m", "version one"]);
    assert_same(
        "rgit show v1",
        &repo.git_out(&["show", "v1"]),
        &repo.rgit_out(&["show", "v1"]),
    );

    // Merge commit: header and message only, no diff.
    repo.git_ok(&["checkout", "-b", "side"]);
    repo.write("side.txt", "side\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "side work"]);
    repo.git_ok(&["checkout", "-"]);
    repo.write("main.txt", "main\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "main work"]);
    repo.git_ok(&["merge", "--no-ff", "-m", "merge side", "side"]);
    assert_same(
        "rgit show merge commit",
        &repo.git_out(&["show", "HEAD"]),
        &repo.rgit_out(&["show", "HEAD"]),
    );
}

fn reset_fixture(repo: &TestRepo) {
    repo.write("a.txt", "one\n");
    repo.write("b.txt", "bee\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first"]);
    repo.write("a.txt", "two\n");
    repo.write("c.txt", "see\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second"]);
}

#[test]
fn reset_soft_mixed_hard_match_git() {
    let pair = Pair::new();
    pair.both(reset_fixture);

    // --soft HEAD~1: HEAD moves, index/worktree keep the second commit's state.
    pair.both(|repo| assert_success("setup dirty", &{
        repo.write("a.txt", "dirty\n");
        repo.try_git(&["add", "a.txt"])
    }));
    let git_out = pair.git.git_out(&["reset", "--soft", "HEAD~1"]);
    let rgit_out = pair.rgit.rgit_out(&["reset", "--soft", "HEAD~1"]);
    assert_same("rgit reset --soft stdout", &git_out, &rgit_out);
    pair.assert_parity("HEAD after soft reset", &["rev-parse", "HEAD"]);
    pair.assert_parity("status after soft reset", &["status", "--porcelain"]);

    // --mixed (default) back to HEAD (=first commit): index resets, the
    // worktree edit remains unstaged and is reported.
    let git_out = pair.git.git_out(&["reset", "HEAD"]);
    let rgit_out = pair.rgit.rgit_out(&["reset", "HEAD"]);
    assert_same("rgit reset mixed stdout", &git_out, &rgit_out);
    pair.assert_parity("status after mixed reset", &["status", "--porcelain"]);
    pair.assert_parity("index after mixed reset", &["ls-files", "-s"]);

    // --hard HEAD~1... HEAD is already first commit; reset --hard to it
    // discards the dirty edit but keeps untracked files.
    pair.both(|repo| {
        repo.write("untracked.txt", "keep me\n");
        repo.write("b.txt", "modified\n");
    });
    let git_out = pair.git.git_out(&["reset", "--hard", "HEAD"]);
    let rgit_out = pair.rgit.rgit_out(&["reset", "--hard", "HEAD"]);
    assert_same("rgit reset --hard stdout", &git_out, &rgit_out);
    pair.assert_parity("status after hard reset", &["status", "--porcelain"]);
    assert_same("b.txt restored (rgit)", "bee\n", &pair.rgit.read("b.txt"));
    assert_same("untracked preserved (rgit)", "keep me\n", &pair.rgit.read("untracked.txt"));
}

#[test]
fn reset_paths_match_git() {
    let pair = Pair::new();
    pair.both(reset_fixture);
    pair.both(|repo| {
        repo.write("a.txt", "staged change\n");
        repo.git_ok(&["add", "a.txt"]);
        repo.write("b.txt", "another staged\n");
        repo.git_ok(&["add", "b.txt"]);
    });

    // Unstage only a.txt.
    let git_out = pair.git.git_out(&["reset", "--", "a.txt"]);
    let rgit_out = pair.rgit.rgit_out(&["reset", "--", "a.txt"]);
    assert_same("rgit reset -- a.txt stdout", &git_out, &rgit_out);
    pair.assert_parity("status after pathspec reset", &["status", "--porcelain"]);
    pair.assert_parity("index after pathspec reset", &["ls-files", "-s"]);

    // --hard with paths is refused by git itself ("Cannot do hard reset
    // with paths"); rgit refuses too. Restoring worktree content from the
    // tree is `checkout -- <path>`'s job, not reset's.
    pair.both(|repo| repo.write("b.txt", "worktree mess\n"));
    assert_failure(
        "git reset --hard HEAD -- b.txt",
        &pair.git.try_git(&["reset", "--hard", "HEAD", "--", "b.txt"]),
    );
    let refused = pair.rgit.try_rgit(&["reset", "--hard", "HEAD", "--", "b.txt"]);
    assert_failure("rgit reset --hard HEAD -- b.txt", &refused);
    assert!(
        common::stderr(&refused).contains("Cannot do hard reset with paths"),
        "unexpected refusal: {}",
        common::stderr(&refused)
    );
    assert_same("b.txt untouched (rgit)", "worktree mess\n", &pair.rgit.read("b.txt"));

    // Mixed reset with an explicit tree-ish and pathspec only touches the
    // named entry; HEAD does not move.
    let git_out = pair.git.git_out(&["reset", "HEAD", "--", "b.txt"]);
    let rgit_out = pair.rgit.rgit_out(&["reset", "HEAD", "--", "b.txt"]);
    assert_same("rgit reset HEAD -- b.txt stdout", &git_out, &rgit_out);
    pair.assert_parity("status after mixed tree+path reset", &["status", "--porcelain"]);

    // --soft with paths is an error in both.
    assert_failure(
        "rgit reset --soft -- a.txt",
        &pair.rgit.try_rgit(&["reset", "--soft", "--", "a.txt"]),
    );
}

#[test]
fn clean_matches_git() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("tracked.txt", "t\n");
        repo.write(".gitignore", "ignored/\n*.log\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
    });
    let populate = |repo: &TestRepo| {
        repo.write("untracked.txt", "u\n");
        repo.write("sub/nested.txt", "n\n");
        repo.write("ignored/skip.txt", "i\n");
        repo.write("debug.log", "l\n");
    };

    // Refuses without -n/-f/-i, with the same message as git.
    pair.both(populate);
    let git_err = pair.git.try_git(&["clean"]);
    let rgit_err = pair.rgit.try_rgit(&["clean"]);
    assert_failure("git clean (no flags)", &git_err);
    assert_failure("rgit clean (no flags)", &rgit_err);
    assert_same(
        "clean refusal stderr",
        &common::stderr(&git_err),
        &common::stderr(&rgit_err),
    );

    // Dry runs must agree exactly (ignored files are not listed).
    for args in [
        &["clean", "-n"][..],
        &["clean", "-nd"],
        &["clean", "-n", "sub"],
        &["clean", "-n", "--", "untracked.txt"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &pair.git.git_out(args),
            &pair.rgit.rgit_out(args),
        );
    }

    // Real removal of files only: directories survive.
    let git_out = pair.git.git_out(&["clean", "-f"]);
    let rgit_out = pair.rgit.rgit_out(&["clean", "-f"]);
    assert_same("rgit clean -f", &git_out, &rgit_out);
    pair.assert_parity("status after clean -f", &["status", "--porcelain"]);
    assert!(pair.rgit.path_of("sub").is_dir(), "sub/ should survive clean -f");

    // With -d the now-empty directory goes too.
    pair.both(populate);
    let git_out = pair.git.git_out(&["clean", "-fd"]);
    let rgit_out = pair.rgit.rgit_out(&["clean", "-fd"]);
    assert_same("rgit clean -fd", &git_out, &rgit_out);
    pair.assert_parity("status after clean -fd", &["status", "--porcelain"]);
    assert!(!pair.rgit.path_of("sub").exists(), "sub/ should be removed by -d");
    // Ignored files stay.
    assert!(pair.rgit.path_of("debug.log").exists());
    assert!(pair.rgit.path_of("ignored/skip.txt").exists());

    // Quiet removal prints nothing.
    pair.both(populate);
    let git_out = pair.git.git_out(&["clean", "-fdq"]);
    let rgit_out = pair.rgit.rgit_out(&["clean", "-fdq"]);
    assert_same("rgit clean -fdq", &git_out, &rgit_out);
}

#[test]
fn ls_tree_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "one\n");
    repo.write("sub/b.txt", "two\n");
    repo.write("sub/deep/c.txt", "three\n");
    repo.write_exec("run.sh", "#!/bin/sh\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    let sub = repo.path_of("sub");
    for args in [
        &["ls-tree", "HEAD"][..],
        &["ls-tree", "-r", "HEAD"],
        &["ls-tree", "-r", "-t", "HEAD"],
        &["ls-tree", "-r", "-d", "HEAD"],
        &["ls-tree", "-l", "HEAD"],
        &["ls-tree", "-l", "-r", "HEAD"],
        &["ls-tree", "--name-only", "HEAD"],
        &["ls-tree", "--object-only", "HEAD"],
        &["ls-tree", "HEAD", "sub"],
        &["ls-tree", "-r", "HEAD", "sub"],
        &["ls-tree", "HEAD^{tree}"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // From a subdirectory the listing is limited to it and names are
    // relative; --full-tree restores full paths.
    for args in [
        &["ls-tree", "HEAD"][..],
        &["ls-tree", "-r", "HEAD"],
        &["ls-tree", "--full-tree", "-r", "HEAD"],
        &["ls-tree", "HEAD", "b.txt"],
    ] {
        assert_same(
            &format!("(sub) rgit {}", args.join(" ")),
            &common::stdout(&repo.try_git_in(&sub, args)),
            &common::stdout(&repo.try_rgit_in(&sub, args)),
        );
    }

    // Unknown revisions fail.
    assert_failure("rgit ls-tree bogus", &repo.try_rgit(&["ls-tree", "bogus"]));
    assert_failure("rgit ls-tree (no rev)", &repo.try_rgit(&["ls-tree"]));
}

#[test]
fn hash_object_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("f.txt", "hello\n");
    repo.write("sub/g.txt", "nested\n");

    for args in [
        &["hash-object", "f.txt"][..],
        &["hash-object", "f.txt", "sub/g.txt"],
        &["hash-object", "-t", "blob", "f.txt"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }

    // stdin forms
    let input = b"streamed contents\n";
    assert_same(
        "rgit hash-object --stdin",
        &common::stdout(&repo.try_git_input(&["hash-object", "--stdin"], input)),
        &common::stdout(&repo.try_rgit_input(&["hash-object", "--stdin"], input)),
    );
    let commit = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\nmsg\n";
    assert_same(
        "rgit hash-object -t commit --stdin",
        &common::stdout(&repo.try_git_input(&["hash-object", "-t", "commit", "--stdin"], commit)),
        &common::stdout(&repo.try_rgit_input(&["hash-object", "-t", "commit", "--stdin"], commit)),
    );
    // An empty tree is valid; malformed structured objects are refused.
    assert_same(
        "rgit hash-object -t tree --stdin (empty)",
        &common::stdout(&repo.try_git_input(&["hash-object", "-t", "tree", "--stdin"], b"")),
        &common::stdout(&repo.try_rgit_input(&["hash-object", "-t", "tree", "--stdin"], b"")),
    );
    assert_failure(
        "git hash-object malformed tree",
        &repo.try_git_input(&["hash-object", "-t", "tree", "--stdin"], b"not a tree"),
    );
    assert_failure(
        "rgit hash-object malformed tree",
        &repo.try_rgit_input(&["hash-object", "-t", "tree", "--stdin"], b"not a tree"),
    );

    // -w writes a readable loose object.
    let written = repo.rgit_ok(&["hash-object", "-w", "f.txt"]);
    let expected = repo.git_ok(&["hash-object", "f.txt"]);
    assert_same("hash-object -w id", &expected, &written);
    assert_same(
        "written object readable by git",
        "hello\n",
        &repo.git_out(&["cat-file", "-p", &written]),
    );
    assert_same(
        "written object type",
        "blob\n",
        &repo.git_out(&["cat-file", "-t", &written]),
    );
}

#[test]
fn symbolic_ref_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);

    for args in [
        &["symbolic-ref", "HEAD"][..],
        &["symbolic-ref", "--short", "HEAD"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    // Missing ref: both exit 1 silently with -q.
    assert_failure("git symbolic-ref -q nope", &repo.try_git(&["symbolic-ref", "-q", "nope"]));
    assert_failure("rgit symbolic-ref -q nope", &repo.try_rgit(&["symbolic-ref", "-q", "nope"]));
    assert!(
        common::stdout(&repo.try_rgit(&["symbolic-ref", "-q", "nope"])).is_empty()
    );

    let default_branch = repo.git_ok(&["symbolic-ref", "--short", "HEAD"]);
    // Set HEAD to a new branch name; verify via git.
    repo.rgit_ok(&["symbolic-ref", "HEAD", "refs/heads/other"]);
    assert_same(
        "HEAD after rgit symbolic-ref set",
        "refs/heads/other\n",
        &repo.git_out(&["symbolic-ref", "HEAD"]),
    );
    assert_same(
        "HEAD file contents",
        "ref: refs/heads/other\n",
        &repo.read(".git/HEAD"),
    );
    // Restore.
    repo.git_ok(&[
        "symbolic-ref",
        "HEAD",
        &format!("refs/heads/{default_branch}"),
    ]);

    // Refusing to point outside refs/ matches git's message.
    let git_out = repo.try_git(&["symbolic-ref", "HEAD", "not-a-ref"]);
    let rgit_out = repo.try_rgit(&["symbolic-ref", "HEAD", "not-a-ref"]);
    assert_failure("git symbolic-ref outside", &git_out);
    assert_failure("rgit symbolic-ref outside", &rgit_out);
    assert_same(
        "symbolic-ref outside stderr",
        &common::stderr(&git_out),
        &common::stderr(&rgit_out),
    );
}

#[test]
fn update_ref_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);

    // Same operation through both tools on adjacent refs.
    repo.git_ok(&["update-ref", "refs/heads/via-git", &head]);
    repo.rgit_ok(&["update-ref", "refs/heads/via-rgit", &head]);
    assert_same(
        "update-ref created identical ref file",
        &repo.read(".git/refs/heads/via-git"),
        &repo.read(".git/refs/heads/via-rgit"),
    );

    // Nested ref directories are created.
    repo.rgit_ok(&["update-ref", "refs/remotes/origin/nested", &head]);
    assert_same(
        "nested ref",
        &head,
        &repo.git_ok(&["rev-parse", "refs/remotes/origin/nested"]),
    );

    // Old-value mismatch fails without touching the ref.
    assert_failure(
        "rgit update-ref old mismatch",
        &repo.try_rgit(&[
            "update-ref",
            "refs/heads/via-rgit",
            &head,
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        ]),
    );
    // Matching old value succeeds.
    assert_success(
        "rgit update-ref old match",
        &repo.try_rgit(&["update-ref", "refs/heads/via-rgit", &head, &head]),
    );
    // Zero old value: create-only.
    assert_success(
        "rgit update-ref create-only",
        &repo.try_rgit(&[
            "update-ref",
            "refs/heads/created",
            &head,
            "0000000000000000000000000000000000000000",
        ]),
    );
    assert_failure(
        "rgit update-ref create-only on existing",
        &repo.try_rgit(&[
            "update-ref",
            "refs/heads/created",
            &head,
            "0000000000000000000000000000000000000000",
        ]),
    );

    // Deletion, including the silent missing-ref case.
    repo.rgit_ok(&["update-ref", "-d", "refs/heads/created"]);
    assert_failure(
        "deleted ref is gone",
        &repo.try_git(&["show-ref", "--verify", "refs/heads/created"]),
    );
    repo.rgit_ok(&["update-ref", "-d", "refs/heads/never-existed"]);

    // -m message lands in the reflog (git reads it back).
    repo.rgit_ok(&[
        "update-ref",
        "-m",
        "my reason",
        "refs/heads/via-rgit",
        &head,
        &head,
    ]);
    // Same-value update writes no new entry, so force a change first.
    repo.write("a.txt", "b\n");
    repo.git_ok(&["commit", "-am", "second"]);
    let second = repo.git_ok(&["rev-parse", "HEAD"]);
    repo.rgit_ok(&[
        "update-ref",
        "-m",
        "my reason",
        "refs/heads/via-rgit",
        &second,
    ]);
    let log = repo.git_out(&["reflog", "show", "refs/heads/via-rgit"]);
    assert!(log.contains("my reason"), "reflog missing message: {log}");
}

#[test]
fn reflog_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first"]);
    repo.write("a.txt", "two\n");
    repo.git_ok(&["commit", "-am", "second"]);
    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.write("b.txt", "b\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "third"]);
    repo.git_ok(&["checkout", "-"]);
    let default_branch = repo.git_ok(&["branch", "--show-current"]);

    for args in [
        &["reflog"][..],
        &["reflog", "show"],
        &["reflog", "-n", "2"],
        &["reflog", "--max-count=3"],
        &["reflog", "HEAD"],
        &["reflog", "feature"],
        &["reflog", &default_branch],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    // `exists` is silent and communicates through the exit status.
    assert_success("rgit reflog exists HEAD", &repo.try_rgit(&["reflog", "exists", "HEAD"]));
    assert_failure("rgit reflog exists nope", &repo.try_rgit(&["reflog", "exists", "nope"]));
    // Unknown refs fail the same way as git.
    let git_err = repo.try_git(&["reflog", "nope"]);
    let rgit_err = repo.try_rgit(&["reflog", "nope"]);
    assert_failure("git reflog nope", &git_err);
    assert_failure("rgit reflog nope", &rgit_err);
    assert_same(
        "reflog unknown-ref stderr",
        &common::stderr(&git_err),
        &common::stderr(&rgit_err),
    );

    // Unborn HEAD reports the same fatal message.
    let fresh = TestRepo::new();
    fresh.git_ok(&["init"]);
    let git_err = fresh.try_git(&["reflog"]);
    let rgit_err = fresh.try_rgit(&["reflog"]);
    assert_failure("git reflog unborn", &git_err);
    assert_failure("rgit reflog unborn", &rgit_err);
    assert_same(
        "reflog unborn stderr",
        &common::stderr(&git_err),
        &common::stderr(&rgit_err),
    );
}

#[test]
fn tag_lifecycle_matches_git() {
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "first"]);
    repo.write("a.txt", "two\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "second"]);

    // Lightweight + annotated tags created by rgit, verified by git.
    assert_success("rgit tag light", &repo.try_rgit(&["tag", "light"]));
    assert_success(
        "rgit tag -a release -m msg HEAD~1",
        &repo.try_rgit(&["tag", "-a", "release-1.0", "-m", "version one\n\nbody lines", "HEAD~1"]),
    );
    assert_success("rgit tag -a notes", &repo.try_rgit(&["tag", "-a", "notes", "-m", "annotated here"]));

    for args in [
        &["tag"][..],
        &["tag", "-l"],
        &["tag", "-l", "release-*"],
        &["tag", "-l", "-n1"],
        &["tag", "-l", "-n2"],
        &["tag", "-l", "--points-at", "HEAD"],
        &["tag", "-l", "--points-at", "HEAD~1"],
        &["cat-file", "-t", "release-1.0"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &repo.git_out(args),
            &repo.rgit_out(args),
        );
    }
    // The annotated tag object git reads back must contain our message.
    let fsck = repo.try_git(&["fsck", "--strict"]);
    assert_success("git fsck after tag", &fsck);
    let shown = common::stdout(&repo.try_git(&["cat-file", "-p", "release-1.0"]));
    assert!(shown.contains("version one"), "tag message missing: {shown}");
    assert!(shown.contains("type commit"), "tag header missing: {shown}");

    // Duplicate creation fails; -f recreates.
    assert_failure("rgit tag light again", &repo.try_rgit(&["tag", "light"]));
    assert_success("rgit tag -f light HEAD~1", &repo.try_rgit(&["tag", "-f", "light", "HEAD~1"]));
    assert_same(
        "light tag moved",
        &repo.git_out(&["rev-parse", "light"]),
        &repo.rgit_out(&["rev-parse", "HEAD~1"]),
    );

    // Deletion output matches git's format; verify via git list afterwards.
    let deleted = repo.try_rgit(&["tag", "-d", "notes", "light"]);
    assert_success("rgit tag -d", &deleted);
    let deleted_text = common::stdout(&deleted);
    assert!(deleted_text.contains("Deleted tag 'notes' (was "), "{deleted_text}");
    assert!(deleted_text.contains("Deleted tag 'light' (was "), "{deleted_text}");
    assert_same(
        "rgit tag list after delete",
        &repo.git_out(&["tag", "-l"]),
        &repo.rgit_out(&["tag", "-l"]),
    );
    assert_failure("rgit tag -d missing", &repo.try_rgit(&["tag", "-d", "no-such-tag"]));
    assert_failure("rgit tag bad..name", &repo.try_rgit(&["tag", "bad..name"]));
}

#[test]
fn config_matches_git() {
    let pair = Pair::new();
    let read_local = |repo: &TestRepo| -> String {
        std::fs::read_to_string(repo.path_of(".git/config")).expect("read config")
    };
    let config_bytes = |repo: &TestRepo| -> String { read_local(repo) };

    // Set/get in local scope; file bytes must agree with git's formatting.
    pair.both(|repo| {
        assert_success(
            "set user.name",
            &repo.try_git(&["config", "user.name", "Placeholder"]),
        );
    });
    // redo the same operations with each tool on its own repo
    for (repo, use_rgit) in [(&pair.git, false), (&pair.rgit, true)] {
        let run = |args: &[&str]| {
            if use_rgit {
                repo.try_rgit(args)
            } else {
                repo.try_git(args)
            }
        };
        assert_success("set name", &run(&["config", "user.name", "Rgit Test"]));
        assert_success(
            "set email",
            &run(&["config", "user.email", "rgit-test@example.com"]),
        );
        assert_success("set bare", &run(&["config", "core.bare", "false"]));
        assert_success(
            "set remote url",
            &run(&[
                "config",
                "remote.origin.url",
                "https://example.com/repo.git",
            ]),
        );
        assert_success(
            "set remote fetch",
            &run(&[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ]),
        );
        assert_success(
            "set quoted",
            &run(&["config", "alias.st", "status -sb # not comment"]),
        );
    }
    assert_same(
        "local config file bytes",
        &config_bytes(&pair.git),
        &config_bytes(&pair.rgit),
    );

    for args in [
        &["config", "--get", "user.name"][..],
        &["config", "user.name"],
        &["config", "--get", "remote.origin.url"],
        &["config", "--list"],
        &["config", "--get-regexp", "^user\\."],
        &["config", "--get-regexp", "remote\\..*"],
        &["config", "--bool", "--get", "core.bare"],
        &["config", "--get", "alias.st"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &pair.git.git_out(args),
            &pair.rgit.rgit_out(args),
        );
    }

    // Missing key: exit 1, no stdout.
    let missing = pair.rgit.try_rgit(&["config", "--get", "no.such.key"]);
    assert_failure("rgit config missing key", &missing);
    assert!(common::stdout(&missing).is_empty());

    // Multi-values via --add.
    for (repo, use_rgit) in [(&pair.git, false), (&pair.rgit, true)] {
        let run = |args: &[&str]| {
            if use_rgit {
                repo.try_rgit(args)
            } else {
                repo.try_git(args)
            }
        };
        assert_success(
            "add fetch 2",
            &run(&[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/tags/*:refs/tags/*",
            ]),
        );
    }
    assert_same(
        "config bytes after --add",
        &config_bytes(&pair.git),
        &config_bytes(&pair.rgit),
    );
    assert_same(
        "rgit config --get-all",
        &pair
            .git
            .git_out(&["config", "--get-all", "remote.origin.fetch"]),
        &pair
            .rgit
            .rgit_out(&["config", "--get-all", "remote.origin.fetch"]),
    );
    // Plain set with multiple values present must fail in both.
    assert_failure(
        "git config set over multiple values",
        &pair.git.try_git(&["config", "remote.origin.fetch", "x"]),
    );
    assert_failure(
        "rgit config set over multiple values",
        &pair.rgit.try_rgit(&["config", "remote.origin.fetch", "x"]),
    );

    // --replace-all collapses to one value.
    for (repo, use_rgit) in [(&pair.git, false), (&pair.rgit, true)] {
        let run = |args: &[&str]| {
            if use_rgit {
                repo.try_rgit(args)
            } else {
                repo.try_git(args)
            }
        };
        assert_success(
            "replace-all",
            &run(&[
                "config",
                "--replace-all",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ]),
        );
    }
    assert_same(
        "config bytes after replace-all",
        &config_bytes(&pair.git),
        &config_bytes(&pair.rgit),
    );

    // Unset removes key; empty sections disappear (file bytes compared).
    for (repo, use_rgit) in [(&pair.git, false), (&pair.rgit, true)] {
        let run = |args: &[&str]| {
            if use_rgit {
                repo.try_rgit(args)
            } else {
                repo.try_git(args)
            }
        };
        assert_success("unset alias", &run(&["config", "--unset", "alias.st"]));
    }
    assert_same(
        "config bytes after unset",
        &config_bytes(&pair.git),
        &config_bytes(&pair.rgit),
    );
    assert_failure(
        "rgit config --unset missing",
        &pair.rgit.try_rgit(&["config", "--unset", "alias.st"]),
    );
    assert_same(
        "rgit config --list after unset",
        &pair.git.git_out(&["config", "--list"]),
        &pair.rgit.rgit_out(&["config", "--list"]),
    );

    // Global scope: separate HOME per repo; precedence local > global.
    for (repo, use_rgit) in [(&pair.git, false), (&pair.rgit, true)] {
        let run = |args: &[&str]| {
            if use_rgit {
                repo.try_rgit(args)
            } else {
                repo.try_git(args)
            }
        };
        assert_success(
            "set global name",
            &run(&["config", "--global", "user.name", "Global Name"]),
        );
        assert_success(
            "set global editor",
            &run(&["config", "--global", "core.editor", "vim"]),
        );
    }
    assert_same(
        "rgit config --global --get",
        &pair
            .git
            .git_out(&["config", "--global", "--get", "user.name"]),
        &pair
            .rgit
            .rgit_out(&["config", "--global", "--get", "user.name"]),
    );
    assert_same(
        "local wins over global",
        &pair.git.git_out(&["config", "--get", "user.name"]),
        &pair.rgit.rgit_out(&["config", "--get", "user.name"]),
    );
    assert_same(
        "rgit config --list with scopes",
        &pair.git.git_out(&["config", "--list"]),
        &pair.rgit.rgit_out(&["config", "--list"]),
    );

    // Typed values: --int with suffixes, --bool normalization on write.
    for (repo, use_rgit) in [(&pair.git, false), (&pair.rgit, true)] {
        let run = |args: &[&str]| {
            if use_rgit {
                repo.try_rgit(args)
            } else {
                repo.try_git(args)
            }
        };
        assert_success("set int", &run(&["config", "--int", "gc.auto", "1k"]));
        assert_success(
            "set bool",
            &run(&["config", "--bool", "fetch.prune", "yes"]),
        );
    }
    assert_same(
        "rgit config --int --get",
        &pair.git.git_out(&["config", "--int", "--get", "gc.auto"]),
        &pair.rgit.rgit_out(&["config", "--int", "--get", "gc.auto"]),
    );
    assert_same(
        "rgit config --bool --get",
        &pair
            .git
            .git_out(&["config", "--bool", "--get", "fetch.prune"]),
        &pair
            .rgit
            .rgit_out(&["config", "--bool", "--get", "fetch.prune"]),
    );
    assert_same(
        "config bytes after typed sets",
        &config_bytes(&pair.git),
        &config_bytes(&pair.rgit),
    );
}

fn config_bytes(repo: &TestRepo) -> Vec<u8> {
    std::fs::read(repo.path().join(".git/config")).expect("read .git/config")
}

#[test]
fn remote_lifecycle_matches_git() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("a.txt", "one\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
    });

    let git_out = pair.git.git_out(&["remote", "add", "origin", "https://example.invalid/repo.git"]);
    let rgit_out = pair.rgit.rgit_out(&["remote", "add", "origin", "https://example.invalid/repo.git"]);
    assert_same("remote add stdout", &git_out, &rgit_out);
    assert_same(
        "config after remote add",
        &String::from_utf8_lossy(&config_bytes(&pair.git)),
        &String::from_utf8_lossy(&config_bytes(&pair.rgit)),
    );

    for args in [
        &["remote"][..],
        &["remote", "-v"],
        &["remote", "get-url", "origin"],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &pair.git.git_out(args),
            &pair.rgit.rgit_out(args),
        );
    }

    let git_out = pair.git.git_out(&["remote", "set-url", "origin", "https://example.invalid/other.git"]);
    let rgit_out = pair.rgit.rgit_out(&["remote", "set-url", "origin", "https://example.invalid/other.git"]);
    assert_same("remote set-url stdout", &git_out, &rgit_out);
    assert_same(
        "config after set-url",
        &String::from_utf8_lossy(&config_bytes(&pair.git)),
        &String::from_utf8_lossy(&config_bytes(&pair.rgit)),
    );
    assert_same(
        "url after set-url",
        &pair.git.git_out(&["remote", "get-url", "origin"]),
        &pair.rgit.rgit_out(&["remote", "get-url", "origin"]),
    );

    // Renaming updates the remote section, fetch refspec, branch remote
    // settings, and remote-tracking refs.
    pair.both(|repo| {
        let head = repo.git_ok(&["rev-parse", "HEAD"]);
        repo.git_ok(&["update-ref", "refs/remotes/origin/main", &head]);
        repo.git_ok(&["config", "branch.main.remote", "origin"]);
    });
    let git_out = pair.git.git_out(&["remote", "rename", "origin", "upstream"]);
    let rgit_out = pair.rgit.rgit_out(&["remote", "rename", "origin", "upstream"]);
    assert_same("remote rename stdout", &git_out, &rgit_out);
    pair.assert_parity("refs after remote rename", &["for-each-ref"]);
    assert_same(
        "config after remote rename",
        &String::from_utf8_lossy(&config_bytes(&pair.git)),
        &String::from_utf8_lossy(&config_bytes(&pair.rgit)),
    );

    // Remote-tracking refs owned by the remote are removed with it.
    let git_out = pair.git.git_out(&["remote", "rm", "upstream"]);
    let rgit_out = pair.rgit.rgit_out(&["remote", "rm", "upstream"]);
    assert_same("remote rm stdout", &git_out, &rgit_out);
    pair.assert_parity("refs after remote rm", &["for-each-ref"]);
    assert_same(
        "config after remote rm",
        &String::from_utf8_lossy(&config_bytes(&pair.git)),
        &String::from_utf8_lossy(&config_bytes(&pair.rgit)),
    );

    let missing = pair.rgit.try_rgit(&["remote", "get-url", "origin"]);
    assert_failure("rgit remote get-url missing", &missing);
    assert!(
        common::stderr(&missing).contains("No such remote"),
        "unexpected missing-remote error: {}",
        common::stderr(&missing)
    );
}

fn merge_ff_fixture(repo: &TestRepo) {
    repo.write("file.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("file.txt", "feature\n");
    repo.git_ok(&["commit", "-q", "-am", "feature"]);
    repo.git_ok(&["checkout", "-q", "-"]);
}

#[test]
fn merge_fast_forward_matches_git() {
    let pair = Pair::new();
    pair.both(merge_ff_fixture);

    let git_out = pair.git.git_out(&["merge", "feature"]);
    let rgit_out = pair.rgit.rgit_out(&["merge", "feature"]);
    assert_same("ff merge stdout", &git_out, &rgit_out);
    pair.assert_parity("ff merge HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("ff merge status", &["status", "--porcelain"]);
    pair.assert_parity("ff merge reflog subjects", &["reflog", "--format=%gs"]);
    assert!(!pair.rgit.path_of(".git/MERGE_HEAD").exists());
}

fn merge_true_fixture(repo: &TestRepo) {
    repo.write("shared.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("feature.txt", "feature\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feature"]);
    repo.git_ok(&["checkout", "-q", "-"]);
    repo.write("main.txt", "main\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "main"]);
}

#[test]
fn merge_true_merge_matches_git() {
    let pair = Pair::new();
    pair.both(merge_true_fixture);

    let git_out = pair.git.git_out(&["merge", "feature"]);
    let rgit_out = pair.rgit.rgit_out(&["merge", "feature"]);
    assert_same("true merge stdout", &git_out, &rgit_out);
    pair.assert_parity("merge commit id", &["rev-parse", "HEAD"]);
    pair.assert_parity("merge parents", &["rev-list", "--parents", "-n1", "HEAD"]);
    pair.assert_parity("merge status", &["status", "--porcelain"]);
    pair.assert_parity("merge tree", &["ls-tree", "-r", "HEAD"]);
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);
}

fn merge_conflict_fixture(repo: &TestRepo) {
    repo.write("file.txt", "one\ntwo\nthree\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("file.txt", "one\nfeature\nthree\n");
    repo.git_ok(&["commit", "-am", "feature"]);
    repo.git_ok(&["checkout", "-q", "-"]);
    repo.write("file.txt", "one\nmain\nthree\n");
    repo.git_ok(&["commit", "-am", "main"]);
}

#[test]
fn merge_conflict_abort_and_resolution_interoperate_with_git() {
    let pair = Pair::new();
    pair.both(merge_conflict_fixture);

    assert_failure("git conflict merge", &pair.git.try_git(&["merge", "feature"]));
    assert_failure("rgit conflict merge", &pair.rgit.try_rgit(&["merge", "feature"]));
    pair.assert_parity("conflict index stages", &["ls-files", "-s"]);
    pair.assert_parity("conflict status", &["status", "--porcelain"]);
    assert_same(
        "conflict marker contents",
        &pair.git.read("file.txt"),
        &pair.rgit.read("file.txt"),
    );
    assert_same(
        "MERGE_HEAD",
        &pair.git.read(".git/MERGE_HEAD"),
        &pair.rgit.read(".git/MERGE_HEAD"),
    );

    let pair = Pair::new();
    pair.both(merge_conflict_fixture);
    assert_failure("git conflict merge abort setup", &pair.git.try_git(&["merge", "feature"]));
    assert_failure("rgit conflict merge abort setup", &pair.rgit.try_rgit(&["merge", "feature"]));
    let git_out = pair.git.git_out(&["merge", "--abort"]);
    let rgit_out = pair.rgit.rgit_out(&["merge", "--abort"]);
    assert_same("merge abort stdout", &git_out, &rgit_out);
    pair.assert_parity("abort status", &["status", "--porcelain"]);
    assert_same("abort file", &pair.git.read("file.txt"), &pair.rgit.read("file.txt"));
    assert!(!pair.rgit.path_of(".git/MERGE_HEAD").exists());

    let pair = Pair::new();
    pair.both(merge_conflict_fixture);
    assert_failure("git conflict merge resolve setup", &pair.git.try_git(&["merge", "feature"]));
    assert_failure("rgit conflict merge resolve setup", &pair.rgit.try_rgit(&["merge", "feature"]));
    pair.both(|repo| {
        repo.write("file.txt", "one\nresolved\nthree\n");
    });
    pair.git.git_ok(&["add", "file.txt"]);
    pair.rgit.rgit_ok(&["add", "file.txt"]);
    pair.git.git_ok(&["commit", "-m", "Merge branch 'feature'"]);
    pair.rgit.rgit_ok(&["commit"]);
    pair.assert_parity("resolved merge commit id", &["rev-parse", "HEAD"]);
    pair.assert_parity("resolved merge parents", &["rev-list", "--parents", "-n1", "HEAD"]);
    pair.assert_parity("resolved merge status", &["status", "--porcelain"]);
}

#[test]
fn diff_detects_similarity_based_renames() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("old.txt", "alpha\nbeta\ngamma\ndelta\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["rm", "-q", "old.txt"]);
        repo.write("new.txt", "alpha\nbeta changed\ngamma\ndelta\n");
        repo.git_ok(&["add", "new.txt"]);
    });

    pair.assert_parity("similar rename staged status", &["diff", "--cached", "--name-status"]);
    pair.assert_parity("similar rename staged patch", &["diff", "--cached", "-M"]);
    pair.assert_parity("similar rename staged stat", &["diff", "--cached", "--stat"]);
}

/// Path of the synthetic upstream repository created next to (not
/// inside) a test repository, so the relative remote URL
/// `../upstream` is byte-identical for the git and rgit sides.
fn upstream_path(repo: &TestRepo) -> std::path::PathBuf {
    repo.root().join("upstream")
}

/// Create the upstream fixture: one commit (identical to the work
/// repository's base commit, same fixed identity/date) on the default
/// branch plus a `feature` branch at the same commit.
fn make_upstream(repo: &TestRepo, default_branch: &str) {
    let upstream = upstream_path(repo);
    std::fs::create_dir_all(&upstream).expect("create upstream dir");
    repo.git_in_ok(&upstream, &["init", "-b", default_branch]);
    std::fs::write(upstream.join("a.txt"), "one\n").expect("write upstream file");
    repo.git_in_ok(&upstream, &["add", "."]);
    repo.git_in_ok(&upstream, &["commit", "-m", "base"]);
    repo.git_in_ok(&upstream, &["branch", "feature"]);
}

/// A git/rgit pair with a base commit, a fetched local-path `origin`,
/// and pull configuration for the default branch and `feature`.
/// Returns the pair and the default branch name.
fn fetched_local_remote_pair() -> (Pair, String) {
    let pair = Pair::new();
    let default_branch = pair.git.git_ok(&["symbolic-ref", "--short", "HEAD"]);
    pair.both(|repo| {
        repo.write("a.txt", "one\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        make_upstream(repo, &default_branch);
        repo.git_ok(&["remote", "add", "origin", "../upstream"]);
        repo.git_ok(&["fetch", "origin"]);
        repo.git_ok(&[
            "config",
            &format!("branch.{default_branch}.remote"),
            "origin",
        ]);
        repo.git_ok(&[
            "config",
            &format!("branch.{default_branch}.merge"),
            &format!("refs/heads/{default_branch}"),
        ]);
        repo.git_ok(&["config", "branch.feature.remote", "origin"]);
        repo.git_ok(&["config", "branch.feature.merge", "refs/heads/feature"]);
    });
    (pair, default_branch)
}

#[test]
fn remote_show_matches_git() {
    let (pair, default_branch) = fetched_local_remote_pair();

    // Upstream moves on after the fetch: `feature` disappears and
    // `brandnew` appears, so queried output has new/stale entries.
    pair.both(|repo| {
        let upstream = upstream_path(repo);
        repo.git_in_ok(&upstream, &["branch", "brandnew"]);
        repo.git_in_ok(&upstream, &["branch", "-D", "feature"]);
    });

    for args in [
        &["remote", "show", "-n", "origin"][..],
        &["remote", "show", "origin"][..],
        &["remote", "show"][..],
        &["remote", "-v", "show"][..],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &pair.git.git_out(args),
            &pair.rgit.rgit_out(args),
        );
    }

    // A separate push URL and a rebase pull config change the printed
    // URLs and the pull-section spacing.
    pair.both(|repo| {
        repo.git_ok(&[
            "config",
            "remote.origin.pushurl",
            "https://example.invalid/push.git",
        ]);
        repo.git_ok(&[
            "config",
            &format!("branch.{default_branch}.rebase"),
            "true",
        ]);
    });
    assert_same(
        "rgit remote show -n origin with pushurl/rebase",
        &pair.git.git_out(&["remote", "show", "-n", "origin"]),
        &pair.rgit.rgit_out(&["remote", "show", "-n", "origin"]),
    );
    assert_same(
        "rgit remote show origin with pushurl/rebase",
        &pair.git.git_out(&["remote", "show", "origin"]),
        &pair.rgit.rgit_out(&["remote", "show", "origin"]),
    );

    // A non-local remote is not contacted for `-n`, which matches
    // Git's no-query output; a queried `show` against an unreachable
    // loopback remote fails loudly instead of passing cached refs
    // off as live state.
    pair.both(|repo| {
        repo.git_ok(&[
            "remote",
            "add",
            "httpsremote",
            "https://example.invalid/repo.git",
        ]);
        repo.git_ok(&[
            "remote",
            "add",
            "deadremote",
            "git://127.0.0.1:1/repo.git",
        ]);
    });
    assert_same(
        "rgit remote show -n httpsremote",
        &pair.git.git_out(&["remote", "show", "-n", "httpsremote"]),
        &pair.rgit.rgit_out(&["remote", "show", "-n", "httpsremote"]),
    );
    assert_same(
        "rgit remote show -n deadremote",
        &pair.git.git_out(&["remote", "show", "-n", "deadremote"]),
        &pair.rgit.rgit_out(&["remote", "show", "-n", "deadremote"]),
    );
    let dead = pair.rgit.try_rgit(&["remote", "show", "deadremote"]);
    assert_failure("rgit remote show deadremote (unreachable)", &dead);
    assert!(
        common::stderr(&dead).contains("failed to query remote 'deadremote'"),
        "unexpected dead-remote show error: {}",
        common::stderr(&dead)
    );

    let missing = pair.rgit.try_rgit(&["remote", "show", "nope"]);
    assert_failure("rgit remote show missing", &missing);
    assert!(
        common::stderr(&missing).contains("No such remote"),
        "unexpected missing-remote error: {}",
        common::stderr(&missing)
    );
}

#[test]
fn remote_prune_matches_git() {
    let (pair, default_branch) = fetched_local_remote_pair();

    // `feature` vanishes upstream; `gone` is a purely local stale ref
    // and `other/thing` is not covered by origin's refspec at all.
    pair.both(|repo| {
        let upstream = upstream_path(repo);
        repo.git_in_ok(&upstream, &["branch", "-D", "feature"]);
        let head = repo.git_ok(&["rev-parse", &format!("refs/remotes/origin/{default_branch}")]);
        repo.git_ok(&["update-ref", "refs/remotes/origin/gone", &head]);
        repo.git_ok(&["update-ref", "refs/remotes/other/thing", &head]);
    });

    for args in [
        &["remote", "prune", "-n", "origin"][..],
        &["remote", "prune", "--dry-run", "origin"][..],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &pair.git.git_out(args),
            &pair.rgit.rgit_out(args),
        );
    }
    pair.assert_parity("refs after prune dry-run", &["for-each-ref"]);

    assert_same(
        "rgit remote prune origin",
        &pair.git.git_out(&["remote", "prune", "origin"]),
        &normalize_remote_messages(&pair.rgit.rgit_out(&["remote", "prune", "origin"])),
    );
    pair.assert_parity("refs after prune", &["for-each-ref"]);

    assert_same(
        "rgit remote prune origin (nothing stale)",
        &pair.git.git_out(&["remote", "prune", "origin"]),
        &normalize_remote_messages(&pair.rgit.rgit_out(&["remote", "prune", "origin"])),
    );

    // A HEAD symref pointing at a stale ref produces dangling warnings.
    pair.both(|repo| {
        let head = repo.git_ok(&["rev-parse", &format!("refs/remotes/origin/{default_branch}")]);
        repo.git_ok(&["update-ref", "refs/remotes/origin/gone2", &head]);
        repo.git_ok(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/gone2",
        ]);
    });
    assert_same(
        "rgit remote prune -n origin (dangling)",
        &normalize_remote_messages(&pair.git.git_out(&["remote", "prune", "-n", "origin"])),
        &normalize_remote_messages(&pair.rgit.rgit_out(&["remote", "prune", "-n", "origin"])),
    );
    assert_same(
        "rgit remote prune origin (dangling)",
        &normalize_remote_messages(&pair.git.git_out(&["remote", "prune", "origin"])),
        &normalize_remote_messages(&pair.rgit.rgit_out(&["remote", "prune", "origin"])),
    );
    pair.assert_parity(
        "refs after dangling prune",
        &["for-each-ref"],
    );

    // An unreachable network remote fails loudly instead of guessing
    // which refs are stale (loopback port 1 refuses connections).
    pair.both(|repo| {
        repo.git_ok(&[
            "remote",
            "add",
            "deadremote",
            "git://127.0.0.1:1/repo.git",
        ]);
    });
    for args in [
        &["remote", "prune", "deadremote"][..],
        &["remote", "prune", "-n", "deadremote"][..],
    ] {
        let nonlocal = pair.rgit.try_rgit(args);
        assert_failure(&format!("rgit {}", args.join(" ")), &nonlocal);
        assert!(
            common::stderr(&nonlocal).contains("failed to query remote 'deadremote'"),
            "unexpected prune error: {}",
            common::stderr(&nonlocal)
        );
    }

    let missing = pair.rgit.try_rgit(&["remote", "prune", "nope"]);
    assert_failure("rgit remote prune missing", &missing);
    assert!(
        common::stderr(&missing).contains("No such remote"),
        "unexpected missing-remote error: {}",
        common::stderr(&missing)
    );
}

#[test]
fn remote_set_head_matches_git() {
    let (pair, default_branch) = fetched_local_remote_pair();

    // Explicit branch: silent, and the symref is observable via git.
    assert_same(
        "rgit remote set-head origin feature stdout",
        &pair.git.git_out(&["remote", "set-head", "origin", "feature"]),
        &pair.rgit.rgit_out(&["remote", "set-head", "origin", "feature"]),
    );
    pair.assert_parity(
        "origin/HEAD after explicit set-head",
        &["symbolic-ref", "refs/remotes/origin/HEAD"],
    );

    // Invalid branch: same stderr from both binaries.
    let git_out = pair.git.try_git(&["remote", "set-head", "origin", "bogus"]);
    let rgit_out = pair.rgit.try_rgit(&["remote", "set-head", "origin", "bogus"]);
    assert_failure("git remote set-head bogus", &git_out);
    assert_failure("rgit remote set-head bogus", &rgit_out);
    assert_same(
        "remote set-head bogus stderr",
        &common::stderr(&git_out),
        &common::stderr(&rgit_out),
    );

    // --auto reports and moves HEAD back to the upstream default.
    for args in [
        &["remote", "set-head", "-a", "origin"][..],
        &["remote", "set-head", "--auto", "origin"][..],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &normalize_remote_messages(&pair.git.git_out(args)),
            &normalize_remote_messages(&pair.rgit.rgit_out(args)),
        );
    }
    pair.assert_parity(
        "origin/HEAD after set-head -a",
        &["symbolic-ref", "refs/remotes/origin/HEAD"],
    );

    // --delete removes the symref and is idempotent.
    for args in [
        &["remote", "set-head", "-d", "origin"][..],
        &["remote", "set-head", "--delete", "origin"][..],
    ] {
        assert_same(
            &format!("rgit {}", args.join(" ")),
            &pair.git.git_out(args),
            &pair.rgit.rgit_out(args),
        );
        pair.assert_parity(
            "refs after set-head delete",
            &["for-each-ref"],
        );
    }

    // --auto recreates a missing HEAD, and also replaces a detached
    // HEAD or one pointing outside this remote's refs.
    assert_same(
        "rgit remote set-head -a origin (recreate)",
        &normalize_remote_messages(&pair.git.git_out(&["remote", "set-head", "-a", "origin"])),
        &normalize_remote_messages(&pair.rgit.rgit_out(&["remote", "set-head", "-a", "origin"])),
    );
    pair.both(|repo| {
        let head = repo.git_ok(&["rev-parse", &format!("refs/remotes/origin/{default_branch}")]);
        repo.git_ok(&["update-ref", "refs/remotes/other/thing", &head]);
        repo.git_ok(&["update-ref", "--no-deref", "refs/remotes/origin/HEAD", &head]);
    });
    assert_same(
        "rgit remote set-head -a origin (detached prev)",
        &normalize_remote_messages(&pair.git.git_out(&["remote", "set-head", "-a", "origin"])),
        &normalize_remote_messages(&pair.rgit.rgit_out(&["remote", "set-head", "-a", "origin"])),
    );
    pair.both(|repo| {
        repo.git_ok(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/other/thing",
        ]);
    });
    assert_same(
        "rgit remote set-head -a origin (prev outside remote)",
        &normalize_remote_messages(&pair.git.git_out(&["remote", "set-head", "-a", "origin"])),
        &normalize_remote_messages(&pair.rgit.rgit_out(&["remote", "set-head", "-a", "origin"])),
    );
    pair.assert_parity(
        "origin/HEAD after set-head -a replacements",
        &["symbolic-ref", "refs/remotes/origin/HEAD"],
    );

    // Ambiguous upstream HEAD (several branches at the HEAD commit,
    // upstream HEAD detached): both refuse and print the same advice.
    pair.both(|repo| {
        let upstream = upstream_path(repo);
        repo.git_in_ok(&upstream, &["branch", "another"]);
        repo.git_in_ok(&upstream, &["update-ref", "--no-deref", "HEAD", &format!("refs/heads/{default_branch}")]);
    });
    let git_out = pair.git.try_git(&["remote", "set-head", "-a", "origin"]);
    let rgit_out = pair.rgit.try_rgit(&["remote", "set-head", "-a", "origin"]);
    assert_failure("git remote set-head -a ambiguous", &git_out);
    assert_failure("rgit remote set-head -a ambiguous", &rgit_out);
    assert_same(
        "remote set-head -a ambiguous stderr",
        &common::stderr(&git_out),
        &common::stderr(&rgit_out),
    );

    // Missing remote with an explicit branch is a bad-ref error, and
    // malformed invocations fail on the rgit side.
    let git_out = pair.git.try_git(&["remote", "set-head", "nope", "bogus"]);
    let rgit_out = pair.rgit.try_rgit(&["remote", "set-head", "nope", "bogus"]);
    assert_failure("git remote set-head missing bogus", &git_out);
    assert_failure("rgit remote set-head missing bogus", &rgit_out);
    assert_same(
        "remote set-head missing bogus stderr",
        &common::stderr(&git_out),
        &common::stderr(&rgit_out),
    );
    for args in [
        &["remote", "set-head"][..],
        &["remote", "set-head", "-a", "-d", "origin"][..],
        &["remote", "set-head", "origin"][..],
    ] {
        assert_failure(
            &format!("rgit {}", args.join(" ")),
            &pair.rgit.try_rgit(args),
        );
    }

    // --auto for an unreachable network remote fails loudly instead
    // of guessing where HEAD points.
    pair.both(|repo| {
        repo.git_ok(&[
            "remote",
            "add",
            "deadremote",
            "git://127.0.0.1:1/repo.git",
        ]);
    });
    let nonlocal = pair.rgit.try_rgit(&["remote", "set-head", "-a", "deadremote"]);
    assert_failure("rgit remote set-head -a unreachable remote", &nonlocal);
    assert!(
        common::stderr(&nonlocal).contains("failed to query remote 'deadremote'"),
        "unexpected set-head error: {}",
        common::stderr(&nonlocal)
    );
}
