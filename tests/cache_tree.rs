//! TREE cache installation, invalidation, and interoperability.

mod common;

use common::TestRepo;

fn nested_fixture(repo: &TestRepo) {
    repo.rgit_ok(&["init"]);
    repo.write("dir-one/a.txt", "one\n");
    repo.write("dir-two/b.txt", "two\n");
    repo.write("root.txt", "root\n");
    repo.rgit_ok(&["add", "."]);
    repo.rgit_ok(&["commit", "-m", "base"]);
}

#[test]
fn commit_installs_tree_cache_extension() {
    let repo = TestRepo::new();
    nested_fixture(&repo);

    let index = std::fs::read(repo.path().join(".git/index")).expect("read index");
    assert!(
        index.windows(4).any(|window| window == b"TREE"),
        "committed index does not contain a TREE cache extension"
    );
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn system_git_can_safely_reuse_cache_written_by_rgit() {
    let repo = TestRepo::new();
    nested_fixture(&repo);

    repo.write("dir-one/a.txt", "one changed\n");
    repo.rgit_ok(&["add", "dir-one/a.txt"]);
    repo.rgit_ok(&["commit", "-m", "change one"]);

    // Let system git perform the next add and commit. If rgit left a stale
    // TREE cache, this commit can capture the wrong dir-one tree even though
    // dir-two was the only path system git changed.
    repo.write("dir-two/b.txt", "two changed\n");
    repo.git_ok(&["add", "dir-two/b.txt"]);
    repo.git_ok(&["commit", "-m", "system git change two"]);

    assert_eq!(
        repo.git_ok(&["show", "HEAD:dir-one/a.txt"]),
        "one changed",
        "stale cache-tree caused dir-one content to regress"
    );
    assert_eq!(repo.git_ok(&["show", "HEAD:dir-two/b.txt"]), "two changed");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn repeated_rgit_commits_keep_correct_nested_trees() {
    let repo = TestRepo::new();
    nested_fixture(&repo);

    for iteration in 1..6 {
        repo.write("dir-one/a.txt", format!("one {iteration}\n"));
        repo.rgit_ok(&["add", "dir-one/a.txt"]);
        repo.rgit_ok(&["commit", "-m", &format!("change {iteration}")]);
        assert_eq!(
            repo.git_ok(&["show", "HEAD:dir-one/a.txt"]),
            format!("one {iteration}")
        );
        assert_eq!(repo.git_ok(&["show", "HEAD:dir-two/b.txt"]), "two");
    }
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}

#[test]
fn deletion_invalidates_only_the_deleted_tree_path() {
    let repo = TestRepo::new();
    nested_fixture(&repo);

    std::fs::remove_file(repo.path().join("dir-one/a.txt")).expect("delete tracked file");
    repo.rgit_ok(&["add", "dir-one/a.txt"]);
    repo.rgit_ok(&["commit", "-m", "delete one"]);

    let names = repo.git_ok(&["ls-tree", "-r", "--name-only", "HEAD"]);
    assert_eq!(names, "dir-two/b.txt\nroot.txt");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);

    // A following system-git commit consumes the TREE extension left by rgit.
    repo.write("dir-two/b.txt", "two after deletion\n");
    repo.git_ok(&["add", "dir-two/b.txt"]);
    repo.git_ok(&["commit", "-m", "use cache after deletion"]);
    assert_eq!(
        repo.git_ok(&["show", "HEAD:dir-two/b.txt"]),
        "two after deletion"
    );
    let missing = repo.try_git(&["show", "HEAD:dir-one/a.txt"]);
    assert!(
        !missing.status.success(),
        "deleted file unexpectedly exists in HEAD: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
}

#[test]
fn file_directory_transitions_rebuild_correct_cache_shape() {
    let repo = TestRepo::new();
    repo.rgit_ok(&["init"]);
    repo.write("conflict", "file\n");
    repo.write("sibling/keep.txt", "keep\n");
    repo.rgit_ok(&["add", "."]);
    repo.rgit_ok(&["commit", "-m", "file shape"]);

    std::fs::remove_file(repo.path().join("conflict")).expect("remove file");
    std::fs::create_dir(repo.path().join("conflict")).expect("create replacement directory");
    repo.write("conflict/nested.txt", "directory\n");
    repo.rgit_ok(&["add", "-A"]);
    repo.rgit_ok(&["commit", "-m", "directory shape"]);
    assert_eq!(
        repo.git_ok(&["show", "HEAD:conflict/nested.txt"]),
        "directory"
    );
    assert_eq!(repo.git_ok(&["show", "HEAD:sibling/keep.txt"]), "keep");

    std::fs::remove_file(repo.path().join("conflict/nested.txt")).expect("remove nested file");
    std::fs::remove_dir(repo.path().join("conflict")).expect("remove replacement directory");
    repo.write("conflict", "file again\n");
    repo.rgit_ok(&["add", "-A"]);
    repo.rgit_ok(&["commit", "-m", "file shape again"]);
    assert_eq!(repo.git_ok(&["show", "HEAD:conflict"]), "file again");
    assert_eq!(repo.git_ok(&["show", "HEAD:sibling/keep.txt"]), "keep");
    repo.git_ok(&["fsck", "--strict", "--no-progress"]);
}
