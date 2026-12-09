//! Integration tests for `rgit grep` against system git.

mod common;

use common::{Pair, TestRepo, assert_same, rgit_bin, run, stdout};

/// Build a matched pair with tracked fixtures (including a binary file) plus
/// one untracked file that grep must ignore.
fn fixture() -> Pair {
    let pair = Pair::new();
    pair.both(|repo: &TestRepo| {
        repo.write("a.txt", "hello world\nHELLO again\nfoo a.c bar\nabc line\n");
        repo.write("src/b.txt", "hello src\nbar\n");
        repo.write("bin.dat", b"hello\0binary hello\nsecond hello\n".as_slice());
        repo.git_ok(&["add", "a.txt", "src", "bin.dat"]);
        repo.write("untracked.txt", "hello untrackedtoken\n");
    });
    pair
}

/// Run the same grep arguments under system git and rgit, requiring identical
/// stdout and exit status. Returns rgit's stdout.
fn assert_grep_same(pair: &Pair, args: &[&str]) -> String {
    let git = pair.git.try_git(args);
    let rgit = pair.rgit.try_rgit(args);
    assert_eq!(
        git.status.code(),
        rgit.status.code(),
        "exit status differs for `{}`\ngit stderr: {}\nrgit stderr: {}",
        args.join(" "),
        common::stderr(&git),
        common::stderr(&rgit),
    );
    assert_same(&args.join(" "), &stdout(&git), &stdout(&rgit));
    stdout(&rgit)
}

#[test]
fn grep_plain_matches_match_git() {
    let pair = fixture();
    assert_grep_same(&pair, &["grep", "hello"]);
    assert_grep_same(&pair, &["grep", "h.llo"]);
    // Only present in the untracked file: no match, status 1, empty stdout.
    let git = pair.git.try_git(&["grep", "untrackedtoken"]);
    let rgit = pair.rgit.try_rgit(&["grep", "untrackedtoken"]);
    assert_eq!(git.status.code(), Some(1));
    assert_eq!(rgit.status.code(), Some(1));
    assert_eq!(stdout(&rgit), "");
}

#[test]
fn grep_line_numbers_match_git() {
    let pair = fixture();
    assert_grep_same(&pair, &["grep", "-n", "hello"]);
    assert_grep_same(&pair, &["grep", "--line-number", "HELLO"]);
}

#[test]
fn grep_ignore_case_matches_git() {
    let pair = fixture();
    assert_grep_same(&pair, &["grep", "-i", "hello"]);
    assert_grep_same(&pair, &["grep", "--ignore-case", "hello"]);
    assert_grep_same(&pair, &["grep", "-in", "hello"]);
}

#[test]
fn grep_fixed_strings_match_git() {
    let pair = fixture();
    let out = assert_grep_same(&pair, &["grep", "-F", "a.c"]);
    assert!(out.contains("foo a.c bar"), "literal line missing: {out}");
    assert!(!out.contains("abc line"), "regex-only line leaked: {out}");
    assert_grep_same(&pair, &["grep", "--fixed-strings", "-i", "A.C"]);
    // Regex mode contrasts: `a.c` matches both lines.
    let regex_out = assert_grep_same(&pair, &["grep", "a.c"]);
    assert!(
        regex_out.contains("abc line"),
        "regex line missing: {regex_out}"
    );
}

#[test]
fn grep_files_with_matches_match_git() {
    let pair = fixture();
    assert_grep_same(&pair, &["grep", "-l", "hello"]);
    assert_grep_same(&pair, &["grep", "--files-with-matches", "-i", "HELLO"]);
}

#[test]
fn grep_count_matches_git() {
    let pair = fixture();
    assert_grep_same(&pair, &["grep", "-c", "hello"]);
    assert_grep_same(&pair, &["grep", "--count", "-i", "hello"]);
    assert_grep_same(&pair, &["grep", "-c", "hello", "bin.dat"]);
}

#[test]
fn grep_no_match_exit_status_matches_git() {
    let pair = fixture();
    for args in [
        &["grep", "zzznope"][..],
        &["grep", "-n", "zzznope"][..],
        &["grep", "-l", "zzznope"][..],
        &["grep", "-c", "zzznope"][..],
    ] {
        let git = pair.git.try_git(args);
        let rgit = pair.rgit.try_rgit(args);
        assert_eq!(git.status.code(), Some(1), "git `{}`", args.join(" "));
        assert_eq!(rgit.status.code(), Some(1), "rgit `{}`", args.join(" "));
        assert_eq!(stdout(&rgit), "", "rgit `{}` stdout", args.join(" "));
        assert_same(&args.join(" "), &stdout(&git), &stdout(&rgit));
    }
}

#[test]
fn grep_directory_pathspec_matches_git() {
    let pair = fixture();
    assert_grep_same(&pair, &["grep", "hello", "src"]);
    assert_grep_same(&pair, &["grep", "hello", "src/"]);
    assert_grep_same(&pair, &["grep", "-n", "hello", "a.txt"]);
    assert_grep_same(&pair, &["grep", "hello", "--", "src"]);
}

#[test]
fn grep_binary_file_matches_git() {
    let pair = fixture();
    assert_grep_same(&pair, &["grep", "hello", "bin.dat"]);
    assert_grep_same(&pair, &["grep", "-n", "hello", "bin.dat"]);
    assert_grep_same(&pair, &["grep", "-l", "hello", "bin.dat"]);
    assert_grep_same(&pair, &["grep", "-c", "hello", "bin.dat"]);
}

#[test]
fn grep_invalid_regex_fails_cleanly() {
    let pair = fixture();
    let git = pair.git.try_git(&["grep", "["]);
    let rgit = pair.rgit.try_rgit(&["grep", "["]);
    assert!(git.status.code().is_some_and(|code| code > 1));
    assert!(rgit.status.code().is_some_and(|code| code > 1));
    assert_eq!(stdout(&rgit), "");
    assert!(!common::stderr(&rgit).is_empty());
}

#[test]
fn grep_in_subdirectory_searches_prefix_and_prints_git_relative_paths() {
    let pair = fixture();
    for args in [
        &["grep", "hello"][..],
        &["grep", "-n", "hello", "."][..],
        &["grep", "-n", "hello", "--", ".."][..],
        &["grep", "-n", "hello", "--", "../a.txt"][..],
    ] {
        let git = run(
            "git",
            &pair.git.path_of("src"),
            &pair.git.root().join("home"),
            args,
        );
        let rgit = run(
            rgit_bin(),
            &pair.rgit.path_of("src"),
            &pair.rgit.root().join("home"),
            args,
        );
        assert_eq!(git.status.code(), rgit.status.code(), "args: {args:?}");
        assert_same("subdirectory grep stdout", &stdout(&git), &stdout(&rgit));
    }
}
