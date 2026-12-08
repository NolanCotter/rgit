//! Interoperability: a repository written by rgit must be an ordinary Git
//! repository that system git can read, clone and check out.
//!
//! Everything here is written by rgit first; system git only inspects the
//! result afterwards.

mod common;

use common::{TestRepo, assert_success, stdout};

#[test]
fn system_git_can_read_and_clone_rgit_repository() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("README.md", "# interop\n");
    repo.write("src/main.rs", "fn main() {}\n");
    repo.write("nested/deep/file.txt", "deep\n");
    #[cfg(unix)]
    {
        repo.write_exec("scripts/run.sh", "#!/bin/sh\nexit 0\n");
        repo.symlink("link.txt", "README.md");
    }
    repo.rgit_ok(&["add", "."]);
    repo.rgit_ok(&["commit", "-m", "interop commit"]);

    // System git as verifier of the repository rgit wrote.
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
    assert_eq!(repo.git_ok(&["status", "--porcelain"]), "");
    assert_eq!(repo.git_ok(&["log", "--format=%s"]), "interop commit");
    assert_eq!(repo.git_ok(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(repo.git_ok(&["show", "HEAD:README.md"]), "# interop");

    // Clone it with system git (source and destination are relative to the
    // scratch root so no path has to be embedded in the test).
    let root = repo.root().to_path_buf();
    let clone = root.join("clone");
    let out = repo.try_git_in(&root, &["clone", "repo", "clone"]);
    assert_success("git clone of an rgit repository", &out);

    assert_eq!(
        std::fs::read_to_string(clone.join("README.md")).unwrap(),
        "# interop\n"
    );
    assert_eq!(
        std::fs::read_to_string(clone.join("nested/deep/file.txt")).unwrap(),
        "deep\n"
    );
    assert_eq!(
        std::fs::read_to_string(clone.join("src/main.rs")).unwrap(),
        "fn main() {}\n"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(clone.join("scripts/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert!(
            mode & 0o111 != 0,
            "executable bit lost through clone: {mode:o}"
        );
        assert_eq!(
            std::fs::read_link(clone.join("link.txt")).unwrap(),
            std::path::Path::new("README.md"),
            "symlink target lost through clone"
        );
    }

    // The clone is clean and verifies too.
    let status = repo.try_git_in(&clone, &["status", "--porcelain"]);
    assert_success("git status in clone", &status);
    assert_eq!(stdout(&status), "", "clone has unexpected local changes");
    let fsck = repo.try_git_in(&clone, &["fsck", "--strict", "--no-progress"]);
    assert_success("git fsck in clone", &fsck);
}
