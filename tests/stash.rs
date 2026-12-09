//! `rgit stash` interoperability tests.
//!
//! rgit performs every stash operation asserted here; system git is only the
//! verifier (object inspection, `fsck`, reflog/status comparisons) plus, in
//! the dedicated interop test, the operator of a stash rgit created (and the
//! creator of a stash rgit must apply).

mod common;

use common::{TestRepo, assert_failure, stderr, stdout};

fn branch(repo: &TestRepo) -> String {
    repo.git_ok(&["symbolic-ref", "--short", "HEAD"])
}

/// Repository with one rgit commit: `a.txt` and `b.txt` at their base contents.
fn committed_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("a.txt", "a base\n");
    repo.write("b.txt", "b base\n");
    repo.rgit_ok(&["add", "."]);
    repo.rgit_ok(&["commit", "-m", "initial commit"]);
    repo
}

#[test]
fn push_pop_roundtrip_and_system_git_structure() {
    let repo = committed_repo();
    let branch = branch(&repo);

    // Staged change to a.txt, further worktree change on top, an unstaged
    // change to b.txt, and an untracked file that must be left alone.
    repo.write("a.txt", "a staged\n");
    repo.rgit_ok(&["add", "a.txt"]);
    repo.write("a.txt", "a worktree\n");
    repo.write("b.txt", "b worktree\n");
    repo.write("untracked.txt", "leave me\n");

    let out = repo.rgit_out(&["stash", "push", "-m", "my stash"]);
    assert_eq!(
        out,
        format!("Saved working directory and index state On {branch}: my stash\n")
    );
    assert_eq!(repo.read("a.txt"), "a base\n");
    assert_eq!(repo.read("b.txt"), "b base\n");
    assert_eq!(repo.read("untracked.txt"), "leave me\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "?? untracked.txt");

    // The stash is an ordinary two-parent Git commit under refs/stash, with
    // the index state as its second parent.
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);
    let parents: Vec<String> = repo
        .git_ok(&["rev-list", "--parents", "-n1", "refs/stash"])
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert_eq!(parents.len(), 3, "stash commit must have two parents");
    let w_commit = parents[0].clone();
    assert_eq!(parents[1], head, "first parent is the base commit");
    let i_commit = parents[2].clone();
    let i_parents: Vec<String> = repo
        .git_ok(&["rev-list", "--parents", "-n1", "refs/stash^2"])
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        i_parents,
        [i_commit, head.clone()],
        "index commit's parent is the base"
    );

    // Trees: W carries the worktree state, I carries the staged state.
    assert_eq!(repo.git_ok(&["show", "refs/stash:a.txt"]), "a worktree");
    assert_eq!(repo.git_ok(&["show", "refs/stash^2:a.txt"]), "a staged");
    assert_eq!(repo.git_ok(&["show", "refs/stash:b.txt"]), "b worktree");
    assert_eq!(repo.git_ok(&["show", "refs/stash^2:b.txt"]), "b base");

    // Commit messages match Git's stash format exactly.
    let w_raw = repo.git_out(&["cat-file", "-p", "refs/stash"]);
    assert!(
        w_raw.ends_with(&format!("\n\nOn {branch}: my stash")),
        "unexpected W commit object:\n{w_raw}"
    );
    let i_raw = repo.git_out(&["cat-file", "-p", "refs/stash^2"]);
    assert!(
        i_raw.ends_with(&format!(
            "\n\nindex on {branch}: {sh} initial commit\n",
            sh = &head[..7]
        )),
        "unexpected I commit object:\n{i_raw}"
    );

    // list/show agree with system git byte-for-byte.
    let expected_list = format!("stash@{{0}}: On {branch}: my stash\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), expected_list);
    assert_eq!(repo.git_out(&["stash", "list"]), expected_list);
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--stat"]),
        repo.git_out(&["stash", "show", "--stat"])
    );
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--name-only"]),
        repo.git_out(&["stash", "show", "--name-only"])
    );
    assert_eq!(
        repo.rgit_ok(&["stash", "show", "--name-only"]),
        "a.txt\nb.txt"
    );
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--name-status"]),
        repo.git_out(&["stash", "show", "--name-status"])
    );
    let patch = repo.rgit_out(&["stash", "show", "-p"]);
    assert!(patch.contains("diff --git a/a.txt b/a.txt"), "{patch}");
    assert!(patch.contains("+a worktree"), "{patch}");

    // Default pop restores the worktree state (staged-ness is dropped, like
    // Git) and drops the entry.
    let pop_out = repo.rgit_out(&["stash", "pop"]);
    assert!(
        pop_out.contains(&format!("Dropped refs/stash@{{0}} ({w_commit})")),
        "{pop_out}"
    );
    assert_eq!(repo.read("a.txt"), "a worktree\n");
    assert_eq!(repo.read("b.txt"), "b worktree\n");
    assert_eq!(repo.read("untracked.txt"), "leave me\n");
    assert_eq!(
        repo.git_out(&["status", "--porcelain"]),
        " M a.txt\n M b.txt\n?? untracked.txt\n"
    );
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
    assert_eq!(repo.git_out(&["stash", "list"]), "");
}

#[test]
fn show_honours_rename_detection_options() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let old_text: String = (0..20).map(|i| format!("line {i}\n")).collect();
    repo.write("old.txt", &old_text);
    repo.rgit_ok(&["add", "."]);
    repo.rgit_ok(&["commit", "-m", "initial commit"]);

    repo.remove("old.txt");
    repo.write("new.txt", old_text.replace("line 5\n", "line five changed\n"));
    repo.rgit_ok(&["stash", "push", "-m", "rename stash"]);

    for args in [
        &["stash", "show", "--name-status"][..],
        &["stash", "show", "--no-renames", "--name-status"],
        &["stash", "show", "-M90", "--name-status"],
        &["stash", "show", "-M90", "--stat"],
        &["stash", "show", "-M90", "-p"],
    ] {
        assert_eq!(
            repo.rgit_out(args),
            repo.git_out(args),
            "{} differs from system git",
            args.join(" ")
        );
    }
}

#[test]
fn default_message_multiple_entries_and_drop() {
    let repo = committed_repo();
    let branch = branch(&repo);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);

    repo.write("a.txt", "one\n");
    let out = repo.rgit_out(&["stash"]);
    assert_eq!(
        out,
        format!(
            "Saved working directory and index state WIP on {branch}: {sh} initial commit\n",
            sh = &head[..7]
        )
    );

    repo.write("a.txt", "two\n");
    repo.rgit_ok(&["stash", "push", "-m", "second"]);
    let oldest_w = repo.git_ok(&["rev-parse", "refs/stash@{1}"]);

    let expected = format!(
        "stash@{{0}}: On {branch}: second\nstash@{{1}}: WIP on {branch}: {sh} initial commit\n",
        sh = &head[..7]
    );
    assert_eq!(repo.rgit_out(&["stash", "list"]), expected);
    assert_eq!(repo.git_out(&["stash", "list"]), expected);

    // Out-of-range selectors fail and leave the stack untouched.
    assert_failure(
        "drop out of range",
        &repo.try_rgit(&["stash", "drop", "stash@{9}"]),
    );
    assert_failure("pop out of range", &repo.try_rgit(&["stash", "pop", "9"]));
    assert_eq!(repo.rgit_out(&["stash", "list"]), expected);

    // Dropping the oldest entry rewrites the reflog chain.
    let dropped = repo.rgit_out(&["stash", "drop", "stash@{1}"]);
    assert_eq!(dropped, format!("Dropped stash@{{1}} ({oldest_w})\n"));
    assert_eq!(
        repo.rgit_out(&["stash", "list"]),
        format!("stash@{{0}}: On {branch}: second\n")
    );
    let short = repo.git_ok(&["rev-parse", "--short=7", "refs/stash"]);
    assert_eq!(
        repo.git_out(&["reflog", "show", "refs/stash"]),
        format!("{short} refs/stash@{{0}}: On {branch}: second\n")
    );
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);

    // Dropping the last entry removes refs/stash entirely.
    repo.rgit_ok(&["stash", "drop"]);
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
    assert_failure(
        "refs/stash is gone",
        &repo.try_git(&["rev-parse", "--verify", "refs/stash"]),
    );
}

#[test]
fn apply_keeps_entry_and_index_flag_restores_staged_state() {
    let repo = committed_repo();
    repo.write("a.txt", "staged only\n");
    repo.rgit_ok(&["add", "a.txt"]);
    repo.rgit_ok(&["stash", "push", "-m", "staged one"]);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");

    // --index recreates the staged state; the entry is kept.
    repo.rgit_ok(&["stash", "apply", "--index"]);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "M  a.txt");
    assert_eq!(repo.read("a.txt"), "staged only\n");
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    // Plain apply makes the change unstaged, like Git.
    repo.git_ok(&["reset", "--hard", "-q"]);
    repo.rgit_ok(&["stash", "apply"]);
    assert_eq!(repo.git_out(&["status", "--porcelain"]), " M a.txt\n");
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    // Pop finally drops it.
    repo.git_ok(&["reset", "--hard", "-q"]);
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "staged only\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
}

#[test]
fn pop_conflict_keeps_entry_and_preserves_worktree() {
    let repo = committed_repo();
    repo.write("a.txt", "stash version\n");
    repo.rgit_ok(&["stash", "push", "-m", "conflicty"]);

    // A conflicting unstaged change to the same file.
    repo.write("a.txt", "other version\n");
    let out = repo.try_rgit(&["stash", "pop"]);
    assert_failure("conflicting pop", &out);
    assert!(
        stdout(&out).contains("The stash entry is kept in case you need it again."),
        "stdout: {}",
        stdout(&out)
    );
    assert_eq!(repo.read("a.txt"), "other version\n");
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    repo.git_ok(&["reset", "--hard", "-q"]);
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "stash version\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
}

#[test]
fn no_changes_missing_stash_and_unborn_head() {
    let repo = committed_repo();
    assert_eq!(
        repo.rgit_out(&["stash", "push"]),
        "No local changes to save\n"
    );
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
    assert_failure("pop with no stash", &repo.try_rgit(&["stash", "pop"]));
    assert_failure("apply with no stash", &repo.try_rgit(&["stash", "apply"]));
    assert_failure("show with no stash", &repo.try_rgit(&["stash", "show"]));
    assert_failure("drop with no stash", &repo.try_rgit(&["stash", "drop"]));

    // Untracked-only changes do not count.
    repo.write("untracked.txt", "u\n");
    assert_eq!(
        repo.rgit_out(&["stash", "push"]),
        "No local changes to save\n"
    );

    // No initial commit yet.
    let unborn = TestRepo::new();
    unborn.rgit_ok(&["init"]);
    unborn.write("a.txt", "a\n");
    let out = unborn.try_rgit(&["stash", "push"]);
    assert_failure("push on unborn HEAD", &out);
    assert!(
        common::stderr(&out).contains("initial commit"),
        "stderr: {}",
        common::stderr(&out)
    );
}

#[test]
fn deletion_and_new_staged_file_roundtrip() {
    let repo = committed_repo();
    repo.remove("b.txt");
    repo.write("new.txt", "brand new\n");
    repo.rgit_ok(&["add", "new.txt"]);
    repo.write("a.txt", "a modified\n");

    repo.rgit_ok(&["stash", "push", "-m", "delnew"]);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert_eq!(repo.read("b.txt"), "b base\n", "reset restores HEAD files");
    assert!(
        !repo.path_of("new.txt").exists(),
        "staged-new file is stashed away"
    );

    repo.rgit_ok(&["stash", "pop"]);
    assert!(!repo.path_of("b.txt").exists());
    assert_eq!(repo.read("new.txt"), "brand new\n");
    assert_eq!(repo.read("a.txt"), "a modified\n");
    assert_eq!(
        repo.git_out(&["status", "--porcelain"]),
        " M a.txt\n D b.txt\nA  new.txt\n"
    );
}

#[test]
fn keep_index_preserves_staged_state_in_worktree() {
    let repo = committed_repo();
    repo.write("a.txt", "staged k\n");
    repo.rgit_ok(&["add", "a.txt"]);
    repo.write("a.txt", "worktree k\n");

    repo.rgit_ok(&["stash", "push", "--keep-index", "-m", "keepidx"]);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "M  a.txt");
    assert_eq!(repo.read("a.txt"), "staged k\n");
    assert_eq!(repo.git_ok(&["show", "refs/stash:a.txt"]), "worktree k");

    repo.git_ok(&["reset", "--hard", "-q"]);
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "worktree k\n");
    assert_eq!(repo.git_out(&["status", "--porcelain"]), " M a.txt\n");
}

#[test]
fn interop_with_system_git_created_and_consumed_stashes() {
    // A stash created by system git can be listed/shown/popped by rgit.
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "initial"]);
    repo.write("a.txt", "from git stash\n");
    repo.git_ok(&["stash", "push", "-m", "from git"]);

    assert_eq!(
        repo.rgit_out(&["stash", "list"]),
        repo.git_out(&["stash", "list"])
    );
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--name-only"]),
        repo.git_out(&["stash", "show", "--name-only"])
    );
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "from git stash\n");
    assert_eq!(repo.git_out(&["stash", "list"]), "");

    // And system git can apply a stash created by rgit.
    let repo = committed_repo();
    repo.write("a.txt", "from rgit stash\n");
    repo.rgit_ok(&["stash", "push", "-m", "from rgit"]);
    repo.git_ok(&["stash", "apply"]);
    assert_eq!(repo.read("a.txt"), "from rgit stash\n");
    assert_eq!(repo.git_out(&["status", "--porcelain"]), " M a.txt\n");
    repo.rgit_ok(&["stash", "drop"]);
    assert_eq!(repo.git_out(&["stash", "list"]), "");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

/// [`committed_repo`] plus a committed `.gitignore` (HEAD subject
/// "add ignore rules").
fn committed_repo_with_ignore() -> TestRepo {
    let repo = committed_repo();
    repo.write(".gitignore", "ignored.txt\n*.log\nignoredempty/\n");
    repo.rgit_ok(&["add", ".gitignore"]);
    repo.rgit_ok(&["commit", "-m", "add ignore rules"]);
    repo
}

/// Sorted `ls-tree -r --name-only` paths for `rev`.
fn tree_names(repo: &TestRepo, rev: &str) -> Vec<String> {
    let out = repo.git_ok(&["ls-tree", "-r", "--name-only", rev]);
    if out.is_empty() {
        Vec::new()
    } else {
        let mut names: Vec<String> = out.lines().map(str::to_owned).collect();
        names.sort();
        names
    }
}

#[test]
fn push_include_untracked_roundtrip_structure_show_and_pop() {
    let repo = committed_repo_with_ignore();
    let branch = branch(&repo);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);

    repo.write("a.txt", "a worktree\n");
    repo.write("untracked.txt", "u1\n");
    repo.write("sub/nested.txt", "nested\n");
    repo.write_exec("run.sh", "#!/bin/sh\necho hi\n");
    repo.symlink("link.txt", "a.txt");
    repo.write("ignored.txt", "ign\n");
    std::fs::create_dir(repo.path_of("emptyplain")).expect("emptyplain dir");
    std::fs::create_dir(repo.path_of("ignoredempty")).expect("ignoredempty dir");

    let out = repo.rgit_out(&["stash", "push", "-u", "-m", "with untracked"]);
    assert_eq!(
        out,
        format!("Saved working directory and index state On {branch}: with untracked\n")
    );
    assert_eq!(repo.read("a.txt"), "a base\n");
    assert!(repo.path_of("untracked.txt").symlink_metadata().is_err());
    assert!(repo.path_of("sub/nested.txt").symlink_metadata().is_err());
    assert!(
        !repo.path_of("sub").exists(),
        "directory holding only untracked files is pruned"
    );
    assert!(repo.path_of("run.sh").symlink_metadata().is_err());
    assert!(repo.path_of("link.txt").symlink_metadata().is_err());
    assert!(
        !repo.path_of("emptyplain").exists(),
        "plain empty dir cleaned"
    );
    assert_eq!(
        repo.read("ignored.txt"),
        "ign\n",
        "ignored file survives -u"
    );
    assert!(
        repo.path_of("ignoredempty").is_dir(),
        "ignored empty dir survives -u"
    );
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");

    // Object model: W has base/index/untracked parents, U is parentless,
    // and U's message matches Git's byte-for-byte.
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    let parents: Vec<String> = repo
        .git_ok(&["rev-list", "--parents", "-n1", "refs/stash"])
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert_eq!(parents.len(), 4, "stash commit must have three parents");
    assert_eq!(parents[1], head, "first parent is the base commit");
    let u_parents: Vec<String> = repo
        .git_ok(&["rev-list", "--parents", "-n1", "refs/stash^3"])
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert_eq!(u_parents, [parents[3].clone()], "U commit has no parents");
    let u_raw = repo.git_out(&["cat-file", "-p", "refs/stash^3"]);
    assert!(
        u_raw.ends_with(&format!(
            "\n\nuntracked files on {branch}: {sh} add ignore rules\n",
            sh = &head[..7]
        )),
        "unexpected U commit object:\n{u_raw}"
    );
    assert_eq!(
        tree_names(&repo, "refs/stash^3"),
        ["link.txt", "run.sh", "sub/nested.txt", "untracked.txt"]
    );
    let u_tree = repo.git_ok(&["ls-tree", "-r", "refs/stash^3"]);
    assert!(u_tree.contains("100755"), "exec bit kept:\n{u_tree}");
    assert!(u_tree.contains("120000"), "symlink mode kept:\n{u_tree}");
    assert_eq!(
        tree_names(&repo, "refs/stash"),
        [".gitignore", "a.txt", "b.txt"],
        "W tree must not carry untracked files"
    );

    // list/show agree with system git byte-for-byte, including the
    // untracked-aware show modes.
    let expected_list = format!("stash@{{0}}: On {branch}: with untracked\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), expected_list);
    assert_eq!(repo.git_out(&["stash", "list"]), expected_list);
    for args in [
        vec!["stash", "show", "--stat"],
        vec!["stash", "show", "--name-only"],
        vec!["stash", "show", "-u", "--stat"],
        vec!["stash", "show", "-u", "--name-only"],
        vec!["stash", "show", "--include-untracked", "--name-status"],
        vec!["stash", "show", "--only-untracked", "--name-only"],
        vec!["stash", "show", "--only-untracked", "--name-status"],
        vec!["stash", "show", "-u", "-p"],
        vec!["stash", "show", "--only-untracked", "-p"],
    ] {
        assert_eq!(
            repo.rgit_out(&args),
            repo.git_out(&args),
            "show differs from system git: {args:?}"
        );
    }
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--only-untracked", "--name-only"]),
        "link.txt\nrun.sh\nsub/nested.txt\nuntracked.txt\n"
    );
    let only_patch = repo.rgit_out(&["stash", "show", "--only-untracked", "-p"]);
    assert!(
        only_patch.contains("diff --git a/untracked.txt b/untracked.txt"),
        "{only_patch}"
    );
    assert!(
        !only_patch.contains("diff --git a/a.txt b/a.txt"),
        "only-untracked patch must not include tracked changes:\n{only_patch}"
    );

    // stash.showincludeuntracked makes plain `show` include untracked,
    // and --no-include-untracked overrides it back off.
    repo.rgit_ok(&["config", "stash.showincludeuntracked", "true"]);
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--name-only"]),
        "a.txt\nlink.txt\nrun.sh\nsub/nested.txt\nuntracked.txt\n"
    );
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--no-include-untracked", "--name-only"]),
        "a.txt\n"
    );
    repo.rgit_ok(&["config", "stash.showincludeuntracked", "false"]);

    let pop_out = repo.rgit_out(&["stash", "pop"]);
    assert!(
        pop_out.contains(&format!("Dropped refs/stash@{{0}} ({})", parents[0])),
        "{pop_out}"
    );
    assert_eq!(repo.read("a.txt"), "a worktree\n");
    assert_eq!(repo.read("untracked.txt"), "u1\n");
    assert_eq!(repo.read("sub/nested.txt"), "nested\n");
    assert_eq!(repo.read("run.sh"), "#!/bin/sh\necho hi\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(repo.path_of("run.sh"))
            .expect("run.sh stat")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "exec bit restored");
        assert_eq!(
            std::fs::read_link(repo.path_of("link.txt")).expect("link target"),
            std::path::Path::new("a.txt")
        );
    }
    assert_eq!(repo.read("ignored.txt"), "ign\n");
    assert!(repo.path_of("ignoredempty").is_dir());
    assert!(
        !repo.path_of("emptyplain").exists(),
        "empty dirs are not restored"
    );
    assert_eq!(
        repo.git_out(&["status", "--porcelain"]),
        " M a.txt\n?? link.txt\n?? run.sh\n?? sub/\n?? untracked.txt\n"
    );
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
    assert_eq!(repo.git_out(&["stash", "list"]), "");
}

#[test]
fn include_untracked_bare_only_change_and_empty_untracked_commit() {
    // Only an untracked change: bare `stash -u` still stashes.
    let repo = committed_repo();
    let branch = branch(&repo);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);
    repo.write("u.txt", "only u\n");
    let out = repo.rgit_out(&["stash", "-u"]);
    assert_eq!(
        out,
        format!(
            "Saved working directory and index state WIP on {branch}: {sh} initial commit\n",
            sh = &head[..7]
        )
    );
    assert!(repo.path_of("u.txt").symlink_metadata().is_err());
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    let parents: Vec<String> = repo
        .git_ok(&["rev-list", "--parents", "-n1", "refs/stash"])
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert_eq!(parents.len(), 4);
    assert_eq!(tree_names(&repo, "refs/stash^3"), ["u.txt"]);
    assert_eq!(repo.git_ok(&["show", "refs/stash:a.txt"]), "a base");

    // apply restores the untracked file and keeps the entry.
    repo.rgit_ok(&["stash", "apply"]);
    assert_eq!(repo.read("u.txt"), "only u\n");
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    repo.remove("u.txt");
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("u.txt"), "only u\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");

    // Tracked-only changes with `-u` still create an (empty) U commit,
    // exactly like Git.
    let repo = committed_repo();
    repo.write("a.txt", "tracked only\n");
    repo.rgit_ok(&["stash", "push", "-u", "-m", "tracked only"]);
    let parents: Vec<String> = repo
        .git_ok(&["rev-list", "--parents", "-n1", "refs/stash"])
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert_eq!(parents.len(), 4, "empty U parent is still created");
    assert_eq!(tree_names(&repo, "refs/stash^3"), [] as [&str; 0]);
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "tracked only\n");

    // `-u` with only ignored files (or nothing at all) is "no changes".
    let repo = committed_repo_with_ignore();
    repo.write("ignored.txt", "ign\n");
    assert_eq!(
        repo.rgit_out(&["stash", "push", "--include-untracked"]),
        "No local changes to save\n"
    );
    assert_eq!(repo.read("ignored.txt"), "ign\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");

    let repo = committed_repo();
    assert_eq!(
        repo.rgit_out(&["stash", "push", "-u"]),
        "No local changes to save\n"
    );
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
}

#[test]
fn all_includes_ignored_files_include_untracked_does_not() {
    // `-u` contrasts: ignored files are left alone.
    let repo = committed_repo_with_ignore();
    repo.write("a.txt", "a work\n");
    repo.write("untracked.txt", "u\n");
    repo.write("ignored.txt", "ign\n");
    repo.write("x.log", "log\n");
    repo.rgit_ok(&["stash", "push", "-u", "-m", "u only"]);
    assert_eq!(repo.read("ignored.txt"), "ign\n");
    assert_eq!(repo.read("x.log"), "log\n");
    assert_eq!(tree_names(&repo, "refs/stash^3"), ["untracked.txt"]);

    // `--all` takes ignored files too, and pop brings them back.
    let repo = committed_repo_with_ignore();
    repo.write("a.txt", "a work\n");
    repo.write("untracked.txt", "u\n");
    repo.write("ignored.txt", "ign\n");
    repo.write("x.log", "log\n");
    repo.write("igndir/y.log", "y\n");
    repo.rgit_ok(&["stash", "push", "--all", "-m", "all files"]);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    for gone in [
        "untracked.txt",
        "ignored.txt",
        "x.log",
        "igndir/y.log",
        "igndir",
    ] {
        assert!(
            repo.path_of(gone).symlink_metadata().is_err(),
            "{gone} should be stashed away"
        );
    }
    assert_eq!(
        tree_names(&repo, "refs/stash^3"),
        ["igndir/y.log", "ignored.txt", "untracked.txt", "x.log"]
    );
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    assert_eq!(
        repo.rgit_out(&["stash", "show", "--only-untracked", "--name-only"]),
        repo.git_out(&["stash", "show", "--only-untracked", "--name-only"])
    );

    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "a work\n");
    assert_eq!(repo.read("untracked.txt"), "u\n");
    assert_eq!(repo.read("ignored.txt"), "ign\n");
    assert_eq!(repo.read("x.log"), "log\n");
    assert_eq!(repo.read("igndir/y.log"), "y\n");
    assert_eq!(
        repo.git_out(&["status", "--porcelain", "--ignored"]),
        " M a.txt\n?? untracked.txt\n!! igndir/\n!! ignored.txt\n!! x.log\n"
    );

    // Last option wins: `-a -u` behaves like plain `-u`.
    let repo = committed_repo_with_ignore();
    repo.write("untracked.txt", "u\n");
    repo.write("ignored.txt", "ign\n");
    repo.rgit_ok(&["stash", "push", "-a", "-u", "-m", "combo"]);
    assert_eq!(repo.read("ignored.txt"), "ign\n");
    assert!(repo.path_of("untracked.txt").symlink_metadata().is_err());
    assert_eq!(tree_names(&repo, "refs/stash^3"), ["untracked.txt"]);
}

#[test]
fn untracked_restore_conflict_refuses_without_mutation() {
    let repo = committed_repo();
    repo.write("a.txt", "stash version\n");
    repo.write("u.txt", "stash u\n");
    repo.rgit_ok(&["stash", "push", "-u", "-m", "both"]);

    // A different untracked file in the way: apply and pop both refuse
    // before touching anything (the tracked change is not applied either).
    repo.write("u.txt", "conflicting u\n");
    let out = repo.try_rgit(&["stash", "apply"]);
    assert_failure("apply over untracked conflict", &out);
    assert!(
        stderr(&out).contains("could not restore untracked files from stash"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("u.txt"), "stderr: {}", stderr(&out));
    assert_eq!(repo.read("a.txt"), "a base\n", "tracked change not applied");
    assert_eq!(repo.read("u.txt"), "conflicting u\n");
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    let out = repo.try_rgit(&["stash", "pop"]);
    assert_failure("pop over untracked conflict", &out);
    assert!(
        stdout(&out).contains("The stash entry is kept in case you need it again."),
        "stdout: {}",
        stdout(&out)
    );
    assert_eq!(repo.read("a.txt"), "a base\n");
    assert_eq!(repo.read("u.txt"), "conflicting u\n");
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    // Identical content at the path is not a conflict.
    repo.write("u.txt", "stash u\n");
    repo.rgit_ok(&["stash", "apply"]);
    assert_eq!(repo.read("a.txt"), "stash version\n");
    assert_eq!(repo.read("u.txt"), "stash u\n");
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    // A tracked conflict also refuses the whole pop: the untracked file
    // is not restored either.
    repo.git_ok(&["reset", "--hard", "-q"]);
    repo.remove("u.txt");
    repo.write("a.txt", "other version\n");
    let out = repo.try_rgit(&["stash", "pop"]);
    assert_failure("pop with tracked conflict", &out);
    assert_eq!(repo.read("a.txt"), "other version\n");
    assert!(
        repo.path_of("u.txt").symlink_metadata().is_err(),
        "untracked file must not be restored on a refused pop"
    );
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);

    repo.git_ok(&["reset", "--hard", "-q"]);
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "stash version\n");
    assert_eq!(repo.read("u.txt"), "stash u\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
}

#[test]
fn keep_index_with_include_untracked() {
    let repo = committed_repo();
    repo.write("a.txt", "staged k\n");
    repo.rgit_ok(&["add", "a.txt"]);
    repo.write("a.txt", "worktree k\n");
    repo.write("u.txt", "u\n");

    repo.rgit_ok(&["stash", "push", "--keep-index", "-u", "-m", "keepu"]);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "M  a.txt");
    assert_eq!(repo.read("a.txt"), "staged k\n");
    assert!(repo.path_of("u.txt").symlink_metadata().is_err());

    repo.git_ok(&["reset", "--hard", "-q"]);
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "worktree k\n");
    assert_eq!(repo.read("u.txt"), "u\n");
    assert_eq!(
        repo.git_out(&["status", "--porcelain"]),
        " M a.txt\n?? u.txt\n"
    );
}

#[test]
fn drop_and_list_with_untracked_entries() {
    let repo = committed_repo();
    let branch = branch(&repo);

    repo.write("u1.txt", "one\n");
    repo.rgit_ok(&["stash", "push", "-u", "-m", "first"]);
    repo.write("u2.txt", "two\n");
    repo.rgit_ok(&["stash", "push", "-u", "-m", "second"]);

    let expected = format!("stash@{{0}}: On {branch}: second\nstash@{{1}}: On {branch}: first\n");
    assert_eq!(repo.rgit_out(&["stash", "list"]), expected);
    assert_eq!(repo.git_out(&["stash", "list"]), expected);
    assert_eq!(tree_names(&repo, "refs/stash@{0}^3"), ["u2.txt"]);
    assert_eq!(tree_names(&repo, "refs/stash@{1}^3"), ["u1.txt"]);

    let oldest_w = repo.git_ok(&["rev-parse", "refs/stash@{1}"]);
    let dropped = repo.rgit_out(&["stash", "drop", "stash@{1}"]);
    assert_eq!(dropped, format!("Dropped stash@{{1}} ({oldest_w})\n"));
    assert_eq!(
        repo.rgit_out(&["stash", "list"]),
        format!("stash@{{0}}: On {branch}: second\n")
    );
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);

    // Popping the survivor restores only its untracked file; the dropped
    // entry's file stays gone.
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("u2.txt"), "two\n");
    assert!(repo.path_of("u1.txt").symlink_metadata().is_err());
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");

    // clear removes an untracked-carrying entry too.
    repo.write("u3.txt", "three\n");
    repo.rgit_ok(&["stash", "push", "-u", "-m", "third"]);
    assert_eq!(repo.rgit_ok(&["stash", "list"]).lines().count(), 1);
    repo.rgit_ok(&["stash", "clear"]);
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
    assert_eq!(repo.git_out(&["stash", "list"]), "");
    assert!(repo.path_of("u3.txt").symlink_metadata().is_err());
}

#[test]
fn interop_untracked_stashes_with_system_git() {
    // System git creates a `-u` stash; rgit lists, shows, and pops it.
    let repo = TestRepo::new();
    repo.git_ok(&["init"]);
    repo.write("a.txt", "base\n");
    repo.write(".gitignore", "ignored.txt\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "initial"]);
    repo.write("a.txt", "from git stash\n");
    repo.write("u.txt", "git u\n");
    repo.write("ignored.txt", "ign\n");
    repo.git_ok(&["stash", "push", "-u", "-m", "from git u"]);

    assert_eq!(
        repo.rgit_out(&["stash", "list"]),
        repo.git_out(&["stash", "list"])
    );
    for args in [
        vec!["stash", "show", "-u", "--name-only"],
        vec!["stash", "show", "--only-untracked", "--name-only"],
        vec!["stash", "show", "-u", "-p"],
    ] {
        assert_eq!(
            repo.rgit_out(&args),
            repo.git_out(&args),
            "show differs from system git: {args:?}"
        );
    }
    assert_eq!(tree_names(&repo, "refs/stash^3"), ["u.txt"]);

    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "from git stash\n");
    assert_eq!(repo.read("u.txt"), "git u\n");
    assert_eq!(repo.read("ignored.txt"), "ign\n");
    assert_eq!(repo.git_out(&["stash", "list"]), "");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);

    // rgit creates an `--all` stash; system git pops it.
    let repo = committed_repo_with_ignore();
    repo.write("a.txt", "from rgit stash\n");
    repo.write("u.txt", "rgit u\n");
    repo.write("ignored.txt", "ign\n");
    repo.write("x.log", "log\n");
    repo.rgit_ok(&["stash", "push", "-a", "-m", "from rgit all"]);
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    assert_eq!(
        tree_names(&repo, "refs/stash^3"),
        ["ignored.txt", "u.txt", "x.log"]
    );

    repo.git_ok(&["stash", "pop"]);
    assert_eq!(repo.read("a.txt"), "from rgit stash\n");
    assert_eq!(repo.read("u.txt"), "rgit u\n");
    assert_eq!(repo.read("ignored.txt"), "ign\n");
    assert_eq!(repo.read("x.log"), "log\n");
    assert_eq!(repo.git_out(&["stash", "list"]), "");
    assert_eq!(repo.rgit_out(&["stash", "list"]), "");
}

#[test]
fn nested_repository_is_left_alone_by_include_untracked_and_all() {
    let repo = committed_repo();
    // Fixture only: create a real nested repository with system git.
    std::fs::create_dir(repo.path_of("nested")).expect("nested dir");
    let out = repo.try_git_in(repo.path_of("nested").as_path(), &["init"]);
    common::assert_success("nested init", &out);
    repo.write("nested/f.txt", "nested file\n");
    repo.write("top.txt", "top\n");

    repo.rgit_ok(&["stash", "push", "-u", "-m", "with nested"]);
    assert_eq!(repo.read("nested/f.txt"), "nested file\n");
    assert!(repo.path_of("top.txt").symlink_metadata().is_err());
    assert_eq!(tree_names(&repo, "refs/stash^3"), ["top.txt"]);
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);

    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("top.txt"), "top\n");
    assert_eq!(repo.read("nested/f.txt"), "nested file\n");

    // `--all` likewise leaves the nested repository alone.
    repo.remove("top.txt");
    repo.write("top.txt", "top again\n");
    repo.rgit_ok(&["stash", "push", "-a", "-m", "all with nested"]);
    assert_eq!(repo.read("nested/f.txt"), "nested file\n");
    assert!(repo.path_of("top.txt").symlink_metadata().is_err());
    assert_eq!(tree_names(&repo, "refs/stash^3"), ["top.txt"]);
    repo.rgit_ok(&["stash", "pop"]);
    assert_eq!(repo.read("nested/f.txt"), "nested file\n");
}

#[test]
fn unsupported_push_forms_refuse_without_mutating() {
    let repo = committed_repo();
    repo.write("a.txt", "changed\n");
    for args in [
        vec!["stash", "push", "--patch"],
        vec!["stash", "push", "--staged"],
        vec!["stash", "push", "--", "a.txt"],
    ] {
        assert_failure(&format!("unsupported form {args:?}"), &repo.try_rgit(&args));
        assert_eq!(repo.read("a.txt"), "changed\n");
        assert_eq!(repo.rgit_out(&["stash", "list"]), "");
    }
}
