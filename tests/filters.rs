//! Clean-filter, EOL, and attribute-driven conversion behavior.

mod common;

use common::{Pair, assert_failure};

#[test]
fn text_attribute_converts_crlf_like_git() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write(".gitattributes", "*.txt text\n");
        repo.write("file.txt", "one\r\ntwo\r\n");
    });

    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);

    pair.assert_parity("index after CRLF conversion", &["ls-files", "-s"]);
    assert_eq!(
        pair.rgit.git_out(&["cat-file", "blob", ":file.txt"]),
        "one\ntwo\n",
        "rgit must store LF-cleaned blob contents"
    );
}

#[test]
fn core_autocrlf_input_is_honored() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.git_ok(&["config", "core.autocrlf", "input"]);
        repo.write("file.txt", "one\r\ntwo\r\n");
    });

    pair.git.git_ok(&["add", "file.txt"]);
    pair.rgit.rgit_ok(&["add", "file.txt"]);

    pair.assert_parity("index after autocrlf conversion", &["ls-files", "-s"]);
}

#[test]
fn external_clean_filter_is_executed() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.git_ok(&["config", "filter.upcase.clean", "tr a-z A-Z"]);
        repo.write(".gitattributes", "*.up filter=upcase\n");
        repo.write("sample.up", "hello filter\n");
    });

    pair.git.git_ok(&["add", "."]);
    pair.rgit.rgit_ok(&["add", "."]);

    pair.assert_parity("index after external clean filter", &["ls-files", "-s"]);
    assert_eq!(
        pair.rgit.git_out(&["cat-file", "blob", ":sample.up"]),
        "HELLO FILTER\n"
    );
}

#[test]
fn missing_clean_filter_fails_without_staging_raw_bytes() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.git_ok(&[
            "config",
            "filter.missing.clean",
            "definitely-not-an-rgit-test-command",
        ]);
        repo.write(".gitattributes", "*.bin filter=missing\n");
        repo.write("payload.bin", "raw bytes\n");
    });

    // C Git reports this filter error but may still exit successfully and
    // stage fallback content. rgit deliberately chooses the safer behavior:
    // fail loudly instead of silently storing unfiltered bytes.
    let _ = pair.git.try_git(&["add", "."]);
    let rgit = pair.rgit.try_rgit(&["add", "."]);
    assert_failure("rgit add with missing clean filter", &rgit);
    assert_eq!(
        pair.rgit.git_out(&["ls-files", "-s"]),
        "",
        "a failed filter must not silently stage unfiltered bytes"
    );
}

#[test]
fn explicit_parallel_add_still_honors_attributes() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write(".gitattributes", "*.txt text\n");
        for index in 0..20 {
            let path = format!("file{index}.txt");
            repo.write(&path, "one\r\ntwo\r\n");
        }
    });
    let paths: Vec<String> = (0..20).map(|index| format!("file{index}.txt")).collect();
    let args: Vec<&str> = std::iter::once("add")
        .chain(paths.iter().map(String::as_str))
        .collect();

    pair.git.git_ok(&args);
    pair.rgit.rgit_ok(&args);

    pair.assert_parity(
        "index after explicit parallel filtered add",
        &["ls-files", "-s"],
    );
    assert_eq!(
        pair.rgit.git_out(&["cat-file", "blob", ":file0.txt"]),
        "one\ntwo\n"
    );
}
