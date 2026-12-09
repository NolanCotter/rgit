//! Integration tests for `checkout -` and `switch -`.

mod common;

use common::{Pair, assert_same};

#[test]
fn checkout_dash_returns_to_previous_branch() {
    let pair = Pair::new();
    pair.both(|repo| {
        repo.write("f.txt", "base\n");
        repo.git_ok(&["add", "."]);
        repo.git_ok(&["commit", "-m", "base"]);
    });
    pair.git.git_ok(&["checkout", "-b", "feature"]);
    pair.rgit.rgit_ok(&["checkout", "-b", "feature"]);
    pair.git.git_ok(&["checkout", "master"]);
    pair.rgit.rgit_ok(&["checkout", "master"]);

    let git = pair.git.try_git(&["checkout", "-"]);
    let rgit = pair.rgit.try_rgit(&["checkout", "-"]);
    assert_same("checkout - stderr", &common::stderr(&git), &common::stderr(&rgit));
    assert_same("checkout - stdout", &common::stdout(&git), &common::stdout(&rgit));
    pair.assert_parity("checkout - branch", &["branch", "--show-current"]);
    pair.assert_parity("checkout - status", &["status", "--porcelain"]);

    let git = pair.git.try_git(&["switch", "-"]);
    let rgit = pair.rgit.try_rgit(&["switch", "-"]);
    assert_same("switch - stderr", &common::stderr(&git), &common::stderr(&rgit));
    assert_same("switch - stdout", &common::stdout(&git), &common::stdout(&rgit));
    pair.assert_parity("switch - branch", &["branch", "--show-current"]);

    // The switching operations themselves must leave the same HEAD reflog
    // subjects behind; `checkout -` depends on this state interoperably.
    assert_same(
        "HEAD reflog subjects",
        &pair.git.git_out(&["reflog", "--format=%gs"]),
        &pair.rgit.git_out(&["reflog", "--format=%gs"]),
    );
}
