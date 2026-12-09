//! Low-level commands: `ls-tree`, `hash-object`, `symbolic-ref`, `update-ref`.
//!
//! These are the script-facing plumbing commands. They are implemented
//! natively on top of `gix` and never shell out to system Git.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;

// ---------------------------------------------------------------- ls-tree --

const LSTREE_USAGE: &str = "usage: rgit ls-tree [-r] [-t] [-d] [-l] [--name-only|--object-only] [--full-tree] <tree-ish> [<path>...]";

#[derive(Default)]
struct LsTreeOptions {
    recurse: bool,
    show_trees: bool,
    trees_only: bool,
    long: bool,
    name_only: bool,
    object_only: bool,
    full_tree: bool,
    nul: bool,
}

struct TreeEntry {
    mode: u32,
    kind: &'static str,
    oid: gix::ObjectId,
    path: Vec<u8>,
}

pub fn run_lstree(args: Vec<OsString>) -> Result<()> {
    let mut options = LsTreeOptions::default();
    let mut operands: Vec<String> = Vec::new();
    let mut parse_options = true;
    for raw in &args {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => {
                    println!("{LSTREE_USAGE}");
                    return Ok(());
                }
                "--" => {
                    parse_options = false;
                    continue;
                }
                "--name-only" => {
                    options.name_only = true;
                    continue;
                }
                "--object-only" => {
                    options.object_only = true;
                    continue;
                }
                "--full-tree" => {
                    options.full_tree = true;
                    continue;
                }
                "-z" => {
                    options.nul = true;
                    continue;
                }
                _ if arg.starts_with('-') && arg.len() > 1 && !arg.starts_with("--") => {
                    for ch in arg[1..].chars() {
                        match ch {
                            'r' => options.recurse = true,
                            't' => options.show_trees = true,
                            'd' => options.trees_only = true,
                            'l' => options.long = true,
                            'z' => options.nul = true,
                            _ => bail!("unsupported ls-tree flag `-{ch}`\n\n{LSTREE_USAGE}"),
                        }
                    }
                    continue;
                }
                _ if arg.starts_with("--") => {
                    bail!("unsupported ls-tree argument `{arg}`\n\n{LSTREE_USAGE}");
                }
                _ => {}
            }
        }
        operands.push(arg.into_owned());
    }
    let Some(treeish) = operands.first() else {
        bail!("{LSTREE_USAGE}");
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    let prefix: Vec<u8> = if options.full_tree {
        Vec::new()
    } else {
        crate::index::current_prefix(&repo)
    };
    let mut specs: Vec<Vec<u8>> = operands[1..].iter().map(|p| normalise_spec(p)).collect();
    if !prefix.is_empty() {
        for spec in specs.iter_mut() {
            if spec.is_empty() {
                *spec = prefix.clone();
                spec.pop();
            } else {
                let mut next = prefix.clone();
                next.extend_from_slice(spec);
                *spec = next;
            }
        }
    }

    let tree_id = resolve_tree(&repo, treeish)?;
    let mut collected: Vec<TreeEntry> = Vec::new();
    let mut walk_prefix: Vec<u8> = Vec::new();
    walk_tree(&repo, tree_id, &mut walk_prefix, &mut collected)?;

    // A direct child of the listing root has one path separator per
    // separator in the prefix (e.g. `sub/b.txt` under prefix `sub/`).
    let base_depth = prefix.iter().filter(|b| **b == b'/').count();
    let path_matches = |path: &[u8]| -> bool {
        specs.is_empty()
            || specs.iter().any(|spec| {
                path == spec.as_slice()
                    || (path.len() > spec.len()
                        && &path[..spec.len()] == spec.as_slice()
                        && path[spec.len()] == b'/')
            })
    };
    let mut stdout = std::io::stdout().lock();
    for entry in collected {
        if !options.full_tree && !entry.path.starts_with(&prefix) {
            continue;
        }
        let depth = entry.path.iter().filter(|b| **b == b'/').count();
        if !options.recurse {
            // Direct children of the listing root only.
            if depth != base_depth || entry.path.len() <= prefix.len() {
                continue;
            }
        } else if options.trees_only {
            if entry.kind != "tree" {
                continue;
            }
        } else if !options.show_trees && entry.kind == "tree" {
            continue;
        }
        if !path_matches(&entry.path) {
            continue;
        }
        let display = if options.full_tree {
            entry.path.clone()
        } else {
            entry.path[prefix.len()..].to_vec()
        };
        let terminator = if options.nul { 0u8 } else { b'\n' };
        if options.object_only {
            stdout.write_all(entry.oid.to_string().as_bytes())?;
            stdout.write_all(&[terminator])?;
        } else if options.name_only {
            stdout.write_all(&display)?;
            stdout.write_all(&[terminator])?;
        } else if options.long {
            let size = if entry.kind == "blob" {
                repo.find_object(entry.oid)
                    .map(|o| o.data.len().to_string())
                    .unwrap_or_else(|_| "-".to_owned())
            } else {
                "-".to_owned()
            };
            writeln!(
                stdout,
                "{:06o} {} {} {:>7}\t{}",
                entry.mode,
                entry.kind,
                entry.oid,
                size,
                String::from_utf8_lossy(&display)
            )?;
        } else {
            writeln!(
                stdout,
                "{:06o} {} {}\t{}",
                entry.mode,
                entry.kind,
                entry.oid,
                String::from_utf8_lossy(&display)
            )?;
        }
    }
    Ok(())
}

fn normalise_spec(spec: &str) -> Vec<u8> {
    if spec == "." {
        return Vec::new();
    }
    spec.trim_end_matches('/').replace('\\', "/").into_bytes()
}

fn resolve_tree(repo: &gix::Repository, spec: &str) -> Result<gix::ObjectId> {
    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("invalid object name '{spec}'"))?;
    let object = repo.find_object(id)?;
    match object.kind {
        gix::object::Kind::Tree => Ok(id),
        _ => {
            let tree = object
                .peel_to_tree()
                .with_context(|| format!("not a tree object: {spec}"))?;
            Ok(tree.id)
        }
    }
}

fn walk_tree(
    repo: &gix::Repository,
    tree_id: gix::ObjectId,
    prefix: &mut Vec<u8>,
    out: &mut Vec<TreeEntry>,
) -> Result<()> {
    let object = repo.find_object(tree_id)?;
    let tree = gix_object::TreeRef::from_bytes(&object.data, gix::hash::Kind::Sha1)
        .context("corrupt tree object")?;
    for entry in tree.entries {
        let saved = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(entry.filename);
        let mode = u32::from(entry.mode.value());
        let kind = if entry.mode.is_tree() {
            "tree"
        } else if mode == 0o160000 {
            "commit"
        } else {
            "blob"
        };
        out.push(TreeEntry {
            mode,
            kind,
            oid: entry.oid.to_owned(),
            path: prefix.clone(),
        });
        if entry.mode.is_tree() {
            walk_tree(repo, entry.oid.to_owned(), prefix, out)?;
        }
        prefix.truncate(saved);
    }
    Ok(())
}

// ----------------------------------------------------------- hash-object --

const HASHOBJECT_USAGE: &str =
    "usage: rgit hash-object [-t <type>] [-w] [--stdin] [--stdin-paths] [--] <file>...";

pub fn run_hashobject(args: Vec<OsString>) -> Result<()> {
    let mut kind_name = "blob".to_owned();
    let mut write = false;
    let mut stdin = false;
    let mut stdin_paths = false;
    let mut files: Vec<String> = Vec::new();
    let mut parse_options = true;
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => {
                    println!("{HASHOBJECT_USAGE}");
                    return Ok(());
                }
                "--" => {
                    parse_options = false;
                    continue;
                }
                "-t" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow!("option `-t` requires a type"))?;
                    kind_name = value.to_string_lossy().into_owned();
                    continue;
                }
                "-w" => {
                    write = true;
                    continue;
                }
                "--stdin" => {
                    stdin = true;
                    continue;
                }
                "--stdin-paths" => {
                    stdin_paths = true;
                    continue;
                }
                _ if arg.starts_with("--") => {
                    bail!("unsupported hash-object argument `{arg}`\n\n{HASHOBJECT_USAGE}");
                }
                _ if arg.starts_with('-') && arg.len() > 1 => {
                    bail!("unsupported hash-object flag `{arg}`\n\n{HASHOBJECT_USAGE}");
                }
                _ => {}
            }
        }
        files.push(arg.into_owned());
    }

    let kind = match kind_name.as_str() {
        "blob" => gix::object::Kind::Blob,
        "tree" => gix::object::Kind::Tree,
        "commit" => gix::object::Kind::Commit,
        "tag" => gix::object::Kind::Tag,
        other => {
            eprintln!("fatal: invalid object type \"{other}\"");
            std::process::exit(128);
        }
    };
    let repo = if write {
        Some(gix::discover(".").context("failed to discover a Git repository")?)
    } else {
        None
    };
    if let Some(repo) = &repo {
        crate::repo_safety::ensure_supported_repository(repo)?;
    }

    let mut inputs: Vec<Vec<u8>> = Vec::new();
    if stdin {
        let mut buffer = Vec::new();
        std::io::stdin().read_to_end(&mut buffer)?;
        inputs.push(buffer);
    }
    if stdin_paths {
        let mut buffer = Vec::new();
        std::io::stdin().read_to_end(&mut buffer)?;
        for line in buffer.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let path = String::from_utf8_lossy(line).into_owned();
            inputs.push(read_hash_input(&path));
        }
    }
    for file in &files {
        inputs.push(read_hash_input(file));
    }
    if inputs.is_empty() {
        bail!("{HASHOBJECT_USAGE}");
    }

    for content in &inputs {
        // Git refuses to hash malformed structured objects.
        let valid = match kind {
            gix::object::Kind::Blob => true,
            gix::object::Kind::Tree => {
                gix_object::TreeRef::from_bytes(content, gix::hash::Kind::Sha1).is_ok()
            }
            gix::object::Kind::Commit => {
                gix_object::CommitRef::from_bytes(content, gix::hash::Kind::Sha1).is_ok()
            }
            gix::object::Kind::Tag => {
                gix_object::TagRef::from_bytes(content, gix::hash::Kind::Sha1).is_ok()
            }
        };
        if !valid {
            eprintln!("fatal: refusing to create malformed object");
            std::process::exit(128);
        }
    }

    let mut stdout = std::io::stdout().lock();
    for content in inputs {
        let id = match &repo {
            Some(repo) => {
                use gix_object::Write as _;
                repo.objects
                    .write_buf(kind, &content)
                    .context("failed to write object")?
            }
            None => object_id(kind, &content),
        };
        writeln!(stdout, "{id}")?;
    }
    Ok(())
}

fn read_hash_input(path: &str) -> Vec<u8> {
    match std::fs::read(path) {
        Ok(content) => content,
        Err(err) => {
            if Path::new(path).is_dir() {
                eprintln!("fatal: Unable to hash {path}");
            } else {
                let text = err.to_string();
                let message = match text.split_once(" (os error") {
                    Some((message, _)) => message.to_owned(),
                    None => text,
                };
                eprintln!("fatal: could not open '{path}' for reading: {message}");
            }
            std::process::exit(128);
        }
    }
}

fn object_id(kind: gix::object::Kind, content: &[u8]) -> gix::ObjectId {
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(kind.as_bytes());
    hasher.update(b" ");
    hasher.update(content.len().to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(content);
    let digest = hasher.try_finalize().expect("SHA-1 hashing cannot fail");
    gix::ObjectId::from_bytes_or_panic(digest.as_slice())
}

// --------------------------------------------------------- symbolic-ref --

const SYMBOLICREF_USAGE: &str =
    "usage: rgit symbolic-ref [-q] [--short] [--] <name> [<ref>]";

pub fn run_symbolicref(args: Vec<OsString>) -> Result<()> {
    let mut quiet = false;
    let mut short = false;
    let mut operands: Vec<String> = Vec::new();
    let mut parse_options = true;
    for raw in &args {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => {
                    println!("{SYMBOLICREF_USAGE}");
                    return Ok(());
                }
                "-q" | "--quiet" => {
                    quiet = true;
                    continue;
                }
                "--short" => {
                    short = true;
                    continue;
                }
                "--" => {
                    parse_options = false;
                    continue;
                }
                _ if arg.starts_with('-') && arg.len() > 1 => {
                    bail!("unsupported symbolic-ref argument `{arg}`\n\n{SYMBOLICREF_USAGE}");
                }
                _ => {}
            }
        }
        operands.push(arg.into_owned());
    }
    let Some(name) = operands.first() else {
        bail!("{SYMBOLICREF_USAGE}");
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    match operands.get(1) {
        None => {
            let target = repo
                .find_reference(name.as_str())
                .ok()
                .and_then(|reference| match reference.target() {
                    gix::refs::TargetRef::Symbolic(full) => Some(full.to_owned()),
                    gix::refs::TargetRef::Object(_) => None,
                });
            match target {
                Some(full) => {
                    let mut stdout = std::io::stdout().lock();
                    if short {
                        writeln!(stdout, "{}", full.shorten())?;
                    } else {
                        writeln!(stdout, "{full}")?;
                    }
                    Ok(())
                }
                None => {
                    if quiet {
                        std::process::exit(1);
                    }
                    eprintln!("fatal: ref {name} is not a symbolic ref");
                    std::process::exit(128);
                }
            }
        }
        Some(new_target) => {
            if !new_target.starts_with("refs/") {
                eprintln!("fatal: Refusing to point {name} outside of refs/");
                std::process::exit(128);
            }
            let full: gix::refs::FullName = new_target
                .as_str()
                .try_into()
                .map_err(|_| anyhow!("fatal: invalid ref name '{new_target}'"))?;
            let name_full: gix::refs::FullName = name
                .as_str()
                .try_into()
                .with_context(|| format!("invalid reference name '{name}'"))?;
            let edit = gix::refs::transaction::RefEdit::new(
                name_full,
                gix::refs::transaction::Change::Update {
                    log: gix::refs::transaction::LogChange {
                        mode: gix::refs::transaction::RefLog::AndReference,
                        force_create_reflog: false,
                        message: gix::bstr::BString::from("symbolic-ref"),
                    },
                    expected: gix::refs::transaction::PreviousValue::Any,
                    new: gix::refs::Target::Symbolic(full),
                },
            );
            repo.edit_reference(edit)
                .context("failed to update symbolic reference")?;
            Ok(())
        }
    }
}

// ------------------------------------------------------------ update-ref --

const UPDATEREF_USAGE: &str = "usage: rgit update-ref [-m <reason>] (-d <ref> [<oldvalue>] | <ref> <newvalue> [<oldvalue>])";

enum ResolvedOid {
    Oid(gix::ObjectId),
    Zero,
}

pub fn run_updateref(args: Vec<OsString>) -> Result<()> {
    let mut message = String::new();
    let mut delete = false;
    let mut operands: Vec<String> = Vec::new();
    let mut parse_options = true;
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => {
                    println!("{UPDATEREF_USAGE}");
                    return Ok(());
                }
                "-d" => {
                    delete = true;
                    continue;
                }
                "-m" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow!("option `-m` requires a reason"))?;
                    message = value.to_string_lossy().into_owned();
                    continue;
                }
                "--" => {
                    parse_options = false;
                    continue;
                }
                _ if arg.starts_with("--stdin") => {
                    bail!("`update-ref --stdin` is not implemented yet");
                }
                _ if arg.starts_with('-') && arg.len() > 1 => {
                    bail!("unsupported update-ref argument `{arg}`\n\n{UPDATEREF_USAGE}");
                }
                _ => {}
            }
        }
        operands.push(arg.into_owned());
    }
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    let refname = operands
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("{UPDATEREF_USAGE}"))?;
    let full: gix::refs::FullName = match refname.as_str().try_into() {
        Ok(full) => full,
        Err(_) => {
            eprintln!(
                "fatal: update_ref failed for ref '{refname}': refusing to update ref with bad name '{refname}'"
            );
            std::process::exit(128);
        }
    };

    let edit = if delete {
        let expected = match operands.get(1) {
            Some(value) => match resolve_oid(&repo, value) {
                ResolvedOid::Oid(oid) => gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(oid),
                ),
                ResolvedOid::Zero => gix::refs::transaction::PreviousValue::MustExist,
            },
            // Git deletes a missing ref silently with exit 0.
            None => gix::refs::transaction::PreviousValue::Any,
        };
        gix::refs::transaction::RefEdit::new(
            full,
            gix::refs::transaction::Change::Delete {
                expected,
                log: gix::refs::transaction::RefLog::AndReference,
            },
        )
    } else {
        let newvalue = operands
            .get(1)
            .ok_or_else(|| anyhow!("{UPDATEREF_USAGE}"))?;
        let new_oid = match resolve_oid(&repo, newvalue) {
            ResolvedOid::Oid(oid) => oid,
            ResolvedOid::Zero => {
                eprintln!("fatal: {newvalue}: not a valid SHA1");
                std::process::exit(128);
            }
        };
        let expected = match operands.get(2) {
            None => gix::refs::transaction::PreviousValue::Any,
            Some(value) => match resolve_oid(&repo, value) {
                ResolvedOid::Oid(oid) => gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(oid),
                ),
                ResolvedOid::Zero => {
                    // gix's file transaction does not enforce MustNotExist,
                    // so check explicitly (git refuses with "already exists").
                    if repo.find_reference(full.as_bstr()).is_ok() {
                        eprintln!(
                            "fatal: update_ref failed for ref '{refname}': cannot lock ref '{refname}': reference already exists"
                        );
                        std::process::exit(128);
                    }
                    gix::refs::transaction::PreviousValue::MustNotExist
                }
            },
        };
        let mut edit = gix::refs::transaction::RefEdit::new(
            full.clone(),
            gix::refs::transaction::Change::Update {
                log: gix::refs::transaction::LogChange {
                    mode: gix::refs::transaction::RefLog::AndReference,
                    force_create_reflog: false,
                    message: gix::bstr::BString::from(message),
                },
                expected,
                new: gix::refs::Target::Object(new_oid),
            },
        );
        // `git update-ref HEAD` moves the branch HEAD points to.
        edit.deref = full.as_bstr() == b"HEAD";
        edit
    };
    if let Err(err) = repo.edit_reference(edit) {
        eprintln!("fatal: update_ref failed for ref '{refname}': {err}");
        std::process::exit(128);
    }
    Ok(())
}

fn resolve_oid(repo: &gix::Repository, value: &str) -> ResolvedOid {
    if value.len() == 40 && value.bytes().all(|b| b == b'0') {
        return ResolvedOid::Zero;
    }
    if let Ok(id) = gix::ObjectId::from_hex(value.as_bytes()) {
        return ResolvedOid::Oid(id);
    }
    match repo.rev_parse_single(value) {
        Ok(id) => ResolvedOid::Oid(id.detach()),
        Err(_) => {
            eprintln!("fatal: {value}: not a valid SHA1");
            std::process::exit(128);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_ids_match_git_vectors() {
        // `git hash-object` of an empty blob and of "hello\n".
        assert_eq!(
            object_id(gix::object::Kind::Blob, b"").to_string(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            object_id(gix::object::Kind::Blob, b"hello\n").to_string(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}
