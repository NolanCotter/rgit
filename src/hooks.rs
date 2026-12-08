//! Git hook discovery and execution.
//!
//! Hooks are user programs. They are executed directly (with a shell fallback
//! for scripts without a shebang), never parsed or reimplemented by rgit.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Run hook `name` with `args`, returning `Ok(false)` when no executable hook
/// exists. Hook stdout/stderr are inherited so users see exactly what their
/// hook prints. A nonzero exit status is an error and aborts the operation.
pub fn run(repo: &gix::Repository, name: &str, args: &[OsString]) -> Result<bool> {
    let Some(path) = hook_path(repo, name)? else {
        return Ok(false);
    };
    if !is_executable(&path) {
        return Ok(false);
    }

    let cwd = repo
        .workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| repo.current_dir().to_path_buf());
    let index_file = display_path(repo.index_path().as_path(), &cwd);

    let mut command = Command::new(&path);
    command
        .args(args)
        .current_dir(&cwd)
        .env("GIT_INDEX_FILE", index_file)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let status = match command.status() {
        Ok(status) => status,
        Err(err) if is_exec_format_error(&err) => {
            // Git falls back to a shell for hook scripts that lack a shebang.
            let mut shell = Command::new("/bin/sh");
            shell
                .arg(&path)
                .args(args)
                .current_dir(&cwd)
                .env(
                    "GIT_INDEX_FILE",
                    display_path(repo.index_path().as_path(), &cwd),
                )
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            shell
                .status()
                .with_context(|| format!("failed to execute {name} hook with /bin/sh"))?
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to execute {name} hook at {}", path.display()));
        }
    };

    if !status.success() {
        bail!("{name} hook exited with status {status}");
    }
    Ok(true)
}

/// Return the candidate path for `name`, honoring `core.hooksPath` and linked
/// worktrees. Missing hook files produce `None`.
fn hook_path(repo: &gix::Repository, name: &str) -> Result<Option<PathBuf>> {
    let configured = repo.config_snapshot().trusted_path("core.hooksPath")?;
    let hooks_dir = if let Some(path) = configured {
        if path.is_absolute() {
            path
        } else if let Some(workdir) = repo.workdir() {
            workdir.join(path)
        } else {
            repo.current_dir().join(path)
        }
    } else {
        anchor(repo, repo.common_dir()).join("hooks")
    };
    let path = hooks_dir.join(name);
    Ok(path.is_file().then_some(path))
}

fn anchor(repo: &gix::Repository, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.current_dir().join(path)
    }
}

fn display_path(path: &Path, cwd: &Path) -> OsString {
    path.strip_prefix(cwd)
        .unwrap_or(path)
        .as_os_str()
        .to_os_string()
}

fn is_exec_format_error(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        // ENOEXEC is stable across the Unix platforms rgit targets.
        err.raw_os_error() == Some(8)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Make a repository path relative to the hook working directory when possible.
pub fn hook_arg_path(path: &Path, repo: &gix::Repository) -> OsString {
    let cwd = repo
        .workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| repo.current_dir().to_path_buf());
    display_path(path, &cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_path_prefers_repository_relative_paths() {
        let cwd = Path::new("/tmp/repo");
        assert_eq!(
            display_path(Path::new("/tmp/repo/.git/index"), cwd),
            OsString::from(".git/index")
        );
        assert_eq!(
            display_path(Path::new("/elsewhere/index"), cwd),
            OsString::from("/elsewhere/index")
        );
    }
}
