use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::PathBuf;

pub(crate) const USAGE: &str = "\
usage: rgit init [--bare] [--object-format=<format>] [<directory>]

Create an empty Git repository or reinitialize an existing one.

Arguments:
  <directory>  Where to create the repository (default: current directory)

Options:
  --bare       Create a bare repository (no working tree)
  --object-format=<format>  Object hash format: sha1 or sha256
  -h, --help   Show this help";

pub fn run(args: Vec<OsString>) -> Result<()> {
    let mut bare = false;
    let mut object_hash: Option<gix::hash::Kind> = None;
    let mut directory: Option<PathBuf> = None;
    let mut positional_only = false;

    for arg in args {
        if !positional_only {
            match arg.to_str() {
                Some("--") => {
                    positional_only = true;
                    continue;
                }
                Some("--bare") => {
                    bare = true;
                    continue;
                }
                Some("-h" | "--help") => {
                    println!("{USAGE}");
                    return Ok(());
                }
                Some(option) if option.starts_with("--object-format=") => {
                    object_hash = Some(match &option[16..] {
                        "sha1" => gix::hash::Kind::Sha1,
                        "sha256" => gix::hash::Kind::Sha256,
                        other => bail!("unknown object format `{other}`

{USAGE}"),
                    });
                    continue;
                }
                Some(option) if option.starts_with('-') && option != "-" => {
                    bail!("unknown option `{option}` for `rgit init`\n\n{USAGE}");
                }
                _ => {}
            }
        }
        if directory.is_some() {
            bail!("too many arguments for `rgit init`\n\n{USAGE}");
        }
        directory = Some(PathBuf::from(arg));
    }

    let directory = directory.unwrap_or_else(|| PathBuf::from("."));

    // gix deviates from git by defaulting to `main`; rgit targets git
    // compatibility, so use `master` unless the user explicitly configured
    // init.defaultBranch. API overrides have highest precedence in gix, hence
    // they must only be installed when no configured value exists.
    let open_options = gix::open::Options::default_for_level(gix::sec::Trust::Full);
    let has_configured_default_branch = gix::config(None, &open_options)
        .ok()
        .and_then(|config| config.string("init.defaultBranch"))
        .is_some();
    let open_options = if has_configured_default_branch {
        open_options
    } else {
        open_options.config_overrides(["init.defaultBranch=master"])
    };
    let kind = if bare {
        gix::create::Kind::Bare
    } else {
        gix::create::Kind::WithWorktree
    };
    let repo: gix::Repository = gix::ThreadSafeRepository::init_opts(
        &directory,
        kind,
        gix::create::Options {
            object_hash,
            ..Default::default()
        },
        open_options,
    )
    .map(Into::into)
    .with_context(|| {
        format!(
            "failed to initialize repository in `{}`",
            directory.display()
        )
    })?;

    println!(
        "Initialized empty Git repository in {}",
        std::path::absolute(repo.git_dir())
            .unwrap_or_else(|_| repo.git_dir().to_path_buf())
            .display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init(args: &[&str]) -> Result<()> {
        run(args.iter().map(OsString::from).collect())
    }

    #[test]
    fn creates_non_bare_repository_in_given_directory() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("repo");

        init(&[target.to_str().unwrap()]).unwrap();

        assert!(target.join(".git").is_dir());
        assert!(target.join(".git/HEAD").is_file());
    }

    #[test]
    fn creates_bare_repository_with_bare_flag() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("bare.git");

        init(&["--bare", target.to_str().unwrap()]).unwrap();

        assert!(target.join("HEAD").is_file());
        assert!(!target.join(".git").exists());
    }

    #[test]
    fn rejects_unknown_option() {
        let err = init(&["--nope"]).unwrap_err();

        assert!(err.to_string().contains("unknown option `--nope`"));
    }

    #[test]
    fn rejects_more_than_one_directory() {
        let err = init(&["one", "two"]).unwrap_err();

        assert!(err.to_string().contains("too many arguments"));
    }
}
