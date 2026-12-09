//! Shared helpers for rgit's integration tests.
//!
//! Contract for every test in this crate:
//!
//! * The binary under test comes from `CARGO_BIN_EXE_rgit`, so `cargo test` /
//!   `forge test` builds it first.
//! * System git is the *oracle*: rgit's behaviour is compared against it, and
//!   system git is also the *verifier* for repositories rgit wrote
//!   (`git fsck`, `git cat-file`, `git status`, `git ls-files`, `git ls-tree`).
//! * System git is never used to perform an operation that the test then
//!   attributes to rgit.
//! * Every command runs with an isolated HOME / global config and a fixed
//!   identity and date, so paired repositories are directly comparable.

#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub const AUTHOR_NAME: &str = "Rgit Test";
pub const AUTHOR_EMAIL: &str = "rgit-test@example.com";
/// Fixed timestamp so paired repositories produce comparable commits.
pub const FIXED_DATE: &str = "2005-04-07T22:13:13+0200";

/// Path to the rgit binary built for this integration-test run.
pub fn rgit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rgit")
}

fn command(
    program: impl AsRef<OsStr>,
    cwd: &Path,
    home: &Path,
    args: &[&str],
) -> (String, Command) {
    let label = program.as_ref().to_string_lossy().into_owned();
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .env("GIT_AUTHOR_DATE", FIXED_DATE)
        .env("GIT_COMMITTER_DATE", FIXED_DATE)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_COUNT");
    (label, cmd)
}

/// Run a program with the isolated environment used by every test.
pub fn run(program: impl AsRef<OsStr>, cwd: &Path, home: &Path, args: &[&str]) -> Output {
    let (label, mut cmd) = command(program, cwd, home, args);
    cmd.output()
        .unwrap_or_else(|err| panic!("failed to run `{label}` in {}: {err}", cwd.display()))
}

/// Run a program with binary stdin and the isolated environment used by tests.
pub fn run_input(
    program: impl AsRef<OsStr>,
    cwd: &Path,
    home: &Path,
    args: &[&str],
    input: &[u8],
) -> Output {
    let (label, mut cmd) = command(program, cwd, home, args);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("failed to run `{label}` in {}: {err}", cwd.display()));
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(input)
        .expect("write child stdin");
    child
        .wait_with_output()
        .unwrap_or_else(|err| panic!("failed to wait for `{label}`: {err}"))
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn assert_success(label: &str, out: &Output) {
    assert!(
        out.status.success(),
        "`{label}` failed with {status}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        status = out.status,
        stdout = stdout(out),
        stderr = stderr(out),
    );
}

pub fn assert_failure(label: &str, out: &Output) {
    assert!(
        !out.status.success(),
        "`{label}` unexpectedly succeeded\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        stdout = stdout(out),
        stderr = stderr(out),
    );
}

/// Compare a value produced by system git with the value rgit produced.
pub fn assert_same(what: &str, git: &str, rgit: &str) {
    if git != rgit {
        panic!("{what} differs from system git\n--- system git ---\n{git}\n--- rgit ---\n{rgit}");
    }
}

/// A scratch repository plus an isolated HOME for git/rgit config.
pub struct TestRepo {
    temp: tempfile::TempDir,
    work: PathBuf,
    home: PathBuf,
}

impl TestRepo {
    pub fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("rgit-test-")
            .tempdir()
            .expect("create temp dir");
        let work = temp.path().join("repo");
        let home = temp.path().join("home");
        fs::create_dir_all(&work).expect("create work dir");
        fs::create_dir_all(home.join(".config")).expect("create isolated config dir");
        fs::write(home.join(".gitconfig"), "").expect("write empty global config");
        Self { temp, work, home }
    }

    /// Root of the scratch area (contains `repo/` and `home/`).
    pub fn root(&self) -> &Path {
        self.temp.path()
    }

    /// The repository working directory.
    pub fn path(&self) -> &Path {
        &self.work
    }

    pub fn path_of(&self, rel: &str) -> PathBuf {
        self.work.join(rel)
    }

    pub fn try_git(&self, args: &[&str]) -> Output {
        run("git", &self.work, &self.home, args)
    }

    pub fn try_rgit(&self, args: &[&str]) -> Output {
        run(rgit_bin(), &self.work, &self.home, args)
    }

    pub fn try_git_in(&self, dir: &Path, args: &[&str]) -> Output {
        run("git", dir, &self.home, args)
    }

    pub fn try_rgit_in(&self, dir: &Path, args: &[&str]) -> Output {
        run(rgit_bin(), dir, &self.home, args)
    }

    /// Run system git with binary stdin.
    pub fn try_git_input(&self, args: &[&str], input: &[u8]) -> Output {
        run_input("git", &self.work, &self.home, args, input)
    }

    /// Run rgit with binary stdin.
    pub fn try_rgit_input(&self, args: &[&str], input: &[u8]) -> Output {
        run_input(rgit_bin(), &self.work, &self.home, args, input)
    }

    /// Run `rgit batch` with a binary command stream.
    pub fn try_rgit_batch(&self, input: &[u8]) -> Output {
        run_input(rgit_bin(), &self.work, &self.home, &["batch"], input)
    }

    /// Run system git and return its untrimmed stdout (panics on failure).
    pub fn git_out(&self, args: &[&str]) -> String {
        let out = self.try_git(args);
        assert_success(&format!("git {}", args.join(" ")), &out);
        stdout(&out)
    }

    /// Run rgit and return its untrimmed stdout (panics on failure).
    pub fn rgit_out(&self, args: &[&str]) -> String {
        let out = self.try_rgit(args);
        assert_success(&format!("rgit {}", args.join(" ")), &out);
        stdout(&out)
    }

    /// Run system git and return trimmed stdout.
    pub fn git_ok(&self, args: &[&str]) -> String {
        self.git_out(args).trim().to_string()
    }

    /// Run rgit and return trimmed stdout.
    pub fn rgit_ok(&self, args: &[&str]) -> String {
        self.rgit_out(args).trim().to_string()
    }

    /// Run system git in a subdirectory and return trimmed stdout.
    pub fn git_in_ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.try_git_in(dir, args);
        assert_success(&format!("git {}", args.join(" ")), &out);
        stdout(&out).trim().to_string()
    }

    pub fn write(&self, rel: &str, contents: impl AsRef<[u8]>) {
        let path = self.path_of(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent dir");
        }
        fs::write(&path, contents).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
    }

    #[cfg(unix)]
    pub fn write_exec(&self, rel: &str, contents: impl AsRef<[u8]>) {
        use std::os::unix::fs::PermissionsExt;
        self.write(rel, contents);
        let path = self.path_of(rel);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|err| panic!("chmod {}: {err}", path.display()));
    }

    #[cfg(unix)]
    pub fn symlink(&self, rel: &str, target: &str) {
        use std::os::unix::fs::symlink;
        let path = self.path_of(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create symlink parent dir");
        }
        symlink(target, &path)
            .unwrap_or_else(|err| panic!("symlink {} -> {target}: {err}", path.display()));
    }

    pub fn remove(&self, rel: &str) {
        let path = self.path_of(rel);
        if path.is_dir() {
            fs::remove_dir_all(&path).expect("remove fixture dir");
        } else {
            fs::remove_file(&path).expect("remove fixture file");
        }
    }

    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path_of(rel)).expect("read fixture file")
    }
}

/// Two repositories driven by the same fixture: one by system git, one by rgit.
pub struct Pair {
    pub git: TestRepo,
    pub rgit: TestRepo,
}

impl Pair {
    /// Create both repositories with their respective `init` and require that
    /// they agree on the default branch.
    pub fn new() -> Self {
        let git = TestRepo::new();
        let rgit = TestRepo::new();
        git.git_ok(&["init"]);
        rgit.rgit_ok(&["init"]);
        let git_branch = git.git_ok(&["symbolic-ref", "--short", "HEAD"]);
        let rgit_branch = rgit.git_ok(&["symbolic-ref", "--short", "HEAD"]);
        assert_same("default branch chosen by init", &git_branch, &rgit_branch);
        Self { git, rgit }
    }

    /// Apply the same fixture mutation to both repositories.
    pub fn both(&self, mut f: impl FnMut(&TestRepo)) {
        f(&self.git);
        f(&self.rgit);
    }

    /// Compare a system-git-visible property of both repositories.
    pub fn assert_parity(&self, what: &str, git_args: &[&str]) {
        assert_same(
            what,
            &self.git.git_out(git_args),
            &self.rgit.git_out(git_args),
        );
    }
}

/// Canonicalize remote-tracking messages whose wording (and punctuation)
/// changes between Git releases, so both tools can be compared on meaning.
/// Every other line is preserved verbatim.
pub fn normalize_remote_messages(text: &str) -> String {
    let trailing = text.ends_with('\n');
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("refs/") && trimmed.contains("dangling") {
            let ref_name = trimmed
                .split_whitespace()
                .next()
                .unwrap_or("refs")
                .trim_end_matches(',');
            out.push(format!("DANGLING {ref_name}"));
            continue;
        }
        if line.starts_with('\'') && line.contains("origin/HEAD") {
            // 'origin/HEAD' has changed from 'x' and now points to 'y'
            // 'origin/HEAD' is unchanged and points to 'y'
            // 'origin/HEAD' is now created and points to 'y'
            let target = line
                .split_whitespace()
                .last()
                .unwrap_or("")
                .trim_matches(|c| c == '\'' || c == '"');
            out.push(format!("origin/HEAD -> {target}"));
            continue;
        }
        if let Some(target) = line.strip_prefix("origin/HEAD set to ") {
            out.push(format!("origin/HEAD -> {target}"));
            continue;
        }
        out.push(line.to_owned());
    }
    let mut result = out.join("\n");
    if trailing {
        result.push('\n');
    }
    result
}
