//! `rgit cat-file` - print the type, size, or contents of an object.
//!
//! Supports `-t` (type), `-s` (size), `-p` (pretty-printed contents: raw
//! blobs, `ls-tree`-style tree listings, raw commits/tags) and `-e` (existence
//! check via exit code), plus the legacy form `cat-file <type> <object>`.
//! `--batch` and `--batch-check` stream object metadata/content for newline-delimited object names on stdin.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::io::{BufRead, Write};

const USAGE: &str = "usage: rgit cat-file (-t|-s|-p|-e) <object> | cat-file <type> <object>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Type,
    Size,
    Pretty,
    Exists,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    if args.len() == 1 && args[0].to_string_lossy() == "--batch" {
        let repo = gix::discover(".").context("failed to discover a Git repository")?;
        crate::repo_safety::ensure_supported_repository(&repo)?;
        return batch(&repo, true);
    }
    if args.len() == 1 && args[0].to_string_lossy() == "--batch-check" {
        let repo = gix::discover(".").context("failed to discover a Git repository")?;
        crate::repo_safety::ensure_supported_repository(&repo)?;
        return batch(&repo, false);
    }
    let Some(parsed) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    let object = match repo.rev_parse_single(parsed.spec.as_str()) {
        Ok(id) => repo
            .find_object(id.detach())
            .with_context(|| format!("object not found: {}", parsed.spec))?,
        Err(_) => {
            if parsed.mode == Mode::Exists {
                std::process::exit(1);
            }
            bail!("object not found: {}", parsed.spec);
        }
    };

    if let Some(expected) = parsed.expected_kind
        && object.kind != expected
    {
        bail!(
            "got {} but expected {}",
            kind_name(object.kind),
            kind_name(expected)
        );
    }

    let mut stdout = std::io::stdout().lock();
    match parsed.mode {
        Mode::Exists => Ok(()),
        Mode::Type => writeln!(stdout, "{}", kind_name(object.kind)).map_err(Into::into),
        Mode::Size => writeln!(stdout, "{}", object.data.len()).map_err(Into::into),
        Mode::Pretty => {
            if object.kind == gix::object::Kind::Tree {
                write_tree(&object.data, object.id.kind(), &mut stdout)
            } else {
                stdout.write_all(&object.data)?;
                // Blobs are printed verbatim (no newline added); commits and
                // tags already end with a newline in their raw form.
                Ok(())
            }
        }
    }
}

fn batch(repo: &gix::Repository, include_contents: bool) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().split(b'\n') {
        let spec = line?;
        if spec.is_empty() {
            continue;
        }
        let spec_text = String::from_utf8_lossy(&spec);
        let object = repo
            .rev_parse_single(spec_text.as_ref())
            .ok()
            .and_then(|id| repo.find_object(id.detach()).ok());
        let Some(object) = object else {
            writeln!(stdout, "{spec_text} missing")?;
            continue;
        };
        writeln!(
            stdout,
            "{} {} {}",
            object.id,
            kind_name(object.kind),
            object.data.len()
        )?;
        if include_contents {
            stdout.write_all(&object.data)?;
            stdout.write_all(b"\n")?;
        }
    }
    stdout.flush()?;
    Ok(())
}

struct Parsed {
    mode: Mode,
    expected_kind: Option<gix::object::Kind>,
    spec: String,
}

fn parse_args(args: &[OsString]) -> Result<Option<Parsed>> {
    let mut mode: Option<Mode> = None;
    let mut operands: Vec<String> = Vec::new();
    let mut parse_options = true;
    for raw in args {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "-t" => mode = Some(Mode::Type),
                "-s" => mode = Some(Mode::Size),
                "-p" => mode = Some(Mode::Pretty),
                "-e" => mode = Some(Mode::Exists),
                "--batch" | "--batch-check" => {
                    bail!("`cat-file --batch` is not implemented yet")
                }
                "--" => parse_options = false,
                _ => {
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported cat-file argument `{arg}`\n\n{USAGE}");
                    }
                    operands.push(arg.into_owned());
                }
            }
        } else {
            operands.push(arg.into_owned());
        }
    }
    match (mode, operands.len()) {
        (Some(mode), 1) => Ok(Some(Parsed {
            mode,
            expected_kind: None,
            spec: operands.into_iter().next().expect("one operand"),
        })),
        (None, 2) => {
            let mut iter = operands.into_iter();
            let type_name = iter.next().expect("type operand");
            let spec = iter.next().expect("object operand");
            let expected_kind = parse_kind(&type_name)?;
            Ok(Some(Parsed {
                mode: Mode::Pretty,
                expected_kind: Some(expected_kind),
                spec,
            }))
        }
        _ => Err(anyhow!("{USAGE}")),
    }
}

fn parse_kind(name: &str) -> Result<gix::object::Kind> {
    match name {
        "commit" => Ok(gix::object::Kind::Commit),
        "tree" => Ok(gix::object::Kind::Tree),
        "blob" => Ok(gix::object::Kind::Blob),
        "tag" => Ok(gix::object::Kind::Tag),
        _ => bail!("invalid object type `{name}`"),
    }
}

fn kind_name(kind: gix::object::Kind) -> &'static str {
    match kind {
        gix::object::Kind::Commit => "commit",
        gix::object::Kind::Tree => "tree",
        gix::object::Kind::Blob => "blob",
        gix::object::Kind::Tag => "tag",
    }
}

fn write_tree(data: &[u8], hash: gix::hash::Kind, out: &mut dyn Write) -> Result<()> {
    let tree =
        gix_object::TreeRef::from_bytes(data, hash).context("corrupt tree object")?;
    for entry in tree.entries {
        let kind = if entry.mode.is_tree() {
            "tree"
        } else if entry.mode.value() == 0o160000 {
            "commit"
        } else {
            "blob"
        };
        writeln!(
            out,
            "{:06o} {kind} {}\t{}",
            entry.mode.value(),
            entry.oid,
            entry.filename
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_cat_file_forms() {
        let parsed = parse_args(&args(&["-t", "HEAD"])).unwrap().expect("parsed");
        assert_eq!(parsed.mode, Mode::Type);
        assert_eq!(parsed.spec, "HEAD");

        let parsed = parse_args(&args(&["blob", "HEAD:a.txt"])).unwrap().expect("parsed");
        assert_eq!(parsed.mode, Mode::Pretty);
        assert_eq!(parsed.expected_kind, Some(gix::object::Kind::Blob));

        assert!(parse_args(&args(&["-p"])).is_err());
        assert!(parse_args(&args(&["--batch"])).is_err());
        assert!(parse_args(&args(&["bogus", "HEAD"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }
}
