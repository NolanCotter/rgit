//! `rgit rm` and `rgit mv` - remove and rename tracked files.
//!
//! `rm` refuses to remove files with staged or unstaged changes unless `-f`
//! is given; `--cached` removes only the index entry. Directories require
//! `-r`. `mv` renames tracked files (or whole tracked directories) in both
//! the worktree and the index. Submodule worktree contents are never deleted
//! by `rm` (the index entry is removed, the directory is left alone).

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;
use std::ffi::OsString;
use std::io::Write;

const RM_USAGE: &str = "usage: rgit rm [-f] [--cached] [-r] <path>...";
const MV_USAGE: &str = "usage: rgit mv [-f] <source> [<source>...] <destination>";

fn path_bytes(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn full_workdir_path(workdir: &std::path::Path, path: &[u8]) -> std::path::PathBuf {
    workdir.join(path_bytes(path))
}

fn normalise(spec: &str) -> Vec<u8> {
    let trimmed = spec.trim_end_matches('/');
    trimmed.replace('\\', "/").into_bytes()
}

pub fn run_rm(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_rm_args(&args)? else {
        println!("{RM_USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;
    let prefix = crate::index::current_prefix(&repo);
    let spec_list: Vec<Vec<u8>> = options
        .paths
        .iter()
        .map(|p| {
            if p.is_empty() {
                prefix.clone()
            } else if prefix.is_empty() {
                p.clone()
            } else {
                let mut next = prefix.clone();
                next.extend_from_slice(p);
                next
            }
        })
        .collect();

    let mut index = crate::index::open_or_empty(&repo)?;
    let index_map = crate::index::index_entry_map(&index);
    let head_map = crate::index::head_entry_map(&repo)?;

    let mut removals: Vec<Vec<u8>> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for spec in &spec_list {
        let exact = index_map.get(spec).map(|_| vec![spec.clone()]);
        let beneath: Vec<Vec<u8>> = index_map
            .keys()
            .filter(|k| {
                k.len() > spec.len() && &k[..spec.len()] == spec.as_slice() && k[spec.len()] == b'/'
            })
            .cloned()
            .collect();
        if exact.is_none() && beneath.is_empty() {
            errors.push(format!(
                "fatal: pathspec '{}' did not match any files",
                path_bytes(spec)
            ));
            continue;
        }
        if exact.is_none() && !options.recursive {
            errors.push(format!(
                "fatal: '{}' is a directory, use --recursive to delete it",
                path_bytes(spec)
            ));
            continue;
        }
        let mut matched = exact.unwrap_or_default();
        matched.extend(beneath);
        for path in matched {
            if !removals.contains(&path) {
                removals.push(path);
            }
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }

    if !options.force {
        let mut dirty: Vec<String> = Vec::new();
        for path in &removals {
            let (id, mode) = index_map[path.as_slice()];
            let staged_dirty = match head_map.get(path.as_slice()) {
                Some((head_id, head_mode)) => *head_id != id || *head_mode != mode,
                None => false, // newly added file: rm is the undo
            };
            let worktree_dirty = !options.cached
                && !crate::index::worktree_entry_matches(&workdir, path, id, mode);
            if staged_dirty || worktree_dirty {
                dirty.push(path_bytes(path));
            }
        }
        if !dirty.is_empty() {
            bail!(
                "error: the following file has local changes:\n{}\n(use --cached to keep the file, or -f to force removal)",
                dirty.iter().map(|p| format!("\t{p}")).collect::<Vec<_>>().join("\n")
            );
        }
    }

    let mut stdout = std::io::stdout().lock();
    for path in &removals {
        let (_, mode) = index_map[path.as_slice()];
        crate::index::remove_entry(&mut index, path.as_slice().as_bstr());
        if !options.cached && mode != gix::index::entry::Mode::COMMIT {
            let full = full_workdir_path(&workdir, path);
            match full.symlink_metadata() {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    let _ = std::fs::remove_dir(&full);
                }
                Ok(_) => {
                    let _ = std::fs::remove_file(&full);
                }
                Err(_) => {}
            }
            prune_empty_parents(&workdir, full.parent());
        }
        writeln!(stdout, "rm '{}'", path_bytes(path))?;
    }
    crate::index::write_index(&mut index)?;
    Ok(())
}

struct RmOptions {
    force: bool,
    cached: bool,
    recursive: bool,
    paths: Vec<Vec<u8>>,
}

fn parse_rm_args(args: &[OsString]) -> Result<Option<RmOptions>> {
    let mut options = RmOptions {
        force: false,
        cached: false,
        recursive: false,
        paths: Vec::new(),
    };
    let mut parse_options = true;
    for raw in args {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "-f" | "--force" => options.force = true,
                "--cached" => options.cached = true,
                "-r" | "--recursive" => options.recursive = true,
                "--" => parse_options = false,
                _ => {
                    if arg.starts_with("--") {
                        bail!("unsupported rm argument `{arg}`\n\n{RM_USAGE}");
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        for ch in arg[1..].chars() {
                            match ch {
                                'f' => options.force = true,
                                'r' => options.recursive = true,
                                _ => bail!("unsupported rm flag `-{ch}`\n\n{RM_USAGE}"),
                            }
                        }
                        continue;
                    }
                    options.paths.push(normalise(&arg));
                }
            }
        } else {
            options.paths.push(normalise(&arg));
        }
    }
    if options.paths.is_empty() {
        bail!("{RM_USAGE}");
    }
    Ok(Some(options))
}

pub fn run_mv(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_mv_args(&args)? else {
        println!("{MV_USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;
    let prefix = crate::index::current_prefix(&repo);
    let prefixed = |spec: &[u8]| -> Vec<u8> {
        if prefix.is_empty() || spec.is_empty() {
            spec.to_vec()
        } else {
            let mut next = prefix.clone();
            next.extend_from_slice(spec);
            next
        }
    };

    let destination_raw = options
        .paths
        .last()
        .expect("at least two operands")
        .clone();
    let sources: Vec<Vec<u8>> = options.paths[..options.paths.len() - 1]
        .iter()
        .map(|p| prefixed(p))
        .collect();
    let destination = prefixed(&destination_raw);
    let dest_full = full_workdir_path(&workdir, &destination);
    let dest_is_dir = dest_full.is_dir();

    let mut index = crate::index::open_or_empty(&repo)?;
    let index_map = crate::index::index_entry_map(&index);

    // Plan every move before mutating anything.
    struct Move {
        old_path: Vec<u8>,
        new_path: Vec<u8>,
        root_old: Vec<u8>,
        root_new: Vec<u8>,
    }
    let mut moves: Vec<Move> = Vec::new();
    for source in &sources {
        let exact = index_map.contains_key(source.as_slice());
        let beneath: Vec<Vec<u8>> = index_map
            .keys()
            .filter(|k| {
                k.len() > source.len()
                    && &k[..source.len()] == source.as_slice()
                    && k[source.len()] == b'/'
            })
            .cloned()
            .collect();
        if !exact && beneath.is_empty() {
            bail!(
                "fatal: not under version control, source={}",
                path_bytes(source)
            );
        }
        let base_name: &[u8] = source.rsplit(|b| *b == b'/').next().unwrap_or(source.as_slice());
        let dest_root: Vec<u8> = if dest_is_dir {
            let mut next = destination.clone();
            next.push(b'/');
            next.extend_from_slice(base_name);
            next
        } else {
            destination.clone()
        };
        if exact && beneath.is_empty() {
            moves.push(Move {
                root_old: source.clone(),
                root_new: dest_root.clone(),
                old_path: source.clone(),
                new_path: dest_root,
            });
        } else {
            // Directory move (source may also be a file with a same-named
            // prefix impossible in a valid index, so this is a directory).
            for old in beneath {
                let mut next = dest_root.clone();
                next.extend_from_slice(&old[source.len()..]);
                moves.push(Move {
                    root_old: source.clone(),
                    root_new: dest_root.clone(),
                    old_path: old,
                    new_path: next,
                });
            }
        }
    }

    for mv in &moves {
        let tracked_dest = index_map.contains_key(mv.new_path.as_slice());
        let new_full = full_workdir_path(&workdir, &mv.new_path);
        let disk_dest = new_full.symlink_metadata().is_ok();
        if !options.force && (tracked_dest || disk_dest) {
            bail!(
                "fatal: destination '{}' already exists",
                path_bytes(&mv.new_path)
            );
        }
    }

    // Apply filesystem moves first (one rename per source root), then index.
    let mut renamed_roots: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for mv in &moves {
        let root_old = mv.root_old.clone();
        let root_new = mv.root_new.clone();
        if renamed_roots.contains(&(root_old.clone(), root_new.clone())) {
            continue;
        }
        renamed_roots.push((root_old.clone(), root_new.clone()));
        let old_full = full_workdir_path(&workdir, &root_old);
        let new_full = full_workdir_path(&workdir, &root_new);
        if let Some(parent) = new_full.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        if options.force && new_full.symlink_metadata().is_ok() {
            if new_full.is_dir() {
                let _ = std::fs::remove_dir_all(&new_full);
            } else {
                let _ = std::fs::remove_file(&new_full);
            }
        }
        std::fs::rename(&old_full, &new_full).with_context(|| {
            format!(
                "failed to move {} to {}",
                old_full.display(),
                new_full.display()
            )
        })?;
    }

    for mv in &moves {
        let (id, mode) = index_map[mv.old_path.as_slice()];
        crate::index::remove_entry(&mut index, mv.old_path.as_slice().as_bstr());
        if options.force {
            crate::index::remove_entry(&mut index, mv.new_path.as_slice().as_bstr());
        }
        let new_full = full_workdir_path(&workdir, &mv.new_path);
        let stat = crate::index::stat_for_path(&new_full)?;
        crate::index::upsert_entry(&mut index, mv.new_path.as_slice().as_bstr(), id, mode, stat);
    }
    crate::index::write_index(&mut index)?;
    Ok(())
}

struct MvOptions {
    force: bool,
    paths: Vec<Vec<u8>>,
}

fn parse_mv_args(args: &[OsString]) -> Result<Option<MvOptions>> {
    let mut options = MvOptions {
        force: false,
        paths: Vec::new(),
    };
    let mut parse_options = true;
    for raw in args {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "-f" | "--force" => options.force = true,
                "--" => parse_options = false,
                _ => {
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported mv argument `{arg}`\n\n{MV_USAGE}");
                    }
                    options.paths.push(normalise(&arg));
                }
            }
        } else {
            options.paths.push(normalise(&arg));
        }
    }
    if options.paths.len() < 2 {
        bail!("{MV_USAGE}");
    }
    Ok(Some(options))
}

fn prune_empty_parents(workdir: &std::path::Path, mut parent: Option<&std::path::Path>) {
    while let Some(dir) = parent {
        if dir == workdir {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        parent = dir.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_rm_and_mv_forms() {
        let opts = parse_rm_args(&args(&["-f", "--cached", "-r", "a.txt"])).unwrap().expect("opts");
        assert!(opts.force && opts.cached && opts.recursive);
        assert_eq!(opts.paths, [b"a.txt".to_vec()]);
        assert!(parse_rm_args(&args(&["-f"])).is_err());
        assert!(parse_rm_args(&args(&["--bogus", "a"])).is_err());

        let opts = parse_mv_args(&args(&["a.txt", "b.txt"])).unwrap().expect("opts");
        assert_eq!(opts.paths.len(), 2);
        assert!(parse_mv_args(&args(&["only-one"])).is_err());
        assert!(parse_mv_args(&args(&["--help"])).unwrap().is_none());
    }
}
