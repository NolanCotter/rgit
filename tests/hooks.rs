//! Commit hook execution semantics.

mod common;

use common::{TestRepo, assert_failure, assert_success, stderr, stdout};
use std::fs;

fn write_hook(repo: &TestRepo, name: &str, script: &str) {
    let hooks = repo.path().join(".git/hooks");
    fs::create_dir_all(&hooks).expect("create hooks dir");
    fs::write(hooks.join(name), script).expect("write hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(hooks.join(name))
            .expect("hook metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(hooks.join(name), permissions).expect("chmod hook");
    }
}

fn committed_fixture() -> TestRepo {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("a.txt", "one\n");
    repo.rgit_ok(&["add", "a.txt"]);
    repo
}

#[test]
fn pre_commit_failure_blocks_commit() {
    let repo = committed_fixture();
    write_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\necho pre-commit-hook-output\nexit 1\n",
    );

    let out = repo.try_rgit(&["commit", "-m", "blocked"]);
    assert_failure("rgit commit blocked by pre-commit", &out);
    assert!(
        stdout(&out).contains("pre-commit-hook-output")
            || stderr(&out).contains("pre-commit-hook-output"),
        "hook output must reach the caller\n--- stdout ---\n{}\n--- stderr ---\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert_eq!(repo.git_ok(&["rev-list", "--count", "--all"]), "0");
}

#[test]
fn message_hooks_can_edit_the_commit_message() {
    let repo = committed_fixture();
    write_hook(&repo, "pre-commit", "#!/bin/sh\necho pre >>hooklog\n");
    write_hook(
        &repo,
        "prepare-commit-msg",
        "#!/bin/sh\necho prepare >>hooklog\nprintf '\\nprepared hook line\\n' >>\"$1\"\n",
    );
    write_hook(
        &repo,
        "commit-msg",
        "#!/bin/sh\necho commitmsg >>hooklog\nprintf '\\ncommit-msg hook line\\n' >>\"$1\"\n",
    );
    write_hook(&repo, "post-commit", "#!/bin/sh\necho post >>hooklog\n");

    let out = repo.try_rgit(&["commit", "-m", "subject"]);
    assert_success("rgit commit with hooks", &out);

    let message = repo.git_out(&["log", "-1", "--format=%B"]);
    assert!(
        message.contains("subject"),
        "original subject missing from message: {message:?}"
    );
    assert!(
        message.contains("prepared hook line"),
        "prepare-commit-msg edit missing from message: {message:?}"
    );
    assert!(
        message.contains("commit-msg hook line"),
        "commit-msg edit missing from message: {message:?}"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("hooklog")).expect("hooklog"),
        "pre\nprepare\ncommitmsg\npost\n"
    );
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn no_verify_skips_pre_commit_and_commit_msg_only() {
    let repo = committed_fixture();
    write_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\necho pre-ran >>hooklog\nexit 1\n",
    );
    write_hook(
        &repo,
        "prepare-commit-msg",
        "#!/bin/sh\necho prepare-ran >>hooklog\n",
    );
    write_hook(
        &repo,
        "commit-msg",
        "#!/bin/sh\necho commit-msg-ran >>hooklog\nexit 1\n",
    );
    write_hook(&repo, "post-commit", "#!/bin/sh\necho post-ran >>hooklog\n");

    let out = repo.try_rgit(&["commit", "--no-verify", "-m", "subject"]);
    assert_success("rgit commit --no-verify", &out);
    assert_eq!(repo.git_ok(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(
        fs::read_to_string(repo.path().join("hooklog")).expect("hooklog"),
        "prepare-ran\npost-ran\n"
    );
}

#[test]
fn core_hooks_path_is_honored() {
    let repo = committed_fixture();
    let hooks = repo.path().join("custom-hooks");
    fs::create_dir_all(&hooks).expect("create custom hooks dir");
    fs::write(
        hooks.join("pre-commit"),
        "#!/bin/sh\necho custom >>hooklog\n",
    )
    .expect("write custom hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(hooks.join("pre-commit"))
            .expect("hook metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(hooks.join("pre-commit"), permissions).expect("chmod hook");
    }
    repo.git_ok(&["config", "core.hooksPath", "custom-hooks"]);

    let out = repo.try_rgit(&["commit", "-m", "subject"]);
    assert_success("rgit commit with core.hooksPath", &out);
    assert_eq!(
        fs::read_to_string(repo.path().join("hooklog")).expect("hooklog"),
        "custom\n"
    );
}
