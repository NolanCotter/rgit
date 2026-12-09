//! Integration tests for commit author/date overrides and signoff trailers.

mod common;

use common::{Pair, assert_failure};

#[test]
fn author_and_date_override_match_git_object_and_reflog() {
    let pair = Pair::new();
    pair.both(|repo| repo.write("f.txt", "custom\n"));
    pair.git.git_ok(&["add", "f.txt"]);
    pair.rgit.rgit_ok(&["add", "f.txt"]);

    let args = [
        "commit",
        "--author=Custom Author <custom@example.com>",
        "--date=2006-05-08T10:20:30+0200",
        "-m",
        "custom identity",
    ];
    pair.git.git_ok(&args);
    pair.rgit.rgit_ok(&args);

    pair.assert_parity("custom identity commit object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("custom identity reflog", &["reflog", "--format=%gs"]);
    pair.assert_parity("custom identity status", &["status", "--porcelain"]);

    // A date-only override keeps the configured/env author identity while
    // replacing just the author timestamp.
    pair.both(|repo| repo.write("date.txt", "date only
"));
    pair.git.git_ok(&["add", "date.txt"]);
    pair.rgit.rgit_ok(&["add", "date.txt"]);
    let args = [
        "commit",
        "--date=2007-06-09T11:21:31+0200",
        "-m",
        "date only",
    ];
    pair.git.git_ok(&args);
    pair.rgit.rgit_ok(&args);
    pair.assert_parity("date-only commit object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("date-only reflog", &["reflog", "--format=%gs"]);
}

#[test]
fn signoff_appends_the_same_trailer_as_git() {
    let pair = Pair::new();
    pair.both(|repo| repo.write("f.txt", "signed\n"));
    pair.git.git_ok(&["add", "f.txt"]);
    pair.rgit.rgit_ok(&["add", "f.txt"]);

    pair.git.git_ok(&["commit", "-s", "-m", "signed subject"]);
    pair.rgit.rgit_ok(&["commit", "-s", "-m", "signed subject"]);

    pair.assert_parity("signoff commit object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("signoff message", &["log", "--format=%B", "-1"]);
    pair.assert_parity("signoff reflog", &["reflog", "--format=%gs"]);

    // With an existing trailer block, Git appends the signoff directly
    // instead of inserting another paragraph break.
    pair.both(|repo| repo.write("trailer.txt", "trailer
"));
    pair.git.git_ok(&["add", "trailer.txt"]);
    pair.rgit.rgit_ok(&["add", "trailer.txt"]);
    let args = [
        "commit",
        "-s",
        "-m",
        "trailer subject",
        "-m",
        "Reviewed-by: Someone <someone@example.com>",
    ];
    pair.git.git_ok(&args);
    pair.rgit.rgit_ok(&args);
    pair.assert_parity("trailer signoff object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("trailer signoff message", &["log", "--format=%B", "-1"]);
}

#[test]
fn amend_honours_author_and_date_overrides() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&[
            "commit",
            "--author=Original Author <original@example.com>",
            "--date=2005-04-08T10:20:30+0200",
            "-m",
            "original",
        ]);
        repo.write("f.txt", "amended\n");
    });
    pair.git.git_ok(&["add", "f.txt"]);
    pair.rgit.rgit_ok(&["add", "f.txt"]);

    let args = [
        "commit",
        "--amend",
        "--no-edit",
        "--author=Replacement Author <replacement@example.com>",
        "--date=2006-05-08T10:20:30+0200",
    ];
    pair.git.git_ok(&args);
    pair.rgit.rgit_ok(&args);

    pair.assert_parity("amended identity object", &["cat-file", "commit", "HEAD"]);
    pair.assert_parity("amended identity author", &["log", "--format=%an <%ae> %ad", "-1"]);
    pair.assert_parity("amended identity reflog", &["reflog", "--format=%gs"]);
}

#[test]
fn malformed_author_is_refused() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
    });

    let git = pair.git.try_git(&["commit", "--author=missing-email", "-m", "bad"]);
    let rgit = pair.rgit.try_rgit(&["commit", "--author=missing-email", "-m", "bad"]);
    assert_failure("git malformed author", &git);
    assert_failure("rgit malformed author", &rgit);
}
