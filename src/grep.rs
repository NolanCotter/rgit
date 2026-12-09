//! `rgit grep` - search tracked worktree files for a pattern.
//!
//! Covers the common worktree form
//! `grep [-n|--line-number] [-i|--ignore-case] [-F|--fixed-strings]`
//! `[-l|--files-with-matches] [-c|--count] [--] <pattern> [pathspec...]`.
//! Only files recorded in the index are searched (worktree contents), so
//! untracked files are ignored. Paths are printed relative to the invocation
//! directory, matching Git. Exit status follows Git: 0 when a match is found,
//! 1 when nothing matches, and 128 for usage/runtime errors.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

const USAGE: &str = "usage: rgit grep [-n|--line-number] [-i|--ignore-case] \
     [-F|--fixed-strings] [-l|--files-with-matches] [-c|--count] [--] <pattern> [<pathspec>...]";

#[derive(Debug, Default)]
struct Options {
    line_number: bool,
    ignore_case: bool,
    fixed_strings: bool,
    files_with_matches: bool,
    count: bool,
    pattern: Option<String>,
    paths: Vec<String>,
}

enum Matcher {
    Fixed {
        needle: String,
        folded_needle: String,
        ignore_case: bool,
    },
    Regex(regex::Regex),
}

impl Matcher {
    fn new(pattern: &str, fixed_strings: bool, ignore_case: bool) -> Result<Self> {
        if fixed_strings {
            Ok(Self::Fixed {
                folded_needle: pattern.to_lowercase(),
                needle: pattern.to_owned(),
                ignore_case,
            })
        } else {
            let source = if ignore_case {
                format!("(?i){pattern}")
            } else {
                pattern.to_owned()
            };
            let regex =
                regex::Regex::new(&source).with_context(|| format!("invalid regex `{pattern}`"))?;
            Ok(Self::Regex(regex))
        }
    }

    fn is_match(&self, line: &[u8]) -> bool {
        let text = String::from_utf8_lossy(line);
        match self {
            Self::Fixed {
                needle,
                folded_needle,
                ignore_case,
            } => {
                if *ignore_case {
                    text.to_lowercase().contains(folded_needle.as_str())
                } else {
                    text.contains(needle.as_str())
                }
            }
            Self::Regex(regex) => regex.is_match(&text),
        }
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Help,
    Found,
    NoMatch,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    match execute(&args) {
        Ok(Outcome::Help | Outcome::Found) => Ok(()),
        Ok(Outcome::NoMatch) => std::process::exit(1),
        Err(err) => {
            eprintln!("rgit: {err:#}");
            std::process::exit(128);
        }
    }
}

fn execute(args: &[OsString]) -> Result<Outcome> {
    let Some(options) = parse_args(args)? else {
        println!("{USAGE}");
        return Ok(Outcome::Help);
    };
    let Some(pattern) = options.pattern.as_deref() else {
        bail!("no pattern given\n\n{USAGE}");
    };
    let matcher = Matcher::new(pattern, options.fixed_strings, options.ignore_case)?;

    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;
    let prefix = crate::index::current_prefix(&repo);
    let specs = resolve_pathspecs(&options.paths, &prefix, &workdir);
    let index = crate::index::open_or_empty(&repo)?;

    let mut stdout = std::io::stdout().lock();
    let mut found = false;
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            continue;
        }
        if !matches!(
            entry.mode,
            gix::index::entry::Mode::FILE | gix::index::entry::Mode::FILE_EXECUTABLE
        ) {
            continue;
        }
        let path: &[u8] = entry.path(&index);
        if !specs.is_empty() && !path_matches(path, &specs) {
            continue;
        }
        let full = workdir.join(String::from_utf8_lossy(path).into_owned());
        let content = match std::fs::read(&full) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", full.display()));
            }
        };

        let binary = is_binary(&content);
        let display_path = relative_display_path(path, &prefix);
        let matched: Vec<(usize, &[u8])> = line_slices(&content)
            .into_iter()
            .enumerate()
            .filter(|(_, line)| matcher.is_match(line))
            .map(|(index, line)| (index + 1, line))
            .collect();
        if matched.is_empty() {
            continue;
        }
        found = true;

        if options.files_with_matches {
            stdout.write_all(&display_path)?;
            stdout.write_all(b"\n")?;
        } else if options.count {
            stdout.write_all(&display_path)?;
            writeln!(stdout, ":{}", matched.len())?;
        } else if binary {
            stdout.write_all(b"Binary file ")?;
            stdout.write_all(&display_path)?;
            stdout.write_all(b" matches\n")?;
        } else {
            write_matches(&mut stdout, &display_path, &matched, options.line_number)?;
        }
    }
    stdout.flush()?;
    Ok(if found {
        Outcome::Found
    } else {
        Outcome::NoMatch
    })
}

/// Format a repository-relative path the way Git prints it from the
/// invocation directory: inside the prefix it loses that prefix, while paths
/// outside it gain `../` components.
fn relative_display_path(path: &[u8], prefix: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        return path.to_vec();
    }
    let path_text = String::from_utf8_lossy(path);
    let prefix_text = String::from_utf8_lossy(prefix);
    if let Some(rest) = path_text.strip_prefix(prefix_text.as_ref()) {
        return rest.as_bytes().to_vec();
    }
    let path_parts: Vec<&str> = path_text.split('/').filter(|part| !part.is_empty()).collect();
    let prefix_parts: Vec<&str> = prefix_text.split('/').filter(|part| !part.is_empty()).collect();
    let mut common = 0;
    while common < path_parts.len()
        && common < prefix_parts.len()
        && path_parts[common] == prefix_parts[common]
    {
        common += 1;
    }
    let mut output = String::new();
    for _ in common..prefix_parts.len() {
        output.push_str("../");
    }
    output.push_str(&path_parts[common..].join("/"));
    output.into_bytes()
}

fn write_matches(
    stdout: &mut impl Write,
    path: &[u8],
    matched: &[(usize, &[u8])],
    line_number: bool,
) -> Result<()> {
    for (number, line) in matched {
        stdout.write_all(path)?;
        stdout.write_all(b":")?;
        if line_number {
            stdout.write_all(number.to_string().as_bytes())?;
            stdout.write_all(b":")?;
        }
        stdout.write_all(line)?;
        stdout.write_all(b"\n")?;
    }
    Ok(())
}

/// Split `content` into lines without their `\n` terminators. A trailing
/// newline does not produce an extra empty final line; an unterminated final
/// line still counts.
fn line_slices(content: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < content.len() {
        match content[start..].iter().position(|byte| *byte == b'\n') {
            Some(offset) => {
                let end = start + offset;
                lines.push(&content[start..end]);
                start = end + 1;
            }
            None => {
                lines.push(&content[start..]);
                break;
            }
        }
    }
    lines
}

/// A file is treated as binary when a NUL byte appears in its first 8000
/// bytes, mirroring the heuristic used elsewhere in this crate.
fn is_binary(content: &[u8]) -> bool {
    let limit = content.len().min(8000);
    content[..limit].contains(&0)
}

fn path_matches(path: &[u8], specs: &[Vec<u8>]) -> bool {
    specs.iter().any(|spec| {
        spec.is_empty()
            || path == spec.as_slice()
            || (path.len() > spec.len()
                && &path[..spec.len()] == spec.as_slice()
                && path[spec.len()] == b'/')
    })
}

/// Resolve raw pathspecs against the subdirectory prefix the command ran
/// from, normalising `.`/`..` components lexically. With no pathspecs the
/// search is scoped to the current prefix directory (the whole tree at the
/// repository root).
fn resolve_pathspecs(paths: &[String], prefix: &[u8], workdir: &Path) -> Vec<Vec<u8>> {
    if paths.is_empty() {
        if prefix.is_empty() {
            return Vec::new();
        }
        let mut spec = prefix.to_vec();
        if spec.last() == Some(&b'/') {
            spec.pop();
        }
        return vec![spec];
    }
    paths
        .iter()
        .map(|path| resolve_pathspec(path, prefix, workdir))
        .collect()
}

fn resolve_pathspec(arg: &str, prefix: &[u8], workdir: &Path) -> Vec<u8> {
    let relative;
    let arg = if arg.starts_with('/') || arg.starts_with('\\') {
        let root = workdir.to_string_lossy().replace('\\', "/");
        let trimmed = arg.trim_start_matches(['/', '\\']);
        let absolute = format!("/{trimmed}");
        relative = if let Some(rest) = absolute.strip_prefix(root.as_str()) {
            rest.trim_start_matches('/').to_owned()
        } else {
            // Outside the worktree: keep a marker that matches nothing.
            return arg.as_bytes().to_vec();
        };
        &relative
    } else {
        arg
    };

    let mut components: Vec<&str> = Vec::new();
    let prefix_text = String::from_utf8_lossy(prefix);
    for component in prefix_text.split('/') {
        if !component.is_empty() && component != "." {
            components.push(component);
        }
    }
    // Leaked strings are avoided by collecting owned components below.
    let mut owned: Vec<String> = components.iter().map(|part| (*part).to_owned()).collect();
    for component in arg.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if owned.last().is_some_and(|part| part != "..") {
                    owned.pop();
                } else {
                    owned.push("..".to_owned());
                }
            }
            part => owned.push(part.replace('\\', "/")),
        }
    }
    owned.join("/").into_bytes()
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut parse_options = true;
    for raw in args {
        let arg = raw.to_string_lossy().into_owned();
        if parse_options {
            if arg == "--" {
                parse_options = false;
                continue;
            }
            if arg == "-h" || arg == "--help" {
                return Ok(None);
            }
            if let Some(long) = arg.strip_prefix("--") {
                match long {
                    "line-number" => options.line_number = true,
                    "no-line-number" => options.line_number = false,
                    "ignore-case" => options.ignore_case = true,
                    "fixed-strings" => options.fixed_strings = true,
                    "files-with-matches" => options.files_with_matches = true,
                    "count" => options.count = true,
                    _ => bail!("unsupported grep argument `{arg}`\n\n{USAGE}"),
                }
                continue;
            }
            if arg.starts_with('-') && arg.len() > 1 {
                let flags: Vec<char> = arg[1..].chars().collect();
                if flags
                    .iter()
                    .all(|ch| matches!(ch, 'n' | 'i' | 'F' | 'l' | 'c'))
                {
                    for ch in &flags {
                        match ch {
                            'n' => options.line_number = true,
                            'i' => options.ignore_case = true,
                            'F' => options.fixed_strings = true,
                            'l' => options.files_with_matches = true,
                            'c' => options.count = true,
                            _ => unreachable!("flag set was pre-validated"),
                        }
                    }
                    continue;
                }
                if options.pattern.is_none() {
                    bail!("unsupported grep argument `{arg}`\n\n{USAGE}");
                }
                // Once a pattern is present an unrecognised dash argument is
                // treated as a pathspec.
            }
        }
        if options.pattern.is_none() {
            options.pattern = Some(arg);
        } else {
            options.paths.push(arg);
        }
    }
    Ok(Some(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_common_forms() {
        let opts = parse_args(&args(&["-n", "-i", "hello", "src"]))
            .unwrap()
            .expect("opts");
        assert!(opts.line_number && opts.ignore_case);
        assert_eq!(opts.pattern.as_deref(), Some("hello"));
        assert_eq!(opts.paths, ["src"]);

        let opts = parse_args(&args(&["-Flc", "--", "-weird", "a.txt"]))
            .unwrap()
            .expect("opts");
        assert!(opts.fixed_strings && opts.files_with_matches && opts.count);
        assert_eq!(opts.pattern.as_deref(), Some("-weird"));
        assert_eq!(opts.paths, ["a.txt"]);

        let opts = parse_args(&args(&["--line-number", "x"]))
            .unwrap()
            .expect("opts");
        assert!(opts.line_number);

        assert!(parse_args(&args(&["--bogus", "x"])).is_err());
        assert!(parse_args(&args(&["-z", "x"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
        assert!(parse_args(&args(&["-h"])).unwrap().is_none());
    }

    #[test]
    fn fixed_and_regex_matching() {
        let fixed = Matcher::new("a.c", true, false).unwrap();
        assert!(fixed.is_match(b"foo a.c bar"));
        assert!(!fixed.is_match(b"abc"));
        let fixed_ci = Matcher::new("HELLO", true, true).unwrap();
        assert!(fixed_ci.is_match(b"say hello"));
        let regex = Matcher::new("h.llo", false, false).unwrap();
        assert!(regex.is_match(b"hello"));
        let regex_ci = Matcher::new("h.llo", false, true).unwrap();
        assert!(regex_ci.is_match(b"HELLO"));
        assert!(Matcher::new("[", false, false).is_err());
    }

    #[test]
    fn splits_lines_without_trailing_phantom() {
        assert_eq!(line_slices(b"a\nb\n"), [b"a".as_slice(), b"b"]);
        assert_eq!(line_slices(b"a\nb"), [b"a".as_slice(), b"b"]);
        assert!(line_slices(b"").is_empty());
        assert_eq!(line_slices(b"\n"), [b"".as_slice()]);
    }

    #[test]
    fn detects_binary_content() {
        assert!(is_binary(b"a\0b"));
        assert!(!is_binary(b"plain text\n"));
    }

    #[test]
    fn resolves_pathspecs_against_prefix() {
        let root = Path::new("/repo");
        assert_eq!(resolve_pathspecs(&[], b"", root), Vec::<Vec<u8>>::new());
        assert_eq!(resolve_pathspecs(&[], b"src/", root), [b"src".to_vec()]);
        assert_eq!(
            resolve_pathspecs(&[".".to_owned()], b"src/", root),
            [b"src".to_vec()]
        );
        assert_eq!(
            resolve_pathspecs(&["b.txt".to_owned()], b"src/", root),
            [b"src/b.txt".to_vec()]
        );
        assert_eq!(
            resolve_pathspecs(&["../a.txt".to_owned()], b"src/", root),
            [b"a.txt".to_vec()]
        );
        assert_eq!(
            resolve_pathspecs(&["src/".to_owned()], b"", root),
            [b"src".to_vec()]
        );
    }

    #[test]
    fn matches_files_and_directories() {
        let specs = vec![b"src".to_vec(), b"a.txt".to_vec()];
        assert!(path_matches(b"a.txt", &specs));
        assert!(path_matches(b"src/main.rs", &specs));
        assert!(!path_matches(b"src2/main.rs", &specs));
        assert!(!path_matches(b"b.txt", &specs));
        assert!(path_matches(b"anything", &[Vec::new()]));
    }
}
