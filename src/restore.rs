//! `rgit restore` - restore worktree and index contents for pathspecs.
//!
//! Supported surface: `--source/-s`, `--staged/-S`, `--worktree/-W`, `--`,
//! exact paths and directory prefixes. Glob pathspec magic, `--patch`,
//! `--ours/--theirs`, and unmerged-index restoration are deliberately refused
//! or unsupported.

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

const USAGE: &str = "usage: rgit restore [--source=<revision>] [--staged] [--worktree] [--] <pathspec>...";

#[derive(Debug, Default)]
struct Options {
    source: Option<String>,
    staged: bool,
    worktree: bool,
    paths: Vec<String>,
}

type EntryMap = BTreeMap<Vec<u8>, crate::checkout::EntryInfo>;

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let Some(workdir) = repo.workdir().map(|path| path.to_owned()) else {
        bail!("this operation must be run in a work tree");
    };

    let mut index = crate::index::open_or_empty(&repo)?;
    if index
        .entries()
        .iter()
        .any(|entry| entry.stage() != gix::index::entry::Stage::Unconflicted)
    {
        bail!("you have unresolved conflicts; finish the merge first");
    }
    let current_map = index_entry_map(&index);
    let prefix = crate::index::current_prefix(&repo);
    let specs = normalize_pathspecs(&options.paths, &prefix)?;

    let staged_source = if options.staged || options.source.is_some() {
        let spec = options.source.as_deref().unwrap_or("HEAD");
        Some(tree_entry_map(&repo, spec)?)
    } else {
        None
    };
    let worktree_source = if let Some(source) = &staged_source {
        source.clone()
    } else {
        current_map.clone()
    };

    // Git's pathspec validation is operation-dependent: worktree restoration
    // normally knows the index, while staged/explicit-source restoration can
    // also name paths present only in the source tree. Use the union here so
    // removal cases (for example unstaging an added file) are accepted.
    let mut known = current_map.keys().cloned().collect::<Vec<_>>();
    known.extend(worktree_source.keys().cloned());
    if let Some(source) = &staged_source {
        known.extend(source.keys().cloned());
    }
    for (spec, original) in &specs {
        if !known.iter().any(|path| pathspec_matches(path, spec)) {
            bail!("error: pathspec '{original}' did not match any file(s) known to git");
        }
    }

    let mut index_changed = false;
    if options.staged {
        let source = staged_source.as_ref().expect("staged source exists");
        let mut paths = current_map.keys().cloned().collect::<Vec<_>>();
        paths.extend(source.keys().cloned());
        paths.sort();
        paths.dedup();
        for path in paths {
            if !matches_any(&path, &specs) {
                continue;
            }
            match source.get(&path) {
                Some(entry) => {
                    let stat = stat_for_target_entry(&workdir, &path, entry);
                    crate::index::upsert_entry(
                        &mut index,
                        path.as_slice().as_bstr(),
                        entry.id,
                        entry.mode,
                        stat,
                    );
                    index_changed = true;
                }
                None => {
                    index_changed |= crate::index::remove_entry(&mut index, path.as_slice().as_bstr());
                }
            }
        }
    }

    if options.worktree {
        let mut paths = current_map.keys().cloned().collect::<Vec<_>>();
        paths.extend(worktree_source.keys().cloned());
        paths.sort();
        paths.dedup();

        let mut removals = Vec::new();
        let mut writes = Vec::new();
        for path in paths {
            if !matches_any(&path, &specs) {
                continue;
            }
            match worktree_source.get(&path) {
                Some(entry) => writes.push((path, entry.clone())),
                // A missing source entry is a deletion when an explicit source
                // or `--staged` selected a tree. For the default index source
                // such a path cannot have matched validation unless it was in
                // the index, so this case is not reached for plain restore.
                None if options.source.is_some() || options.staged => removals.push(path),
                None => {}
            }
        }

        for path in &removals {
            let full = workdir.join(path_bytes_to_path(path));
            let old = current_map.get(path);
            crate::checkout::remove_worktree_path(&full, old)?;
            crate::checkout::prune_empty_parents(&workdir, full.parent());
        }
        for (path, entry) in &writes {
            let full = workdir.join(path_bytes_to_path(path));
            crate::checkout::write_worktree_entry(&repo, &full, entry)?;
            // Refresh stat data when the index already contains the same entry
            // (the common plain `restore <path>` case). This is stat metadata
            // only; it does not change the staged object id.
            let index_entry = crate::index::index_entry_map(&index);
            if index_entry
                .get(path)
                .is_some_and(|(id, mode)| *id == entry.id && *mode == entry.mode)
            {
                let stat = crate::index::stat_for_path(&full)?;
                crate::index::upsert_entry(
                    &mut index,
                    path.as_slice().as_bstr(),
                    entry.id,
                    entry.mode,
                    stat,
                );
                index_changed = true;
            }
        }
    }

    if index_changed {
        crate::index::write_index(&mut index)?;
    }
    Ok(())
}

fn parse_args(args: Vec<OsString>) -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut paths = Vec::new();
    let mut end_options = false;
    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let arg = raw
            .into_string()
            .map_err(|_| anyhow::anyhow!("argument is not valid UTF-8"))?;
        if end_options {
            paths.push(arg);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--" => end_options = true,
            "-S" | "--staged" => options.staged = true,
            "-W" | "--worktree" => options.worktree = true,
            "-s" | "--source" => {
                let Some(value) = iter.next() else {
                    bail!("option `{arg}` requires a value\n\n{USAGE}");
                };
                options.source = Some(
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("source is not valid UTF-8"))?,
                );
            }
            _ if arg.starts_with("--source=") => {
                options.source = Some(arg.trim_start_matches("--source=").to_owned());
            }
            _ if arg.starts_with('-') => bail!("unknown option `{arg}`\n\n{USAGE}"),
            _ => paths.push(arg),
        }
    }
    if paths.is_empty() {
        bail!("you must specify at least one pathspec\n\n{USAGE}");
    }
    if !options.staged && !options.worktree {
        options.worktree = true;
    }
    options.paths = paths;
    Ok(Some(options))
}

fn tree_entry_map(repo: &gix::Repository, spec: &str) -> Result<EntryMap> {
    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("invalid reference: {spec}"))?;
    let object = repo.find_object(id).context("failed to read revision object")?;
    let tree = object
        .peel_to_tree()
        .with_context(|| format!("reference is not a tree-ish: {spec}"))?;
    Ok(index_entry_map(&repo.index_from_tree(&tree.id)?))
}

fn index_entry_map(index: &gix::index::File) -> EntryMap {
    let mut map = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            continue;
        }
        map.insert(
            entry.path(index).to_vec(),
            crate::checkout::EntryInfo {
                id: entry.id,
                mode: entry.mode,
            },
        );
    }
    map
}

fn normalize_pathspecs(args: &[String], prefix: &[u8]) -> Result<Vec<(Vec<u8>, String)>> {
    let mut out = Vec::new();
    for original in args {
        if original.contains('*') || original.contains('?') || original.contains('[') {
            bail!("glob pathspecs are not supported yet: '{original}'");
        }
        let mut text = original.as_str();
        if text.starts_with('/') || text.contains('\0') {
            bail!("unsupported pathspec '{original}'");
        }
        while let Some(rest) = text.strip_prefix("./") {
            text = rest;
        }
        while text.ends_with('/') && text != "/" {
            text = &text[..text.len() - 1];
        }
        if text.split('/').any(|part| part == "..") {
            bail!("unsupported pathspec '{original}'");
        }
        let mut path = Vec::new();
        if text == "." || text.is_empty() {
            path.extend_from_slice(prefix.strip_suffix(b"/").unwrap_or(prefix));
        } else {
            path.extend_from_slice(prefix);
            path.extend_from_slice(text.as_bytes());
        }
        out.push((path, original.clone()));
    }
    Ok(out)
}

fn pathspec_matches(path: &[u8], spec: &[u8]) -> bool {
    spec.is_empty()
        || path == spec
        || (path.len() > spec.len() && path.starts_with(spec) && path[spec.len()] == b'/')
}

fn matches_any(path: &[u8], specs: &[(Vec<u8>, String)]) -> bool {
    specs.iter().any(|(spec, _)| pathspec_matches(path, spec))
}

fn stat_for_target_entry(
    workdir: &std::path::Path,
    path: &[u8],
    entry: &crate::checkout::EntryInfo,
) -> gix::index::entry::Stat {
    if crate::index::worktree_entry_matches(workdir, path, entry.id, entry.mode) {
        let full = workdir.join(path_bytes_to_path(path));
        if let Ok(stat) = crate::index::stat_for_path(&full) {
            return stat;
        }
    }
    gix::index::entry::Stat::default()
}

fn path_bytes_to_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_restore_modes() {
        let parsed = parse_args(args(&["--staged", "--worktree", "--source", "HEAD~1", "f"]))
            .unwrap()
            .unwrap();
        assert!(parsed.staged);
        assert!(parsed.worktree);
        assert_eq!(parsed.source.as_deref(), Some("HEAD~1"));
        assert_eq!(parsed.paths, vec!["f".to_owned()]);

        let parsed = parse_args(args(&["-S", "f"])).unwrap().unwrap();
        assert!(parsed.staged);
        assert!(!parsed.worktree);
    }

    #[test]
    fn defaults_to_worktree() {
        let parsed = parse_args(args(&["f"])).unwrap().unwrap();
        assert!(parsed.worktree);
        assert!(!parsed.staged);
    }

    #[test]
    fn requires_a_pathspec() {
        assert!(parse_args(args(&[])).is_err());
    }
}
