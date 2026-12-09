//! Integration tests for `rgit log` output modes, starting revisions,
//! revision ranges, and pathspec filtering.

mod common;

use common::{Pair, TestRepo, assert_same, assert_success, rgit_bin, run, stdout};

fn refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// Compare byte-exact stdout of system git and rgit for one log command.
fn assert_log_same(pair: &Pair, args: &[&str]) {
    let git = pair.git.git_out(args);
    let rgit = pair.rgit.rgit_out(args);
    assert_same(&format!("rgit {}", args.join(" ")), &git, &rgit);
}

/// Linear four-commit history touching `a.txt` and `dir/` in a known
/// pattern, applied identically to both repositories of a pair.
fn build_linear(repo: &TestRepo) {
    repo.write("a.txt", "one\n");
    repo.write("dir/b.txt", "one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "c1 add a and b"]);
    repo.write("a.txt", "two\n");
    repo.git_ok(&["commit", "-qam", "c2 change a"]);
    repo.write("dir/b.txt", "two\n");
    repo.git_ok(&["commit", "-qam", "c3 change b"]);
    repo.write("a.txt", "three\n");
    repo.write("dir/c.txt", "one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "c4 change a and add c"]);
}

#[test]
fn log_oneline_and_start_revision_match_git() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "one\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "first subject"]);
        repo.write("f.txt", "two\n");
        repo.git_ok(&["commit", "-qam", "second subject"]);
        repo.write("f.txt", "three\n");
        repo.git_ok(&["commit", "-qam", "third subject"]);
    });

    for args in [
        &["log", "--oneline"][..],
        &["log", "--oneline", "-n", "2"][..],
        &["log", "--oneline", "HEAD~1"][..],
        &["log", "HEAD~1"][..],
    ] {
        let git = pair.git.git_out(args);
        let rgit = pair.rgit.rgit_out(args);
        assert_same(&args.join(" "), &git, &rgit);
    }
}

#[test]
fn log_two_dot_ranges_match_git() {
    let pair = Pair::new();
    pair.both(build_linear);

    for args in [
        vec!["log", "--oneline", "HEAD~3..HEAD"],
        vec!["log", "--oneline", "HEAD~3.."],
        vec!["log", "--oneline", "..HEAD~2"],
        vec!["log", "HEAD~3..HEAD"],
        vec!["log", "-n", "2", "HEAD~3..HEAD"],
        vec!["log", "--oneline", "-n", "1", "HEAD~3..HEAD"],
    ] {
        assert_log_same(&pair, &args);
    }
}

#[test]
fn log_three_dot_ranges_match_git() {
    let pair = Pair::new();
    let mut main_branch = String::new();
    pair.both(|repo| {
        let main = repo.git_ok(&["symbolic-ref", "--short", "HEAD"]);
        main_branch = main.clone();

        repo.write("a.txt", "base\n");
        repo.write("dir/b.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["branch", "side"]);

        repo.write("a.txt", "main2\n");
        repo.git_ok(&["commit", "-qam", "main change a"]);
        repo.write("dir/b.txt", "main3\n");
        repo.git_ok(&["commit", "-qam", "main change b"]);

        repo.git_ok(&["checkout", "-q", "side"]);
        repo.write("a.txt", "side2\n");
        repo.git_ok(&["commit", "-qam", "side change a"]);
        repo.write("dir/b.txt", "side3\n");
        repo.git_ok(&["commit", "-qam", "side change b"]);

        repo.git_ok(&["checkout", "-q", &main]);
    });

    let owned =
        |parts: &[&str]| -> Vec<String> { parts.iter().map(|part| part.to_string()).collect() };
    let cases: Vec<Vec<String>> = vec![
        owned(&["log", "--oneline", &format!("{main_branch}..side")]),
        owned(&["log", "--oneline", &format!("side..{main_branch}")]),
        owned(&["log", "--oneline", &format!("{main_branch}...side")]),
        owned(&["log", "--oneline", &format!("side...{main_branch}")]),
        owned(&[
            "log",
            "--oneline",
            "-n",
            "2",
            &format!("{main_branch}...side"),
        ]),
        owned(&["log", &format!("{main_branch}...side")]),
        owned(&[
            "log",
            "--oneline",
            &format!("{main_branch}...side"),
            "--",
            "a.txt",
        ]),
        owned(&["log", "--oneline", "side..", "--", "dir"]),
        owned(&["log", "--oneline", "..side"]),
    ];
    for args in cases {
        assert_log_same(&pair, &refs(&args));
    }
}

#[test]
fn log_pathspec_filtering_matches_git() {
    let pair = Pair::new();
    pair.both(build_linear);

    for args in [
        vec!["log", "--oneline", "--", "a.txt"],
        vec!["log", "--oneline", "--", "dir"],
        vec!["log", "--oneline", "--", "dir/"],
        vec!["log", "--oneline", "--", "dir/b.txt"],
        vec!["log", "--oneline", "--", "a.txt", "dir/b.txt"],
        vec!["log", "--oneline", "--", "."],
        vec!["log", "--oneline", "--", "./a.txt"],
        vec!["log", "--oneline", "--", "missing.txt"],
        vec!["log", "--", "a.txt"],
        vec!["log", "--oneline", "HEAD~3..HEAD", "--", "a.txt"],
        vec!["log", "--oneline", "HEAD~3...HEAD", "--", "dir"],
        vec!["log", "--oneline", "-n", "1", "--", "a.txt"],
        vec!["log", "--oneline", "-n1", "--", "dir"],
        vec!["log", "-n", "2", "--", "dir"],
        vec!["log", "--oneline", "--first-parent", "--", "a.txt"],
    ] {
        assert_log_same(&pair, &args);
    }
}

#[test]
fn log_pathspecs_from_subdirectory_match_git() {
    let pair = Pair::new();
    pair.both(build_linear);

    // Run both binaries from inside `dir/`; pathspecs there are
    // relative to that subdirectory (and `..` climbs back to the root).
    for args in [
        vec!["log", "--oneline", "--", "b.txt"],
        vec!["log", "--oneline", "--", "."],
        vec!["log", "--oneline", "--", "../a.txt"],
        vec!["log", "--oneline", "HEAD~2..HEAD", "--", "b.txt"],
        vec!["log", "--oneline", "-n", "1", "--", ".."],
    ] {
        let arg_refs: &[&str] = &args;
        let label = format!("in dir/: rgit {}", arg_refs.join(" "));

        let git_out = pair.git.try_git_in(&pair.git.path_of("dir"), arg_refs);
        assert_success(&label, &git_out);
        let git = stdout(&git_out);

        let rgit_out = run(
            rgit_bin(),
            &pair.rgit.path_of("dir"),
            &pair.rgit.root().join("home"),
            arg_refs,
        );
        assert_success(&label, &rgit_out);
        let rgit = stdout(&rgit_out);

        assert_same(&label, &git, &rgit);
    }
}

#[test]
fn log_ranges_over_merge_match_git() {
    let pair = Pair::new();
    pair.both(|repo| {
        let main = repo.git_ok(&["symbolic-ref", "--short", "HEAD"]);
        repo.write("a.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
        repo.git_ok(&["branch", "side"]);

        repo.write("a.txt", "main2\n");
        repo.git_ok(&["commit", "-qam", "main change a"]);

        repo.git_ok(&["checkout", "-q", "side"]);
        repo.write("b.txt", "side2\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "side change b"]);

        repo.git_ok(&["checkout", "-q", &main]);
        repo.git_ok(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        repo.write("a.txt", "main3\n");
        repo.git_ok(&["commit", "-qam", "main after merge"]);
    });

    for args in [
        vec!["log", "--oneline", "side..HEAD"],
        vec!["log", "--oneline", "--first-parent", "side..HEAD"],
        vec!["log", "--oneline", "--first-parent"],
        vec!["log", "--first-parent", "side..HEAD"],
    ] {
        assert_log_same(&pair, &args);
    }
}
