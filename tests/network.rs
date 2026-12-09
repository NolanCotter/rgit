//! Native networking: `rgit clone`, `rgit fetch`, and `rgit push`.
//!
//! rgit performs the operations itself (gitoxide for clone/fetch, a
//! send-pack implementation over gix-transport for push). System git is
//! used only to build fixture repositories and to verify the results
//! (`git status`, `git config`, `git ls-remote`, `git log`), exactly like
//! the other integration suites.

mod common;

use common::{TestRepo, assert_failure, assert_same, assert_success, rgit_bin, stderr, stdout};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

fn home(repo: &TestRepo) -> PathBuf {
    repo.root().join("home")
}

fn run_at(program: &str, repo: &TestRepo, dir: &Path, args: &[&str]) -> Output {
    common::run(program, dir, &home(repo), args)
}

fn git_at(repo: &TestRepo, dir: &Path, args: &[&str]) -> Output {
    run_at("git", repo, dir, args)
}

fn rgit_at(repo: &TestRepo, dir: &Path, args: &[&str]) -> Output {
    run_at(rgit_bin(), repo, dir, args)
}

fn git_ok_at(repo: &TestRepo, dir: &Path, args: &[&str]) -> String {
    let out = git_at(repo, dir, args);
    assert_success(&format!("git {}", args.join(" ")), &out);
    stdout(&out).trim().to_string()
}

fn rgit_ok_at(repo: &TestRepo, dir: &Path, args: &[&str]) -> String {
    let out = rgit_at(repo, dir, args);
    assert_success(&format!("rgit {}", args.join(" ")), &out);
    stdout(&out).trim().to_string()
}

/// A source repository with `main` (two commits, tag `v1`) and `feature`.
fn make_source() -> TestRepo {
    let repo = TestRepo::new();
    repo.git_ok(&["init", "-b", "main"]);
    repo.write("f.txt", "one\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "one"]);
    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.write("feat.txt", "feat\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "feat"]);
    repo.git_ok(&["tag", "v1"]);
    repo.git_ok(&["checkout", "main"]);
    repo.write("f.txt", "one\ntwo\n");
    repo.git_ok(&["add", "."]);
    repo.git_ok(&["commit", "-m", "two"]);
    repo
}

/// A bare clone of `make_source`'s history, built with system git so the
/// push tests start from a neutral remote.
fn make_bare(repo: &TestRepo) -> PathBuf {
    let bare = repo.root().join("remote.git");
    let bare_str = bare.to_str().unwrap();
    let out = git_at(
        repo,
        repo.root(),
        &["init", "-q", "--bare", "-b", "main", bare_str],
    );
    assert_success("git init --bare", &out);
    let out = git_at(
        repo,
        repo.path(),
        &["push", "-q", bare_str, "main", "feature", "v1"],
    );
    assert_success("git push fixture refs", &out);
    bare
}

fn ls_remote(repo: &TestRepo, remote: &Path, refname: &str) -> String {
    git_ok_at(
        repo,
        repo.root(),
        &["ls-remote", remote.to_str().unwrap(), refname],
    )
}

fn clone_ok(repo: &TestRepo, url: &str, dest: &Path, extra: &[&str]) -> String {
    let mut args: Vec<&str> = vec!["clone"];
    args.extend(extra);
    args.push(url);
    args.push(dest.to_str().unwrap());
    rgit_ok_at(repo, repo.root(), &args)
}

#[test]
fn clone_local_path_checks_out_and_configures() {
    let src = make_source();
    let dest = src.root().join("clone");
    let out = rgit_at(
        &src,
        src.root(),
        &[
            "clone",
            src.path().to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    assert_success("rgit clone", &out);
    assert!(
        stderr(&out).contains("Cloning into '"),
        "stderr: {}",
        stderr(&out)
    );

    // Checkout + index are usable by system git.
    assert_eq!(
        std::fs::read_to_string(dest.join("f.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert!(!dest.join("feat.txt").exists());
    assert_eq!(git_ok_at(&src, &dest, &["status", "--porcelain"]), "");
    assert_eq!(git_ok_at(&src, &dest, &["log", "--format=%s", "-1"]), "two");
    assert_eq!(
        git_ok_at(&src, &dest, &["rev-list", "--count", "HEAD"]),
        "2"
    );

    // HEAD, tracking refs, tags.
    assert_eq!(
        git_ok_at(&src, &dest, &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
    assert_eq!(
        git_ok_at(&src, &dest, &["branch", "--show-current"]),
        "main"
    );
    let branches = git_ok_at(&src, &dest, &["branch", "-a"]);
    assert!(branches.contains("remotes/origin/main"), "{branches}");
    assert!(branches.contains("remotes/origin/feature"), "{branches}");
    assert!(
        branches.contains("remotes/origin/HEAD -> origin/main"),
        "{branches}"
    );
    assert_eq!(git_ok_at(&src, &dest, &["tag", "-l"]), "v1");

    // Origin config + upstream, like `git clone` writes.
    assert_eq!(
        git_ok_at(&src, &dest, &["config", "remote.origin.url"]),
        src.path().to_str().unwrap()
    );
    assert_eq!(
        git_ok_at(&src, &dest, &["config", "remote.origin.fetch"]),
        "+refs/heads/*:refs/remotes/origin/*"
    );
    assert_eq!(
        git_ok_at(&src, &dest, &["config", "branch.main.remote"]),
        "origin"
    );
    assert_eq!(
        git_ok_at(&src, &dest, &["config", "branch.main.merge"]),
        "refs/heads/main"
    );
    git_ok_at(&src, &dest, &["fsck", "--strict", "--no-progress"]);
}

#[test]
fn clone_bare_layout() {
    let src = make_source();
    let dest = src.root().join("bare.git");
    clone_ok(&src, src.path().to_str().unwrap(), &dest, &["--bare"]);
    assert!(dest.join("HEAD").is_file());
    assert!(dest.join("config").is_file());
    assert!(!dest.join(".git").exists());
    assert!(!dest.join("f.txt").exists());
    let bare_str = dest.to_str().unwrap();
    assert_eq!(
        git_ok_at(
            &src,
            src.root(),
            &["--git-dir", bare_str, "symbolic-ref", "HEAD"]
        ),
        "refs/heads/main"
    );
    assert_eq!(
        git_ok_at(
            &src,
            src.root(),
            &["--git-dir", bare_str, "rev-parse", "refs/heads/feature"]
        ),
        src.git_ok(&["rev-parse", "refs/heads/feature"])
    );
    assert_eq!(
        git_ok_at(
            &src,
            src.root(),
            &["--git-dir", bare_str, "config", "core.bare"]
        ),
        "true"
    );
}

#[test]
fn clone_branch_and_depth() {
    let src = make_source();
    let dest = src.root().join("featclone");
    clone_ok(
        &src,
        src.path().to_str().unwrap(),
        &dest,
        &["-b", "feature"],
    );
    assert_eq!(
        git_ok_at(&src, &dest, &["branch", "--show-current"]),
        "feature"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("feat.txt")).unwrap(),
        "feat\n"
    );

    let shallow = src.root().join("shallow");
    clone_ok(
        &src,
        src.path().to_str().unwrap(),
        &shallow,
        &["--depth", "1"],
    );
    assert_eq!(
        git_ok_at(&src, &shallow, &["rev-list", "--count", "HEAD"]),
        "1"
    );
    assert!(shallow.join(".git/shallow").is_file());
}

#[test]
fn clone_file_url() {
    let src = make_source();
    let dest = src.root().join("fileclone");
    let url = format!("file://{}", src.path().display());
    clone_ok(&src, &url, &dest, &[]);
    assert_eq!(
        std::fs::read_to_string(dest.join("f.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(git_ok_at(&src, &dest, &["status", "--porcelain"]), "");
}

#[test]
fn clone_empty_repository_warns_but_succeeds() {
    let src = TestRepo::new();
    src.git_ok(&["init", "-b", "main"]);
    let dest = src.root().join("emptyclone");
    let out = rgit_at(
        &src,
        src.root(),
        &[
            "clone",
            src.path().to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    assert_success("rgit clone of empty repo", &out);
    assert!(
        stderr(&out).contains("empty repository"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(dest.join(".git").is_dir());
    assert_eq!(git_ok_at(&src, &dest, &["status", "--porcelain"]), "");
}

#[test]
fn fetch_updates_tracking_refs_tags_and_fetch_head() {
    let src = make_source();
    let dest = src.root().join("clone");
    clone_ok(&src, src.path().to_str().unwrap(), &dest, &[]);

    // Advance the source while the clone sits still.
    src.write("f.txt", "one\ntwo\nthree\n");
    src.git_ok(&["add", "."]);
    src.git_ok(&["commit", "-m", "three"]);
    src.git_ok(&["checkout", "-b", "topic"]);
    src.write("topic.txt", "topic\n");
    src.git_ok(&["add", "."]);
    src.git_ok(&["commit", "-m", "topic"]);
    src.git_ok(&["tag", "v2"]);
    src.git_ok(&["checkout", "main"]);

    let before_main = git_ok_at(&src, &dest, &["rev-parse", "origin/main"]);
    let out = rgit_at(&src, &dest, &["fetch", "origin"]);
    assert_success("rgit fetch", &out);
    let err = stderr(&out);
    assert!(err.contains("From "), "stderr: {err}");
    assert!(err.contains("main -> origin/main"), "stderr: {err}");

    let after_main = git_ok_at(&src, &dest, &["rev-parse", "origin/main"]);
    assert_ne!(before_main, after_main);
    assert_eq!(after_main, src.git_ok(&["rev-parse", "HEAD"]));
    assert_eq!(
        git_ok_at(&src, &dest, &["rev-parse", "origin/topic"]),
        src.git_ok(&["rev-parse", "refs/heads/topic"])
    );
    assert_eq!(git_ok_at(&src, &dest, &["tag", "-l"]), "v1\nv2");

    // The worktree/HEAD did not move: fetch only updates tracking refs.
    assert_eq!(
        git_ok_at(&src, &dest, &["branch", "--show-current"]),
        "main"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("f.txt")).unwrap(),
        "one\ntwo\n"
    );

    // FETCH_HEAD exists and mentions the new main tip.
    let fetch_head =
        std::fs::read_to_string(dest.join(".git/FETCH_HEAD")).expect("FETCH_HEAD written");
    assert!(fetch_head.contains(&after_main), "FETCH_HEAD: {fetch_head}");
    assert!(
        fetch_head.contains("branch 'main' of"),
        "FETCH_HEAD: {fetch_head}"
    );
}

#[test]
fn fetch_dry_run_changes_nothing() {
    let src = make_source();
    let dest = src.root().join("clone");
    clone_ok(&src, src.path().to_str().unwrap(), &dest, &[]);
    src.write("f.txt", "advanced\n");
    src.git_ok(&["add", "."]);
    src.git_ok(&["commit", "-m", "three"]);

    let before = git_ok_at(&src, &dest, &["rev-parse", "origin/main"]);
    let out = rgit_at(&src, &dest, &["fetch", "--dry-run", "origin"]);
    assert_success("rgit fetch --dry-run", &out);
    assert_eq!(
        git_ok_at(&src, &dest, &["rev-parse", "origin/main"]),
        before
    );
}

#[test]
fn fetch_prune_removes_stale_tracking_refs() {
    let src = make_source();
    let dest = src.root().join("clone");
    clone_ok(&src, src.path().to_str().unwrap(), &dest, &[]);
    assert!(git_ok_at(&src, &dest, &["branch", "-r"]).contains("origin/feature"));

    src.git_ok(&["branch", "-D", "feature"]);
    let out = rgit_at(&src, &dest, &["fetch", "--prune", "origin"]);
    assert_success("rgit fetch --prune", &out);
    assert!(
        stderr(&out).contains("[deleted]"),
        "stderr: {}",
        stderr(&out)
    );
    let branches = git_ok_at(&src, &dest, &["branch", "-r"]);
    assert!(!branches.contains("origin/feature"), "{branches}");
    assert!(branches.contains("origin/main"), "{branches}");
}

#[test]
fn push_fast_forward_and_tracking_ref() {
    let src = make_source();
    let bare = make_bare(&src);
    let dest = src.root().join("clone");
    clone_ok(&src, bare.to_str().unwrap(), &dest, &[]);

    // New commit on main, pushed with the default (simple) refspec.
    std::fs::write(dest.join("f.txt"), "pushed\n").unwrap();
    rgit_ok_at(&src, &dest, &["add", "f.txt"]);
    rgit_ok_at(&src, &dest, &["commit", "-m", "pushed"]);
    let local_tip = git_ok_at(&src, &dest, &["rev-parse", "HEAD"]);
    let out = rgit_at(&src, &dest, &["push", "origin"]);
    assert_success("rgit push origin", &out);
    assert!(
        stderr(&out).contains("main -> main"),
        "stderr: {}",
        stderr(&out)
    );

    assert_eq!(
        ls_remote(&src, &bare, "refs/heads/main"),
        format!("{local_tip}\trefs/heads/main")
    );
    // The bare remote now serves the new commit to system git.
    assert_eq!(
        git_ok_at(
            &src,
            src.root(),
            &["--git-dir", bare.to_str().unwrap(), "show", "main:f.txt"]
        ),
        "pushed"
    );
    // Push maintains the remote-tracking ref.
    assert_eq!(
        git_ok_at(&src, &dest, &["rev-parse", "origin/main"]),
        local_tip
    );
}

#[test]
fn push_new_branch_to_url_remote() {
    let src = make_source();
    let bare = make_bare(&src);
    let dest = src.root().join("clone");
    clone_ok(&src, src.path().to_str().unwrap(), &dest, &[]);

    rgit_ok_at(&src, &dest, &["checkout", "-b", "work"]);
    std::fs::write(dest.join("work.txt"), "work\n").unwrap();
    rgit_ok_at(&src, &dest, &["add", "."]);
    rgit_ok_at(&src, &dest, &["commit", "-m", "work"]);
    let out = rgit_at(&src, &dest, &["push", bare.to_str().unwrap(), "work"]);
    assert_success("rgit push <url> work", &out);
    let tip = git_ok_at(&src, &dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        ls_remote(&src, &bare, "refs/heads/work"),
        format!("{tip}\trefs/heads/work")
    );
}

#[test]
fn push_non_fast_forward_refused_unless_forced() {
    let src = make_source();
    let bare = make_bare(&src);
    let first = src.root().join("first");
    let second = src.root().join("second");
    clone_ok(&src, bare.to_str().unwrap(), &first, &[]);
    clone_ok(&src, bare.to_str().unwrap(), &second, &[]);

    // Second clone advances main on the remote.
    std::fs::write(second.join("f.txt"), "second\n").unwrap();
    rgit_ok_at(&src, &second, &["add", "."]);
    rgit_ok_at(&src, &second, &["commit", "-m", "second"]);
    assert_success(
        "second clone push",
        &rgit_at(&src, &second, &["push", "origin"]),
    );
    let remote_before = ls_remote(&src, &bare, "refs/heads/main");
    assert!(!remote_before.is_empty());

    // First clone diverges from the same base and tries to push.
    std::fs::write(first.join("f.txt"), "first\n").unwrap();
    rgit_ok_at(&src, &first, &["add", "."]);
    rgit_ok_at(&src, &first, &["commit", "-m", "first"]);
    let out = rgit_at(&src, &first, &["push", "origin", "main"]);
    assert_failure("non-fast-forward push must be refused", &out);
    assert!(
        stderr(&out).contains("fast-forward")
            || format!("{}{}", stdout(&out), stderr(&out)).contains("non-fast-forward"),
        "output: {}{}",
        stdout(&out),
        stderr(&out)
    );
    assert_eq!(ls_remote(&src, &bare, "refs/heads/main"), remote_before);

    // --force overwrites.
    let forced = rgit_at(&src, &first, &["push", "--force", "origin", "main"]);
    assert_success("forced push", &forced);
    let first_tip = git_ok_at(&src, &first, &["rev-parse", "HEAD"]);
    assert_eq!(
        ls_remote(&src, &bare, "refs/heads/main"),
        format!("{first_tip}\trefs/heads/main")
    );
}

#[test]
fn push_delete_and_tags() {
    let src = make_source();
    let bare = make_bare(&src);
    let dest = src.root().join("clone");
    clone_ok(&src, bare.to_str().unwrap(), &dest, &[]);

    // Explicit tag push.
    rgit_ok_at(&src, &dest, &["tag", "v-explicit"]);
    let out = rgit_at(&src, &dest, &["push", "origin", "v-explicit"]);
    assert_success("push explicit tag", &out);
    let tag_oid = git_ok_at(&src, &dest, &["rev-parse", "refs/tags/v-explicit"]);
    assert_eq!(
        ls_remote(&src, &bare, "refs/tags/v-explicit"),
        format!("{tag_oid}\trefs/tags/v-explicit")
    );

    // Follow-tags: a tag pointing at the pushed commit follows a default
    // (refspec-less) push, like system git.
    std::fs::write(dest.join("f.txt"), "followed\n").unwrap();
    rgit_ok_at(&src, &dest, &["add", "."]);
    rgit_ok_at(&src, &dest, &["commit", "-m", "followed"]);
    rgit_ok_at(&src, &dest, &["tag", "v-followed"]);
    let out = rgit_at(&src, &dest, &["push", "origin"]);
    assert_success("push with follow-tags", &out);
    assert!(
        ls_remote(&src, &bare, "refs/tags/v-followed").contains("refs/tags/v-followed"),
        "followed tag missing on remote"
    );

    // Deleting a branch removes the remote ref and the tracking ref.
    assert!(ls_remote(&src, &bare, "refs/heads/feature").contains("refs/heads/feature"));
    let out = rgit_at(&src, &dest, &["push", "origin", "--delete", "feature"]);
    assert_success("push --delete", &out);
    assert_eq!(ls_remote(&src, &bare, "refs/heads/feature"), "");
    let branches = git_ok_at(&src, &dest, &["branch", "-r"]);
    assert!(!branches.contains("origin/feature"), "{branches}");
}

#[test]
fn push_dry_run_changes_nothing() {
    let src = make_source();
    let bare = make_bare(&src);
    let dest = src.root().join("clone");
    clone_ok(&src, bare.to_str().unwrap(), &dest, &[]);
    rgit_ok_at(&src, &dest, &["checkout", "-b", "topic"]);
    std::fs::write(dest.join("t.txt"), "t\n").unwrap();
    rgit_ok_at(&src, &dest, &["add", "."]);
    rgit_ok_at(&src, &dest, &["commit", "-m", "topic"]);

    let out = rgit_at(&src, &dest, &["push", "--dry-run", "origin", "topic"]);
    assert_success("push --dry-run", &out);
    assert_eq!(ls_remote(&src, &bare, "refs/heads/topic"), "");
}

#[test]
fn push_default_simple_refuses_mismatched_upstream() {
    let src = make_source();
    let bare = make_bare(&src);
    let dest = src.root().join("clone");
    clone_ok(&src, bare.to_str().unwrap(), &dest, &[]);

    git_ok_at(&src, &dest, &["checkout", "-b", "work"]);
    git_ok_at(&src, &dest, &["config", "branch.work.remote", "origin"]);
    git_ok_at(
        &src,
        &dest,
        &["config", "branch.work.merge", "refs/heads/main"],
    );
    std::fs::write(dest.join("w.txt"), "w\n").unwrap();
    rgit_ok_at(&src, &dest, &["add", "."]);
    rgit_ok_at(&src, &dest, &["commit", "-m", "work"]);

    let out = rgit_at(&src, &dest, &["push", "origin"]);
    assert_failure("simple push.default must refuse mismatched upstream", &out);
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(combined.contains("simple"), "output: {combined}");
    assert_eq!(ls_remote(&src, &bare, "refs/heads/work"), "");
}

// ------------------------------------------------------ git daemon tests
//
// `rgit remote show` (queried), `prune`, and `set-head --auto` against
// a native non-local transport: a loopback `git daemon` (`git://`)
// serving the bare fixture on an ephemeral port. No credentials and
// no external network are involved.

/// A `git daemon` serving `base_path` on loopback. The daemon forks
/// away from the spawned `git` process, so shutdown signals the pid
/// from its `--pid-file` (plus the spawned child, if it is still
/// around); the daemon is stopped when this is dropped.
struct GitDaemon {
    child: Child,
    /// Pid of the forked daemon, captured at startup (the pid file
    /// itself lives in a tempdir that may be deleted before Drop).
    pid: Option<u32>,
    port: u16,
}

impl GitDaemon {
    fn url(&self) -> String {
        format!("git://127.0.0.1:{}/remote.git", self.port)
    }

    fn shutdown(&mut self) {
        if let Some(pid) = self.pid.take() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for GitDaemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn start_git_daemon(repo: &TestRepo, base_path: &Path) -> GitDaemon {
    for _attempt in 0..8 {
        // Reserve-then-release an ephemeral port for the daemon.
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let pid_file = base_path.join(format!("git-daemon-{port}.pid"));
        let mut child = Command::new("git")
            .args([
                "daemon",
                "--export-all",
                "--reuseaddr",
                "--listen=127.0.0.1",
                &format!("--port={port}"),
                &format!("--base-path={}", base_path.display()),
                &format!("--pid-file={}", pid_file.display()),
            ])
            .env("HOME", home(repo))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn git daemon");
        // Wait until the daemon accepts connections (or dies, e.g.
        // because the released port was grabbed in between).
        for _ in 0..100 {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                // Capture the daemon pid for shutdown; the pid file
                // is written right after the daemon starts listening.
                let mut pid = None;
                for _ in 0..50 {
                    if let Ok(contents) = std::fs::read_to_string(&pid_file)
                        && let Ok(parsed) = contents.trim().parse::<u32>()
                    {
                        pid = Some(parsed);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                return GitDaemon { child, pid, port };
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // The daemon forks away from `child`; signal its pid too.
        if let Ok(contents) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = contents.trim().parse::<u32>()
        {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    panic!("could not start git daemon serving {}", base_path.display())
}

/// Source + bare remote served over `git://`, with one rgit clone and
/// one system-git clone of it (both taken before any mutation, so
/// they start from identical tracking refs).
struct DaemonFixture {
    src: TestRepo,
    bare: PathBuf,
    rgit_clone: PathBuf,
    git_clone: PathBuf,
    daemon: Option<GitDaemon>,
}

fn daemon_fixture() -> DaemonFixture {
    let src = make_source();
    let bare = make_bare(&src);
    let daemon = start_git_daemon(&src, src.root());
    let url = daemon.url();
    let rgit_clone = src.root().join("clone-rgit");
    clone_ok(&src, &url, &rgit_clone, &[]);
    let git_clone = src.root().join("clone-git");
    let out = git_at(&src, src.root(), &["clone", &url, git_clone.to_str().unwrap()]);
    assert_success("git clone over git:// (oracle clone)", &out);
    DaemonFixture {
        src,
        bare,
        rgit_clone,
        git_clone,
        daemon: Some(daemon),
    }
}

/// Advance `main`, add `brandnew` at the same tip, and delete
/// `feature` on the bare remote — all via system git pushes from the
/// source repository, so neither clone sees the changes until it
/// queries the remote.
fn mutate_bare(fixture: &DaemonFixture) {
    let src = &fixture.src;
    src.write("f.txt", "one\ntwo\nthree\n");
    src.git_ok(&["add", "."]);
    src.git_ok(&["commit", "-m", "three"]);
    src.git_ok(&["checkout", "-b", "brandnew"]);
    let bare_str = fixture.bare.to_str().unwrap();
    let out = git_at(
        src,
        src.path(),
        &["push", "-q", bare_str, "main", "brandnew", ":refs/heads/feature"],
    );
    assert_success("mutate bare remote", &out);
}

#[test]
fn remote_show_prune_set_head_over_git_daemon() {
    let fixture = daemon_fixture();
    let src = &fixture.src;

    // Sanity: both clones start with the same tracking refs and HEAD.
    for clone in [&fixture.rgit_clone, &fixture.git_clone] {
        assert_eq!(
            git_ok_at(src, clone, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
            "refs/remotes/origin/main"
        );
        assert!(
            git_ok_at(src, clone, &["branch", "-r"]).contains("origin/feature"),
            "pre-mutation tracking refs missing in {}",
            clone.display()
        );
    }

    mutate_bare(&fixture);

    // Queried `show` uses live refs: brandnew is new, feature is
    // stale, main is tracked, HEAD and push states are resolved.
    let git_show = git_at(src, &fixture.git_clone, &["remote", "show", "origin"]);
    assert_success("git remote show origin over git://", &git_show);
    let rgit_show = rgit_at(src, &fixture.rgit_clone, &["remote", "show", "origin"]);
    assert_success("rgit remote show origin over git://", &rgit_show);
    assert_same(
        "remote show origin over git://",
        &stdout(&git_show),
        &stdout(&rgit_show),
    );
    assert!(
        stdout(&rgit_show).contains("brandnew"),
        "show output: {}",
        stdout(&rgit_show)
    );
    // Querying must not update local tracking refs.
    assert!(
        git_ok_at(src, &fixture.rgit_clone, &["branch", "-r"]).contains("origin/feature"),
        "remote show must not prune or fetch"
    );

    // `-n` stays a purely local snapshot on both sides.
    let git_show_n = git_at(src, &fixture.git_clone, &["remote", "show", "-n", "origin"]);
    let rgit_show_n = rgit_at(src, &fixture.rgit_clone, &["remote", "show", "-n", "origin"]);
    assert_success("git remote show -n over git://", &git_show_n);
    assert_success("rgit remote show -n over git://", &rgit_show_n);
    assert_same(
        "remote show -n origin over git://",
        &stdout(&git_show_n),
        &stdout(&rgit_show_n),
    );
    assert!(
        stdout(&rgit_show_n).contains("(not queried)"),
        "show -n output: {}",
        stdout(&rgit_show_n)
    );

    // Prune dry-run/query uses the live refs but deletes nothing.
    for args in [
        &["remote", "prune", "-n", "origin"][..],
        &["remote", "prune", "--dry-run", "origin"][..],
    ] {
        let git_prune = git_at(src, &fixture.git_clone, args);
        let rgit_prune = rgit_at(src, &fixture.rgit_clone, args);
        assert_success("git remote prune dry-run over git://", &git_prune);
        assert_success("rgit remote prune dry-run over git://", &rgit_prune);
        assert_same(
            &format!("remote {} over git://", args.join(" ")),
            &stdout(&git_prune),
            &stdout(&rgit_prune),
        );
    }
    assert!(
        git_ok_at(src, &fixture.rgit_clone, &["branch", "-r"]).contains("origin/feature"),
        "prune dry-run must not delete refs"
    );

    // Real prune removes exactly the stale tracking ref, identically.
    let git_prune = git_at(src, &fixture.git_clone, &["remote", "prune", "origin"]);
    let rgit_prune = rgit_at(src, &fixture.rgit_clone, &["remote", "prune", "origin"]);
    assert_success("git remote prune origin over git://", &git_prune);
    assert_success("rgit remote prune origin over git://", &rgit_prune);
    assert_same(
        "remote prune origin over git://",
        &stdout(&git_prune),
        &stdout(&rgit_prune),
    );
    assert_same(
        "tracking refs after prune over git://",
        &git_ok_at(src, &fixture.git_clone, &["for-each-ref"]),
        &git_ok_at(src, &fixture.rgit_clone, &["for-each-ref"]),
    );
    assert!(
        !git_ok_at(src, &fixture.rgit_clone, &["branch", "-r"]).contains("origin/feature"),
        "stale tracking ref must be pruned"
    );

    // `set-head --auto` follows the live remote HEAD symref (main).
    for clone in [&fixture.rgit_clone, &fixture.git_clone] {
        git_ok_at(
            src,
            clone,
            &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"],
        );
    }
    let git_set_head = git_at(src, &fixture.git_clone, &["remote", "set-head", "origin", "--auto"]);
    let rgit_set_head = rgit_at(src, &fixture.rgit_clone, &["remote", "set-head", "origin", "--auto"]);
    assert_success("git remote set-head --auto over git://", &git_set_head);
    assert_success("rgit remote set-head --auto over git://", &rgit_set_head);
    assert_same(
        "remote set-head --auto over git://",
        &common::normalize_remote_messages(&stdout(&git_set_head)),
        &common::normalize_remote_messages(&stdout(&rgit_set_head)),
    );
    assert_same(
        "origin/HEAD after set-head --auto over git://",
        &git_ok_at(src, &fixture.git_clone, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        &git_ok_at(src, &fixture.rgit_clone, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
    );

    // Point the remote HEAD at a branch that has no local tracking
    // ref yet: like Git, --auto then refuses with "Not a valid ref".
    git_ok_at(
        src,
        src.root(),
        &[
            "--git-dir",
            fixture.bare.to_str().unwrap(),
            "symbolic-ref",
            "HEAD",
            "refs/heads/brandnew",
        ],
    );
    let git_auto = git_at(src, &fixture.git_clone, &["remote", "set-head", "origin", "--auto"]);
    let rgit_auto = rgit_at(src, &fixture.rgit_clone, &["remote", "set-head", "origin", "--auto"]);
    assert_failure("git set-head --auto to unfetched branch", &git_auto);
    assert_failure("rgit set-head --auto to unfetched branch", &rgit_auto);
    assert!(
        stderr(&rgit_auto).contains("Not a valid ref: refs/remotes/origin/brandnew"),
        "rgit set-head stderr: {}",
        stderr(&rgit_auto)
    );
    assert_same(
        "set-head --auto unfetched-branch stderr",
        &stderr(&git_auto),
        &stderr(&rgit_auto),
    );
}

#[test]
fn remote_set_head_auto_uses_live_oid_when_head_detached() {
    let fixture = daemon_fixture();
    let src = &fixture.src;

    // Detach the bare remote's HEAD at the (unique) feature tip: no
    // symref to read, so the guess must fall back to oid matching.
    let feature_tip = src.git_ok(&["rev-parse", "refs/heads/feature"]);
    git_ok_at(
        src,
        src.root(),
        &[
            "--git-dir",
            fixture.bare.to_str().unwrap(),
            "update-ref",
            "--no-deref",
            "HEAD",
            &feature_tip,
        ],
    );
    git_ok_at(
        src,
        &fixture.rgit_clone,
        &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"],
    );

    let out = rgit_at(src, &fixture.rgit_clone, &["remote", "set-head", "origin", "--auto"]);
    assert_success("rgit remote set-head --auto (detached remote HEAD)", &out);
    assert!(
        stdout(&out).contains("origin/HEAD set to feature"),
        "set-head output: {}",
        stdout(&out)
    );
    assert_eq!(
        git_ok_at(src, &fixture.rgit_clone, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/feature"
    );
}

#[test]
fn remote_set_head_auto_rejects_ambiguous_detached_head() {
    let fixture = daemon_fixture();
    let src = &fixture.src;

    // Another branch at the main tip makes a detached remote HEAD at
    // that tip ambiguous.
    src.git_ok(&["branch", "another", "main"]);
    let bare_str = fixture.bare.to_str().unwrap();
    let out = git_at(src, src.path(), &["push", "-q", bare_str, "another"]);
    assert_success("push another branch at main tip", &out);
    let main_tip = src.git_ok(&["rev-parse", "refs/heads/main"]);
    git_ok_at(
        src,
        src.root(),
        &[
            "--git-dir",
            bare_str,
            "update-ref",
            "--no-deref",
            "HEAD",
            &main_tip,
        ],
    );
    git_ok_at(
        src,
        &fixture.rgit_clone,
        &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"],
    );

    let git_out = git_at(src, &fixture.git_clone, &["remote", "set-head", "origin", "--auto"]);
    // The oracle clone needs the same starting point; its HEAD symref
    // is irrelevant to --auto (it queries the remote), so run it
    // there and compare the advice.
    let rgit_out = rgit_at(src, &fixture.rgit_clone, &["remote", "set-head", "origin", "--auto"]);
    assert_failure("git set-head --auto ambiguous remote HEAD", &git_out);
    assert_failure("rgit set-head --auto ambiguous remote HEAD", &rgit_out);
    let rgit_err = stderr(&rgit_out);
    assert!(
        rgit_err.contains("Multiple remote HEAD branches"),
        "rgit set-head stderr: {rgit_err}"
    );
    for branch in ["main", "another"] {
        assert!(
            rgit_err.contains(&format!("git remote set-head origin {branch}")),
            "advice for {branch} missing: {rgit_err}"
        );
    }
    assert_same(
        "set-head --auto ambiguous stderr",
        &stderr(&git_out),
        &rgit_err,
    );
}

#[test]
fn remote_queries_fail_loudly_when_daemon_unreachable() {
    let mut fixture = daemon_fixture();
    // Kill the daemon: the clone's origin is now unreachable.
    drop(fixture.daemon.take());
    let src = &fixture.src;
    let clone = &fixture.rgit_clone;

    // Queried show/prune/set-head fail with a useful error instead
    // of presenting cached tracking refs as live state...
    for args in [
        &["remote", "show", "origin"][..],
        &["remote", "prune", "origin"][..],
        &["remote", "prune", "-n", "origin"][..],
        &["remote", "set-head", "origin", "--auto"][..],
    ] {
        let out = rgit_at(src, clone, args);
        assert_failure(&format!("rgit {} (daemon down)", args.join(" ")), &out);
        assert!(
            stderr(&out).contains("failed to query remote 'origin'"),
            "{:?} stderr: {}",
            args,
            stderr(&out)
        );
    }

    // ...while `show -n` remains a purely local operation, and no
    // tracking refs were touched by the failed queries.
    let out = rgit_at(src, clone, &["remote", "show", "-n", "origin"]);
    assert_success("rgit remote show -n (daemon down)", &out);
    assert!(
        stdout(&out).contains("HEAD branch: (not queried)"),
        "show -n output: {}",
        stdout(&out)
    );
    assert!(
        git_ok_at(src, clone, &["branch", "-r"]).contains("origin/feature"),
        "failed queries must not delete tracking refs"
    );
}
