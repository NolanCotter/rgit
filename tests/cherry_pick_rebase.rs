//! Integration tests for `rgit cherry-pick` and `rgit rebase`.
//!
//! System git builds every fixture and verifies every repository rgit
//! wrote (status, index stages, reflogs, logs, `fsck`). Where the fixture
//! is deterministic, a paired system-git repository performs the same
//! operation with git itself and the observable results must match
//! byte-for-byte, including the resulting commit ids.

mod common;

use common::{AUTHOR_NAME, Pair, TestRepo, assert_failure, assert_same};

fn conflict_fixture(repo: &TestRepo) {
    repo.write("f.txt", "one\ntwo\nthree\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("f.txt", "one\nfeature\nthree\n");
    repo.git_ok(&["commit", "-qam", "feat subj"]);
    repo.git_ok(&["checkout", "-q", "-"]);
    repo.write("f.txt", "one\nmain\nthree\n");
    repo.git_ok(&["commit", "-qam", "main"]);
}

fn clean_pick_fixture(repo: &TestRepo) {
    repo.write("f.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("feat.txt", "feat\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&[
        "commit",
        "--author=Other Author <other@example.com>",
        "--date=2006-05-08T10:20:30+0200",
        "-m",
        "feat subject",
        "-m",
        "body line",
    ]);
    repo.git_ok(&["checkout", "-q", "-"]);
    repo.write("main.txt", "main\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "main"]);
}

fn linear_rebase_fixture(repo: &TestRepo, main: &str) {
    repo.write("f.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feat one"]);
    repo.write("b.txt", "b\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feat two"]);
    repo.git_ok(&["checkout", "-q", main]);
    repo.write("main.txt", "main\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "main"]);
    repo.git_ok(&["checkout", "-q", "feature"]);
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// The initial branch chosen by `init` in this environment (its name is
/// not assumed anywhere in these tests).
fn initial_branch(repo: &TestRepo) -> String {
    repo.git_ok(&["symbolic-ref", "--short", "HEAD"])
}

#[test]
fn cherry_pick_clean_matches_git_and_preserves_author() {
    let pair = Pair::new();
    pair.both(clean_pick_fixture);

    let git_out = pair.git.git_out(&["cherry-pick", "feature"]);
    let rgit_out = pair.rgit.rgit_out(&["cherry-pick", "feature"]);
    assert_same("cherry-pick stdout", &git_out, &rgit_out);

    pair.assert_parity("cherry-pick HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity(
        "cherry-pick parents",
        &["rev-list", "--parents", "-n1", "HEAD"],
    );
    pair.assert_parity("cherry-pick status", &["status", "--porcelain"]);
    pair.assert_parity("cherry-pick tree", &["ls-tree", "-r", "HEAD"]);
    pair.assert_parity("cherry-pick reflog", &["reflog", "--format=%gs"]);
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);

    // The picked commit keeps the original author (name, email, date) and
    // message, but takes the current committer.
    let repo = &pair.rgit;
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%an", "HEAD"]),
        "Other Author"
    );
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%ae", "HEAD"]),
        "other@example.com"
    );
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%ad", "HEAD"]),
        repo.git_ok(&["log", "-1", "--format=%ad", "feature"])
    );
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%cn", "HEAD"]),
        AUTHOR_NAME
    );
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%B", "HEAD"]),
        "feat subject\n\nbody line"
    );
}

#[test]
fn cherry_pick_conflict_state_matches_git_and_abort_restores() {
    let pair = Pair::new();
    pair.both(conflict_fixture);

    assert_failure(
        "git conflict cherry-pick",
        &pair.git.try_git(&["cherry-pick", "feature"]),
    );
    assert_failure(
        "rgit conflict cherry-pick",
        &pair.rgit.try_rgit(&["cherry-pick", "feature"]),
    );
    pair.assert_parity("conflict index stages", &["ls-files", "-s"]);
    pair.assert_parity("conflict status", &["status", "--porcelain"]);
    assert_same(
        "conflict marker contents",
        &pair.git.read("f.txt"),
        &pair.rgit.read("f.txt"),
    );
    assert_same(
        "CHERRY_PICK_HEAD",
        &pair.git.read(".git/CHERRY_PICK_HEAD"),
        &pair.rgit.read(".git/CHERRY_PICK_HEAD"),
    );
    assert_same(
        "MERGE_MSG",
        &pair.git.read(".git/MERGE_MSG"),
        &pair.rgit.read(".git/MERGE_MSG"),
    );
    assert!(pair.rgit.read(".git/MERGE_MSG").contains("# Conflicts:"));

    let pair = Pair::new();
    pair.both(conflict_fixture);
    assert_failure(
        "git conflict cherry-pick abort setup",
        &pair.git.try_git(&["cherry-pick", "feature"]),
    );
    assert_failure(
        "rgit conflict cherry-pick abort setup",
        &pair.rgit.try_rgit(&["cherry-pick", "feature"]),
    );
    let git_out = pair.git.git_out(&["cherry-pick", "--abort"]);
    let rgit_out = pair.rgit.rgit_out(&["cherry-pick", "--abort"]);
    assert_same("cherry-pick abort stdout", &git_out, &rgit_out);
    pair.assert_parity("abort status", &["status", "--porcelain"]);
    assert_same(
        "abort file",
        &pair.git.read("f.txt"),
        &pair.rgit.read("f.txt"),
    );
    assert!(!pair.rgit.path_of(".git/CHERRY_PICK_HEAD").exists());
    assert!(!pair.rgit.path_of(".git/MERGE_MSG").exists());
}

#[test]
fn cherry_pick_resolve_and_continue_with_rgit() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    conflict_fixture(&repo);
    // Give the feature commit a distinct author; --continue must keep it.
    let main_tip = repo.git_ok(&["rev-parse", "HEAD"]);

    assert_failure(
        "rgit conflict cherry-pick",
        &repo.try_rgit(&["cherry-pick", "feature"]),
    );
    assert!(repo.path_of(".git/CHERRY_PICK_HEAD").exists());

    repo.write("f.txt", "one\nresolved\nthree\n");
    repo.rgit_ok(&["add", "f.txt"]);
    let out = repo.rgit_out(&["cherry-pick", "--continue"]);
    assert!(out.contains("feat subj"), "continue output: {out}");

    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%s", "HEAD"]),
        "feat subj"
    );
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%cn", "HEAD"]),
        AUTHOR_NAME
    );
    let parents = repo.git_ok(&["rev-list", "--parents", "-n1", "HEAD"]);
    assert_eq!(parents.split_whitespace().nth(1), Some(main_tip.as_str()));
    assert_eq!(
        first_line(&repo.git_ok(&["reflog", "--format=%gs"])),
        "commit (cherry-pick): feat subj"
    );
    assert_eq!(repo.read("f.txt"), "one\nresolved\nthree\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert!(!repo.path_of(".git/CHERRY_PICK_HEAD").exists());
    assert!(!repo.path_of(".git/MERGE_MSG").exists());
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn cherry_pick_already_applied_stops_then_skip_clears() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    repo.write("f.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("x.txt", "x\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "add x"]);
    repo.git_ok(&["checkout", "-q", &main]);
    repo.git_ok(&["cherry-pick", "feature"]);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);

    assert_failure(
        "rgit cherry-pick already applied",
        &repo.try_rgit(&["cherry-pick", "feature"]),
    );
    assert!(repo.path_of(".git/CHERRY_PICK_HEAD").exists());
    assert_eq!(repo.git_ok(&["rev-parse", "HEAD"]), head);

    repo.rgit_ok(&["cherry-pick", "--skip"]);
    assert!(!repo.path_of(".git/CHERRY_PICK_HEAD").exists());
    assert_eq!(repo.git_ok(&["rev-parse", "HEAD"]), head);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
}

#[test]
fn cherry_pick_root_commit_uses_empty_base() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("f.txt", "root\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "rootc"]);
    let root = repo.git_ok(&["rev-parse", "HEAD"]);
    repo.git_ok(&["checkout", "-q", "--orphan", "other"]);
    repo.git_ok(&["rm", "-rfq", "."]);
    repo.write("h.txt", "h\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "other root"]);

    repo.rgit_ok(&["cherry-pick", &root]);
    assert_eq!(repo.git_ok(&["log", "-1", "--format=%s", "HEAD"]), "rootc");
    let tree = repo.git_ok(&["ls-tree", "--name-only", "HEAD"]);
    assert!(
        tree.contains("f.txt") && tree.contains("h.txt"),
        "tree: {tree}"
    );
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
}

#[test]
fn cherry_pick_staged_changes_are_refused() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    clean_pick_fixture(&repo);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);

    repo.write("main.txt", "staged change\n");
    repo.rgit_ok(&["add", "main.txt"]);
    assert_failure(
        "rgit cherry-pick with staged changes",
        &repo.try_rgit(&["cherry-pick", "feature"]),
    );
    assert_eq!(repo.git_ok(&["rev-parse", "HEAD"]), head);
    assert!(!repo.path_of(".git/CHERRY_PICK_HEAD").exists());
    assert!(repo.git_ok(&["status", "--porcelain"]).starts_with("M "));
}

#[test]
fn rebase_linear_matches_git() {
    let pair = Pair::new();
    let main = initial_branch(&pair.git);
    pair.both(|repo| linear_rebase_fixture(repo, &main));

    let git_out = pair.git.git_out(&["rebase", &main]);
    let rgit_out = pair.rgit.rgit_out(&["rebase", &main]);
    assert_same("rebase stdout", &git_out, &rgit_out);

    pair.assert_parity("rebase HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("rebase subjects", &["log", "--format=%s"]);
    pair.assert_parity("rebase tree", &["ls-tree", "-r", "HEAD"]);
    pair.assert_parity("rebase status", &["status", "--porcelain"]);
    pair.assert_parity(
        "rebase HEAD reflog",
        &["reflog", "show", "HEAD", "--format=%gs"],
    );
    pair.assert_parity(
        "rebase branch reflog",
        &["reflog", "show", "feature", "--format=%gs"],
    );
    pair.rgit.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn rebase_without_operand_uses_configured_upstream() {
    let pair = Pair::new();
    let main = pair.git.git_ok(&["symbolic-ref", "--short", "HEAD"]);
    pair.both(|repo| {
        linear_rebase_fixture(repo, &main);
        repo.git_ok(&["config", "branch.feature.remote", "."]);
        let merge = format!("refs/heads/{main}");
        repo.git_ok(&["config", "branch.feature.merge", &merge]);
    });

    let git_out = pair.git.git_out(&["rebase"]);
    let rgit_out = pair.rgit.rgit_out(&["rebase"]);
    assert_same("rebase inferred-upstream stdout", &git_out, &rgit_out);
    pair.assert_parity("rebase inferred-upstream HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("rebase inferred-upstream subjects", &["log", "--format=%s"]);
    pair.assert_parity("rebase inferred-upstream tree", &["ls-tree", "-r", "HEAD"]);
    pair.assert_parity("rebase inferred-upstream status", &["status", "--porcelain"]);
}

#[test]
fn rebase_onto_without_operand_uses_configured_upstream_as_fork_point() {
    let pair = Pair::new();
    let main = pair.git.git_ok(&["symbolic-ref", "--short", "HEAD"]);
    pair.both(|repo| {
        linear_rebase_fixture(repo, &main);
        repo.git_ok(&["checkout", "-q", "-b", "onto", &main]);
        repo.write("onto.txt", "onto
");
        repo.git_ok(&["add", "onto.txt"]);
        repo.git_ok(&["commit", "-m", "onto"]);
        repo.git_ok(&["checkout", "-q", "feature"]);
        repo.git_ok(&["config", "branch.feature.remote", "."]);
        let merge = format!("refs/heads/{main}");
        repo.git_ok(&["config", "branch.feature.merge", &merge]);
    });

    let git_out = pair.git.git_out(&["rebase", "--onto", "onto"]);
    let rgit_out = pair.rgit.rgit_out(&["rebase", "--onto", "onto"]);
    assert_same("rebase inferred --onto stdout", &git_out, &rgit_out);
    pair.assert_parity("rebase inferred --onto HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("rebase inferred --onto subjects", &["log", "--format=%s"]);
    pair.assert_parity("rebase inferred --onto tree", &["ls-tree", "-r", "HEAD"]);
    pair.assert_parity("rebase inferred --onto status", &["status", "--porcelain"]);
}

#[test]
fn rebase_fast_forwards_to_upstream() {
    let pair = Pair::new();
    let main = initial_branch(&pair.git);
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["checkout", "-q", "-b", "feature"]);
        repo.git_ok(&["checkout", "-q", &main]);
        repo.write("m.txt", "m\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "main1"]);
        repo.git_ok(&["checkout", "-q", "feature"]);
    });

    let git_out = pair.git.git_out(&["rebase", &main]);
    let rgit_out = pair.rgit.rgit_out(&["rebase", &main]);
    assert_same("rebase ff stdout", &git_out, &rgit_out);
    pair.assert_parity("rebase ff HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity(
        "rebase ff HEAD reflog",
        &["reflog", "show", "HEAD", "--format=%gs"],
    );
    pair.assert_parity(
        "rebase ff branch reflog",
        &["reflog", "show", "feature", "--format=%gs"],
    );
    pair.assert_parity("rebase ff status", &["status", "--porcelain"]);
}

#[test]
fn rebase_up_to_date_is_noop() {
    let pair = Pair::new();
    let main = initial_branch(&pair.git);
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["checkout", "-q", "-b", "feature"]);
        repo.write("x.txt", "x\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "feat"]);
    });

    let git_out = pair.git.git_out(&["rebase", &main]);
    let rgit_out = pair.rgit.rgit_out(&["rebase", &main]);
    assert_same("rebase up-to-date stdout", &git_out, &rgit_out);
    assert!(rgit_out.contains("is up to date."), "stdout: {rgit_out}");
    pair.assert_parity("rebase up-to-date HEAD", &["rev-parse", "HEAD"]);
}

#[test]
fn rebase_skips_patch_already_contained_upstream() {
    let pair = Pair::new();
    let main = initial_branch(&pair.git);
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["checkout", "-q", "-b", "feature"]);
        repo.write("x.txt", "x\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "feat1"]);
        repo.git_ok(&["checkout", "-q", &main]);
        repo.git_ok(&["cherry-pick", "feature"]);
        repo.write("m.txt", "m\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "main2"]);
        repo.git_ok(&["checkout", "-q", "feature"]);
    });

    let git_out = pair.git.git_out(&["rebase", &main]);
    let rgit_out = pair.rgit.rgit_out(&["rebase", &main]);
    assert_same("rebase contained stdout", &git_out, &rgit_out);
    pair.assert_parity("rebase contained HEAD", &["rev-parse", "HEAD"]);
    pair.assert_parity("rebase contained subjects", &["log", "--format=%s"]);
    pair.assert_parity(
        "rebase contained HEAD reflog",
        &["reflog", "show", "HEAD", "--format=%gs"],
    );
    pair.assert_parity("rebase contained status", &["status", "--porcelain"]);
}

#[test]
fn rebase_conflict_abort_with_rgit_restores_branch() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    conflict_fixture(&repo);
    repo.git_ok(&["checkout", "-q", "feature"]);
    let feature_tip = repo.git_ok(&["rev-parse", "HEAD"]);
    let main_tip = repo.git_ok(&["rev-parse", &main]);

    assert_failure("rgit conflict rebase", &repo.try_rgit(&["rebase", &main]));
    assert!(repo.path_of(".git/rebase-merge").is_dir());
    assert_failure(
        "HEAD is detached during rebase",
        &repo.try_git(&["symbolic-ref", "-q", "HEAD"]),
    );
    assert_eq!(repo.git_ok(&["rev-parse", "HEAD"]), main_tip);
    assert!(repo.git_ok(&["status", "--porcelain"]).starts_with("UU"));

    repo.rgit_ok(&["rebase", "--abort"]);
    assert_eq!(repo.git_ok(&["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(repo.git_ok(&["rev-parse", "HEAD"]), feature_tip);
    assert_eq!(repo.read("f.txt"), "one\nfeature\nthree\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert!(!repo.path_of(".git/rebase-merge").exists());
}

#[test]
fn rebase_conflict_resolve_and_continue_with_rgit() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    conflict_fixture(&repo);
    repo.git_ok(&["checkout", "-q", "feature"]);

    assert_failure("rgit conflict rebase", &repo.try_rgit(&["rebase", &main]));

    repo.write("f.txt", "one\nresolved\nthree\n");
    repo.rgit_ok(&["add", "f.txt"]);
    repo.rgit_ok(&["rebase", "--continue"]);

    assert_eq!(repo.git_ok(&["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(
        repo.git_ok(&["log", "--format=%s"]),
        "feat subj\nmain\nbase"
    );
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%cn", "HEAD"]),
        AUTHOR_NAME
    );
    let reflog = repo.git_ok(&["reflog", "--format=%gs"]);
    assert_eq!(
        first_line(&reflog),
        "rebase (finish): returning to refs/heads/feature"
    );
    assert_eq!(reflog.lines().nth(1), Some("rebase (continue): feat subj"));
    assert_eq!(repo.read("f.txt"), "one\nresolved\nthree\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert!(!repo.path_of(".git/rebase-merge").exists());
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn rebase_conflict_state_interoperates_with_git() {
    // rgit stops on a conflict; system git can abort the rebase.
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    conflict_fixture(&repo);
    repo.git_ok(&["checkout", "-q", "feature"]);
    assert_failure("rgit conflict rebase", &repo.try_rgit(&["rebase", &main]));
    repo.git_ok(&["rebase", "--abort"]);
    assert_eq!(repo.git_ok(&["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(repo.read("f.txt"), "one\nfeature\nthree\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");

    // System git stops on a conflict; rgit can continue the rebase.
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    conflict_fixture(&repo);
    repo.git_ok(&["checkout", "-q", "feature"]);
    assert_failure("git conflict rebase", &repo.try_git(&["rebase", &main]));
    repo.write("f.txt", "one\nresolved\nthree\n");
    repo.git_ok(&["add", "f.txt"]);
    repo.rgit_ok(&["rebase", "--continue"]);
    assert_eq!(repo.git_ok(&["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(
        repo.git_ok(&["log", "--format=%s"]),
        "feat subj\nmain\nbase"
    );
    assert_eq!(repo.read("f.txt"), "one\nresolved\nthree\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert!(!repo.path_of(".git/rebase-merge").exists());
}

#[test]
fn rebase_dirty_tree_is_refused() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    linear_rebase_fixture(&repo, &main);
    let head = repo.git_ok(&["rev-parse", "HEAD"]);

    repo.write("f.txt", "dirty\n");
    let out = repo.try_rgit(&["rebase", &main]);
    assert_failure("rgit rebase with unstaged changes", &out);
    assert!(
        common::stderr(&out).contains("cannot rebase"),
        "stderr: {}",
        common::stderr(&out)
    );
    assert_eq!(repo.git_ok(&["rev-parse", "HEAD"]), head);
    assert!(!repo.path_of(".git/rebase-merge").exists());
}

#[test]
fn cherry_pick_merge_commit_requires_mainline_and_uses_it() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("f.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "side"]);
    repo.write("s.txt", "side\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "side"]);
    repo.git_ok(&["checkout", "-q", "-"]);
    repo.write("m.txt", "main\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "main"]);
    repo.git_ok(&["merge", "-q", "--no-ff", "side"]);
    let merge_id = repo.git_ok(&["rev-parse", "HEAD"]);
    let merge_subject = repo.git_ok(&["log", "-1", "--format=%s", "HEAD"]);

    assert_failure(
        "cherry-pick merge commit without -m",
        &repo.try_rgit(&["cherry-pick", "HEAD"]),
    );

    // Replay the merge's first-parent diff onto the pre-merge main tip.
    repo.git_ok(&["checkout", "-q", "-b", "target", "HEAD^1"]);
    repo.rgit_ok(&["cherry-pick", "-m", "1", &merge_id]);
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%s", "HEAD"]),
        merge_subject
    );
    assert_eq!(repo.read("s.txt"), "side\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn cherry_pick_on_detached_head_moves_head_only() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    clean_pick_fixture(&repo);
    let feature_tip = repo.git_ok(&["rev-parse", "feature"]);
    let main = initial_branch(&repo);
    let main_tip = repo.git_ok(&["rev-parse", &main]);

    repo.git_ok(&["checkout", "-q", "--detach", "HEAD"]);
    repo.rgit_ok(&["cherry-pick", "feature"]);
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%s", "HEAD"]),
        "feat subject"
    );
    assert_failure(
        "HEAD stays detached",
        &repo.try_git(&["symbolic-ref", "-q", "HEAD"]),
    );
    assert_eq!(repo.git_ok(&["rev-parse", "feature"]), feature_tip);
    assert_eq!(repo.git_ok(&["rev-parse", &main]), main_tip);
}

#[test]
fn rebase_branch_operand_rebases_that_branch() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    repo.write("f.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("feat.txt", "feat\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feat"]);
    repo.git_ok(&["checkout", "-q", &main]);
    repo.write("main.txt", "main\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "main"]);

    // HEAD is on the initial branch; the operand names the branch to rebase.
    repo.rgit_ok(&["rebase", &main, "feature"]);
    assert_eq!(repo.git_ok(&["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(repo.git_ok(&["log", "--format=%s"]), "feat\nmain\nbase");
    assert_eq!(repo.read("feat.txt"), "feat\n");
    assert_eq!(repo.read("main.txt"), "main\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
}

#[test]
fn rebase_conflict_on_second_pick_continue_finishes() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    repo.write("f.txt", "one\ntwo\nthree\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("a.txt", "a\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feat one"]);
    repo.write("f.txt", "one\nfeature\nthree\n");
    repo.git_ok(&["commit", "-qam", "feat two"]);
    repo.git_ok(&["checkout", "-q", &main]);
    repo.write("f.txt", "one\nmain\nthree\n");
    repo.git_ok(&["commit", "-qam", "main"]);
    repo.git_ok(&["checkout", "-q", "feature"]);

    assert_failure(
        "rgit rebase conflicts on second pick",
        &repo.try_rgit(&["rebase", &main]),
    );
    // The first pick already landed on the detached HEAD.
    assert_eq!(
        repo.git_ok(&["log", "-1", "--format=%s", "HEAD"]),
        "feat one"
    );
    assert_eq!(repo.read("a.txt"), "a\n");

    repo.write("f.txt", "one\nresolved\nthree\n");
    repo.rgit_ok(&["add", "f.txt"]);
    repo.rgit_ok(&["rebase", "--continue"]);
    assert_eq!(repo.git_ok(&["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(
        repo.git_ok(&["log", "--format=%s"]),
        "feat two\nfeat one\nmain\nbase"
    );
    assert_eq!(repo.read("f.txt"), "one\nresolved\nthree\n");
    assert_eq!(repo.read("a.txt"), "a\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert!(!repo.path_of(".git/rebase-merge").exists());
}

#[test]
fn rebase_skip_drops_conflicted_pick_and_continues() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    repo.write("f.txt", "one\ntwo\nthree\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("f.txt", "one\nfeature\nthree\n");
    repo.git_ok(&["commit", "-qam", "feat conflict"]);
    repo.write("b.txt", "b\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feat two"]);
    repo.git_ok(&["checkout", "-q", &main]);
    repo.write("f.txt", "one\nmain\nthree\n");
    repo.git_ok(&["commit", "-qam", "main"]);
    repo.git_ok(&["checkout", "-q", "feature"]);

    assert_failure(
        "rgit rebase conflicts on first pick",
        &repo.try_rgit(&["rebase", &main]),
    );
    repo.rgit_ok(&["rebase", "--skip"]);
    assert_eq!(repo.git_ok(&["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(repo.git_ok(&["log", "--format=%s"]), "feat two\nmain\nbase");
    assert_eq!(repo.read("f.txt"), "one\nmain\nthree\n");
    assert_eq!(repo.read("b.txt"), "b\n");
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert!(!repo.path_of(".git/rebase-merge").exists());
}

#[test]
fn rebase_onto_replays_onto_new_base() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    let main = initial_branch(&repo);
    repo.write("f.txt", "base\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "base"]);
    repo.git_ok(&["checkout", "-q", "-b", "feature"]);
    repo.write("feat.txt", "feat\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feat"]);
    repo.git_ok(&["checkout", "-q", &main]);
    repo.write("main-only.txt", "main only\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "main only"]);
    repo.git_ok(&["checkout", "-q", "-b", "newbase", "HEAD^"]);
    repo.write("newbase.txt", "newbase\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "newbase only"]);
    repo.git_ok(&["checkout", "-q", "feature"]);

    repo.rgit_ok(&["rebase", "--onto", "newbase", &main]);
    assert_eq!(
        repo.git_ok(&["log", "--format=%s"]),
        "feat\nnewbase only\nbase"
    );
    assert_eq!(repo.read("newbase.txt"), "newbase\n");
    assert!(!repo.path_of("main-only.txt").exists());
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
}
