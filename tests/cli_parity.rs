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

use common::{Pair, TestRepo, assert_failure, assert_same, assert_success};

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
        repo.try_git(&["symbolic-ref", "-q", "HEAD"]).status.success() == false,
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

    for args in [
        &["ls-files"][..],
        &["ls-files", "-s"],
        &["ls-files", "-t"],
        &["ls-files", "-d"],
        &["ls-files", "-m"],
        &["ls-files", "tracked.txt"],
        &["ls-files", "sub"],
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
