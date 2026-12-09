//! `rgit config` - get, set, list, and unset configuration values.
//!
//! Supports local/global/system/file scopes, `--get`, `--get-all`,
//! `--get-regexp`, `--list`, set (with `--add`/`--replace-all`), unset
//! (`--unset`/`--unset-all`), and `--bool`/`--int`/`--path` value typing.
//! The parser and editor implement Git's config syntax (quoted subsections
//! and values, comments, escapes); section removal on empty blocks and
//! multi-value refusals mirror Git's behavior and exit codes (missing get:
//! 1, missing unset: 5).
//!
//! Limitations: `--rename-section`, `--remove-section`, `--edit`, and
//! `GIT_CONFIG_COUNT` environment parameters are not implemented.

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

const USAGE: &str =
    "usage: rgit config [<options>] [<command>] [<name> [<value> [<value-pattern>]]]";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scope {
    Local,
    Global,
    System,
    File,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ValueType {
    Bool,
    Int,
    Path,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Get,
    GetAll,
    GetRegexp,
    List,
    Set,
    Add,
    Unset,
    UnsetAll,
}

struct Options {
    scope: Option<Scope>,
    file: Option<PathBuf>,
    value_type: Option<ValueType>,
    action: Option<Action>,
    replace_all: bool,
    nul: bool,
    name: Option<String>,
    value: Option<String>,
    value_pattern: Option<String>,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let action = options
        .action
        .unwrap_or(if options.name.is_some() && options.value.is_some() {
            Action::Set
        } else if options.name.is_some() {
            Action::Get
        } else {
            Action::List
        });

    // Resolve which files to read (for get/list) and write (for set/unset).
    let (read_files, write_file): (Vec<PathBuf>, Option<PathBuf>) = match options.scope {
        Some(Scope::File) => {
            let path = options.file.clone().expect("file scope checked");
            (vec![path.clone()], Some(path))
        }
        Some(Scope::Global) => {
            let path = global_config_path();
            (vec![path.clone()], Some(path))
        }
        Some(Scope::System) => {
            let path = system_config_path();
            (vec![path.clone()], Some(path))
        }
        Some(Scope::Local) => {
            let path = local_config_path()?;
            (vec![path.clone()], Some(path))
        }
        None => match action {
            Action::Set | Action::Add | Action::Unset | Action::UnsetAll => {
                let path = local_config_path()?;
                (vec![path.clone()], Some(path))
            }
            _ => {
                let mut files = vec![system_config_path(), global_config_path()];
                if let Ok(local) = local_config_path() {
                    files.push(local);
                }
                (files, None)
            }
        },
    };

    let key = match &options.name {
        Some(name) if action != Action::GetRegexp => Some(parse_key(name)?),
        _ => None,
    };

    if matches!(
        action,
        Action::Get | Action::GetAll | Action::Set | Action::Add | Action::Unset | Action::UnsetAll
    ) && options.name.is_none()
    {
        bail!("missing config key\n\n{USAGE}");
    }
    if matches!(action, Action::Set | Action::Add) && options.value_pattern.is_some() {
        bail!("value patterns for set operations are not implemented yet");
    }
    if matches!(action, Action::Unset | Action::UnsetAll) && options.value.is_some() {
        bail!("value patterns for unset operations are not implemented yet");
    }

    match action {
        Action::List => {
            let mut stdout = std::io::stdout().lock();
            for path in &read_files {
                for entry in read_entries(path) {
                    write_list_entry(&entry, options.nul, &mut stdout)?;
                }
            }
            Ok(())
        }
        Action::Get | Action::GetAll => {
            let key = key.expect("name present for get");
            let value_regex = options
                .value
                .as_deref()
                .map(Regex::new)
                .transpose()
                .context("invalid value regex")?;
            let mut values = collect_values(&read_files, &key);
            if let Some(regex) = &value_regex {
                values.retain(|value| regex.is_match(value.as_deref().unwrap_or("true")));
            }
            if values.is_empty() {
                std::process::exit(1);
            }
            let mut stdout = std::io::stdout().lock();
            if action == Action::Get {
                let value = values.last().cloned().unwrap_or_default();
                let rendered = convert_value(value, options.value_type)?;
                writeln!(stdout, "{rendered}")?;
            } else {
                for value in values {
                    let rendered = convert_value(value, options.value_type)?;
                    writeln!(stdout, "{rendered}")?;
                }
            }
            Ok(())
        }
        Action::GetRegexp => {
            let pattern_text = options
                .name
                .clone()
                .ok_or_else(|| anyhow!("`--get-regexp` requires a pattern"))?;
            let regex = Regex::new(&pattern_text).context("invalid regex")?;
            let value_regex = options
                .value
                .as_deref()
                .map(Regex::new)
                .transpose()
                .context("invalid value regex")?;
            let mut stdout = std::io::stdout().lock();
            let mut found = false;
            for path in &read_files {
                for entry in read_entries(path) {
                    let canonical = entry.canonical_key();
                    if regex.is_match(&canonical)
                        && value_regex.as_ref().is_none_or(|value_regex| {
                            value_regex.is_match(entry.value.as_deref().unwrap_or("true"))
                        })
                    {
                        found = true;
                        match (&entry.value, options.nul) {
                            (Some(v), true) => {
                                write!(stdout, "{canonical}\n{v}\0")?;
                            }
                            (Some(v), false) => writeln!(stdout, "{canonical} {v}")?,
                            (None, true) => write!(stdout, "{canonical}\n\0")?,
                            (None, false) => writeln!(stdout, "{canonical}")?,
                        }
                    }
                }
            }
            if !found {
                std::process::exit(1);
            }
            Ok(())
        }
        Action::Set | Action::Add | Action::Unset | Action::UnsetAll => {
            let key = key.expect("name present for set/unset");
            let path = write_file.expect("write file resolved");
            let value = match action {
                Action::Unset | Action::UnsetAll => None,
                _ => {
                    let raw = options
                        .value
                        .clone()
                        .ok_or_else(|| anyhow!("set requires a value"))?;
                    Some(convert_for_write(raw, options.value_type)?)
                }
            };
            let outcome = edit_config_file(
                &path,
                &key,
                value.as_deref(),
                action == Action::Add,
                action == Action::UnsetAll || options.replace_all,
            )?;
            match outcome {
                EditOutcome::Done => Ok(()),
                EditOutcome::Missing => std::process::exit(5),
            }
        }
    }
}

fn system_config_path() -> PathBuf {
    match std::env::var_os("GIT_CONFIG_SYSTEM") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from("/etc/gitconfig"),
    }
}

fn global_config_path() -> PathBuf {
    if let Some(v) = std::env::var_os("GIT_CONFIG_GLOBAL")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    let xdg_file = xdg.join("git").join("config");
    if xdg_file.exists() {
        return xdg_file;
    }
    home_dir().join(".gitconfig")
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub(crate) fn local_config_path() -> Result<PathBuf> {
    let repo = gix::discover(".").context("fatal: not in a git directory")?;
    Ok(repo.git_dir().join("config"))
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        scope: None,
        file: None,
        value_type: None,
        action: None,
        replace_all: false,
        nul: false,
        name: None,
        value: None,
        value_pattern: None,
    };
    let mut operands: Vec<String> = Vec::new();
    let mut iter = args.iter();
    let mut parse_options = true;
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--local" => options.scope = Some(Scope::Local),
                "--global" => options.scope = Some(Scope::Global),
                "--system" => options.scope = Some(Scope::System),
                "--file" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow!("option `--file` requires a path"))?;
                    options.scope = Some(Scope::File);
                    options.file = Some(PathBuf::from(value.clone()));
                }
                "--bool" => options.value_type = Some(ValueType::Bool),
                "--int" => options.value_type = Some(ValueType::Int),
                "--path" => options.value_type = Some(ValueType::Path),
                "--get" => options.action = Some(Action::Get),
                "--get-all" => options.action = Some(Action::GetAll),
                "--get-regexp" => options.action = Some(Action::GetRegexp),
                "--list" | "-l" => options.action = Some(Action::List),
                "--add" => options.action = Some(Action::Add),
                "--replace-all" => options.replace_all = true,
                "--unset" => options.action = Some(Action::Unset),
                "--unset-all" => options.action = Some(Action::UnsetAll),
                "-z" | "--null" => options.nul = true,
                "--" => parse_options = false,
                _ => {
                    if let Some(rest) = arg.strip_prefix("--file=") {
                        options.scope = Some(Scope::File);
                        options.file = Some(PathBuf::from(rest));
                        continue;
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported config argument `{arg}`\n\n{USAGE}");
                    }
                    operands.push(arg.into_owned());
                }
            }
        } else {
            operands.push(arg.into_owned());
        }
    }
    let mut iter = operands.into_iter();
    options.name = iter.next();
    options.value = iter.next();
    options.value_pattern = iter.next();
    if iter.next().is_some() {
        bail!("too many arguments\n\n{USAGE}");
    }
    if options.scope == Some(Scope::File) && options.file.is_none() {
        bail!("`--file` requires a path");
    }
    Ok(Some(options))
}

// ---------- key handling ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) section: String,
    pub(crate) subsection: Option<String>,
    pub(crate) key: String,
}

impl Key {
    fn canonical(&self) -> String {
        match &self.subsection {
            Some(sub) => format!("{}.{sub}.{}", self.section, self.key),
            None => format!("{}.{}", self.section, self.key),
        }
    }
}

pub(crate) fn parse_key(text: &str) -> Result<Key> {
    let first = text
        .find('.')
        .ok_or_else(|| anyhow!("invalid key '{text}'"))?;
    let last = text.rfind('.').expect("at least one dot");
    let section = &text[..first];
    let key = &text[last + 1..];
    let subsection = if last > first {
        Some(text[first + 1..last].to_owned())
    } else {
        None
    };
    let valid_section = !section.is_empty()
        && section
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic())
        && section
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    let valid_key = !key.is_empty()
        && key.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !valid_section || !valid_key {
        bail!("invalid key '{text}'");
    }
    Ok(Key {
        section: section.to_ascii_lowercase(),
        subsection,
        key: key.to_ascii_lowercase(),
    })
}

// ---------- file parsing ----------

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) section: String,
    pub(crate) subsection: Option<String>,
    pub(crate) key: String,
    pub(crate) value: Option<String>,
}

impl Entry {
    fn canonical_key(&self) -> String {
        Key {
            section: self.section.clone(),
            subsection: self.subsection.clone(),
            key: self.key.clone(),
        }
        .canonical()
    }
    fn matches(&self, key: &Key) -> bool {
        self.section == key.section && self.subsection == key.subsection && self.key == key.key
    }
}

pub(crate) fn read_entries(path: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_entries(&text)
}

fn parse_entries(text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut current: Option<(String, Option<String>)> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        if trimmed.starts_with('[') {
            current = parse_section_header(trimmed);
            continue;
        }
        let Some((section, subsection)) = &current else {
            continue;
        };
        if let Some((key, value)) = parse_key_value_line(trimmed) {
            entries.push(Entry {
                section: section.clone(),
                subsection: subsection.clone(),
                key,
                value,
            });
        }
    }
    entries
}

/// Parse `[section]` or `[section "subsection"]`; returns lowercased section
/// and the subsection verbatim.
fn parse_section_header(line: &str) -> Option<(String, Option<String>)> {
    let inner = line.strip_prefix('[')?;
    let close = inner.find(']')?;
    let body = &inner[..close];
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    // Section name runs to whitespace or end.
    let split = body.find(|c: char| c.is_whitespace()).unwrap_or(body.len());
    let (section, rest) = body.split_at(split);
    let rest = rest.trim();
    if rest.is_empty() {
        return Some((section.to_ascii_lowercase(), None));
    }
    if !rest.starts_with('"') {
        return None;
    }
    let mut sub = String::new();
    let mut chars = rest[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => sub.push(chars.next()?),
            '"' => return Some((section.to_ascii_lowercase(), Some(sub))),
            other => sub.push(other),
        }
    }
    None
}

fn parse_key_value_line(line: &str) -> Option<(String, Option<String>)> {
    let (key_part, value_part) = match line.find('=') {
        Some(eq) => (&line[..eq], Some(&line[eq + 1..])),
        None => (line, None),
    };
    let key = key_part.trim();
    if key.is_empty()
        || !key.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let value = value_part.map(parse_value);
    Some((key.to_ascii_lowercase(), value))
}

/// Parse a config value: trims unquoted whitespace, processes quotes and
/// escapes, and stops at an unquoted comment character.
fn parse_value(raw: &str) -> String {
    let mut out = String::new();
    let mut in_quotes = false;
    let mut chars = raw.chars().peekable();
    // Leading unquoted whitespace is dropped.
    while let Some(&c) = chars.peek() {
        if !in_quotes && (c == ' ' || c == '\t') {
            chars.next();
        } else {
            break;
        }
    }
    let mut pending_space = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => {
                    push_pending(&mut out, &mut pending_space);
                    out.push('\n');
                }
                Some('t') => {
                    push_pending(&mut out, &mut pending_space);
                    out.push('\t');
                }
                Some('b') => {
                    push_pending(&mut out, &mut pending_space);
                    out.push('\u{8}');
                }
                Some(other) => {
                    push_pending(&mut out, &mut pending_space);
                    out.push(other);
                }
                None => {
                    push_pending(&mut out, &mut pending_space);
                    out.push('\\');
                }
            },
            '"' => {
                push_pending(&mut out, &mut pending_space);
                in_quotes = !in_quotes;
            }
            '#' | ';' if !in_quotes => break,
            ' ' | '\t' if !in_quotes => {
                if !out.is_empty() {
                    pending_space = true;
                }
            }
            other => {
                push_pending(&mut out, &mut pending_space);
                out.push(other);
            }
        }
    }
    out
}

fn push_pending(out: &mut String, pending: &mut bool) {
    if *pending {
        out.push(' ');
        *pending = false;
    }
}

fn collect_values(files: &[PathBuf], key: &Key) -> Vec<Option<String>> {
    let mut values = Vec::new();
    for path in files {
        for entry in read_entries(path) {
            if entry.matches(key) {
                values.push(entry.value);
            }
        }
    }
    values
}

fn write_list_entry(entry: &Entry, nul: bool, out: &mut dyn Write) -> Result<()> {
    match (&entry.value, nul) {
        (Some(v), true) => write!(out, "{}\n{v}\0", entry.canonical_key())?,
        (Some(v), false) => writeln!(out, "{}={v}", entry.canonical_key())?,
        (None, true) => write!(out, "{}\n\0", entry.canonical_key())?,
        (None, false) => writeln!(out, "{}", entry.canonical_key())?,
    }
    Ok(())
}

// ---------- value conversion ----------

fn convert_value(value: Option<String>, kind: Option<ValueType>) -> Result<String> {
    let raw = value.unwrap_or_else(|| "true".to_owned());
    match kind {
        None => Ok(raw),
        Some(ValueType::Bool) => Ok(if parse_bool(&raw)? { "true" } else { "false" }.to_owned()),
        Some(ValueType::Int) => Ok(parse_int(&raw)?.to_string()),
        Some(ValueType::Path) => Ok(expand_tilde(&raw)),
    }
}

fn convert_for_write(raw: String, kind: Option<ValueType>) -> Result<String> {
    match kind {
        None => Ok(raw),
        Some(ValueType::Bool) => Ok(if parse_bool(&raw)? { "true" } else { "false" }.to_owned()),
        Some(ValueType::Int) => Ok(parse_int(&raw)?.to_string()),
        Some(ValueType::Path) => Ok(expand_tilde(&raw)),
    }
}

fn parse_bool(raw: &str) -> Result<bool> {
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "" | "false" | "no" | "off" => Ok(false),
        "true" | "yes" | "on" => Ok(true),
        _ => match raw.parse::<i64>() {
            Ok(n) => Ok(n != 0),
            Err(_) => bail!("bad boolean config value '{raw}'"),
        },
    }
}

fn parse_int(raw: &str) -> Result<i64> {
    let text = raw.trim();
    let (digits, multiplier) = match text.chars().last() {
        Some('k' | 'K') => (&text[..text.len() - 1], 1024i64),
        Some('m' | 'M') => (&text[..text.len() - 1], 1024 * 1024),
        Some('g' | 'G') => (&text[..text.len() - 1], 1024 * 1024 * 1024),
        _ => (text, 1),
    };
    digits
        .parse::<i64>()
        .map(|n| n * multiplier)
        .map_err(|_| anyhow!("bad numeric config value '{raw}'"))
}

fn expand_tilde(value: &str) -> String {
    if let Some(rest) = value.strip_prefix("~/") {
        return home_dir().join(rest).to_string_lossy().into_owned();
    }
    if value == "~" {
        return home_dir().to_string_lossy().into_owned();
    }
    value.to_owned()
}

// ---------- file editing ----------

pub(crate) enum EditOutcome {
    Done,
    Missing,
}

pub(crate) fn edit_config_file(
    path: &Path,
    key: &Key,
    value: Option<&str>,
    append: bool,
    replace_all: bool,
) -> Result<EditOutcome> {
    let original = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = original.lines().map(|l| format!("{l}\n")).collect();
    if !original.is_empty()
        && !original.ends_with('\n')
        && let Some(last) = lines.last_mut()
    {
        last.push('\n');
    }

    // Locate blocks: (header_idx, end_idx_exclusive, section, subsection).
    let blocks = find_blocks(&lines);
    let target_block = blocks
        .iter()
        .find(|b| b.2 == key.section && b.3 == key.subsection)
        .cloned();

    match value {
        None => {
            // Unset.
            let Some(block) = target_block else {
                return Ok(EditOutcome::Missing);
            };
            let hits: Vec<usize> = key_lines_in_block(&lines, block.0, block.1, &key.key);
            if hits.is_empty() {
                return Ok(EditOutcome::Missing);
            }
            if hits.len() > 1 && !replace_all {
                bail!(
                    "warning: {} has multiple values\nuse --unset-all to remove them all",
                    path.display()
                );
            }
            for &idx in hits.iter().rev() {
                lines.remove(idx);
            }
            // Drop the section header if the block has no keys left.
            let (header_idx, end_idx) = (block.0, block.1 - hits.len());
            if lines[header_idx + 1..end_idx]
                .iter()
                .all(|l| !is_key_line(l))
            {
                lines.remove(header_idx);
            }
            write_file_preserving(path, &lines)?;
            Ok(EditOutcome::Done)
        }
        Some(raw_value) => {
            let rendered = render_value(raw_value);
            match target_block {
                Some(block) => {
                    let hits = key_lines_in_block(&lines, block.0, block.1, &key.key);
                    if hits.len() > 1 && !replace_all && !append {
                        bail!(
                            "warning: {} has multiple values\nuse --replace-all to replace them all",
                            path.display()
                        );
                    }
                    let new_line = format!("\t{} = {}\n", key.key, rendered);
                    if append || hits.is_empty() {
                        // Insert at the end of the block (after its last key
                        // line, or right after the header).
                        let mut insert_at = block.0 + 1;
                        for (idx, line) in lines.iter().enumerate().take(block.1).skip(block.0 + 1)
                        {
                            if is_key_line(line) {
                                insert_at = idx + 1;
                            }
                        }
                        lines.insert(insert_at, new_line);
                    } else {
                        lines[hits[0]] = new_line;
                        for &idx in hits[1..].iter().rev() {
                            lines.remove(idx);
                        }
                    }
                }
                None => {
                    lines.push(format!("{}\n", render_section_header(key)));
                    lines.push(format!("\t{} = {}\n", key.key, rendered));
                }
            }
            write_file_preserving(path, &lines)?;
            Ok(EditOutcome::Done)
        }
    }
}

/// Rename every matching section block header, preserving the block contents.
pub(crate) fn rename_config_section(
    path: &Path,
    section: &str,
    old_subsection: &str,
    new_subsection: &str,
) -> Result<bool> {
    let original = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = original.lines().map(|l| format!("{l}\n")).collect();
    if !original.is_empty()
        && !original.ends_with('\n')
        && let Some(last) = lines.last_mut()
    {
        last.push('\n');
    }
    let key = Key {
        section: section.to_owned(),
        subsection: Some(new_subsection.to_owned()),
        key: "placeholder".to_owned(),
    };
    let header = format!("{}\n", render_section_header(&key));
    let mut changed = false;
    for (idx, line) in lines.iter_mut().enumerate() {
        let _ = idx;
        if let Some((sec, sub)) = parse_section_header(line.trim())
            && sec == section
            && sub.as_deref() == Some(old_subsection)
        {
            *line = header.clone();
            changed = true;
        }
    }
    if changed {
        write_file_preserving(path, &lines)?;
    }
    Ok(changed)
}

/// Remove every block for a section/subsection, preserving unrelated lines.
/// Returns whether anything was removed.
pub(crate) fn remove_config_section(
    path: &Path,
    section: &str,
    subsection: Option<&str>,
) -> Result<bool> {
    let original = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = original.lines().map(|l| format!("{l}\n")).collect();
    if !original.is_empty()
        && !original.ends_with('\n')
        && let Some(last) = lines.last_mut()
    {
        last.push('\n');
    }
    let blocks = find_blocks(&lines);
    let matching: Vec<(usize, usize)> = blocks
        .iter()
        .filter(|(_, _, sec, sub)| {
            sec == section && sub.as_deref() == subsection
        })
        .map(|(start, end, _, _)| (*start, *end))
        .collect();
    if matching.is_empty() {
        return Ok(false);
    }
    for (start, end) in matching.iter().rev() {
        lines.splice(*start..*end, []);
    }
    write_file_preserving(path, &lines)?;
    Ok(true)
}

fn is_key_line(line: &str) -> bool {
    parse_key_value_line(line.trim()).is_some()
}

fn key_lines_in_block(lines: &[String], start: usize, end: usize, key: &str) -> Vec<usize> {
    let mut hits = Vec::new();
    for (idx, line) in lines.iter().enumerate().take(end).skip(start + 1) {
        let trimmed = line.trim();
        if let Some((k, _)) = parse_key_value_line(trimmed)
            && k == key
        {
            hits.push(idx);
        }
    }
    hits
}

/// (header_idx, end_idx, section_lowercase, subsection)
fn find_blocks(lines: &[String]) -> Vec<(usize, usize, String, Option<String>)> {
    let mut blocks: Vec<(usize, usize, String, Option<String>)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[')
            && let Some((section, subsection)) = parse_section_header(trimmed)
        {
            if let Some(last) = blocks.last_mut() {
                last.1 = idx;
            }
            blocks.push((idx, lines.len(), section, subsection));
        }
    }
    blocks
}

fn render_section_header(key: &Key) -> String {
    match &key.subsection {
        Some(sub) => {
            let escaped = sub.replace('\\', "\\\\").replace('"', "\\\"");
            format!("[{} \"{escaped}\"]", key.section)
        }
        None => format!("[{}]", key.section),
    }
}

fn render_value(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.starts_with([' ', '\t'])
        || value.ends_with([' ', '\t'])
        || value.contains(['#', ';', '\n', '\t', '"', '\\']);
    if !needs_quotes {
        return value.to_owned();
    }
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn write_file_preserving(path: &Path, lines: &[String]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let content: String = lines.concat();
    let tmp = path.with_extension("rgit-tmp");
    std::fs::write(&tmp, &content).with_context(|| format!("failed to write {}", tmp.display()))?;
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_config_forms() {
        let opts = parse_args(&args(&["user.name"])).unwrap().expect("opts");
        assert_eq!(opts.name.as_deref(), Some("user.name"));

        let opts = parse_args(&args(&["--global", "--get", "user.email"]))
            .unwrap()
            .expect("opts");
        assert_eq!(opts.scope, Some(Scope::Global));
        assert_eq!(opts.action, Some(Action::Get));

        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn parses_keys_and_values() {
        assert_eq!(
            parse_key("remote.origin.url").unwrap(),
            Key {
                section: "remote".into(),
                subsection: Some("origin".into()),
                key: "url".into(),
            }
        );
        assert_eq!(parse_value("  hello world  ").as_str(), "hello world");
        assert_eq!(parse_value("\"a # b\" c").as_str(), "a # b c");
        assert_eq!(parse_value("v1.2\t; comment").as_str(), "v1.2");
        assert_eq!(parse_value("a\\nb").as_str(), "a\nb");
        assert!(parse_int("1k").unwrap() == 1024);
        assert!(parse_int("2M").unwrap() == 2 * 1024 * 1024);
        assert!(parse_bool("yes").unwrap());
        assert!(!parse_bool("0").unwrap());
    }

    #[test]
    fn header_parsing() {
        assert_eq!(
            parse_section_header("[remote \"origin\"]"),
            Some(("remote".into(), Some("origin".into())))
        );
        assert_eq!(parse_section_header("[core]"), Some(("core".into(), None)));
    }

    #[test]
    fn regex_matching() {
        assert!(Regex::new("^user\\..*").unwrap().is_match("user.name"));
        assert!(!Regex::new("^user\\..*").unwrap().is_match("core.bare"));
        assert!(
            Regex::new("remote\\.(a|b)\\.url")
                .unwrap()
                .is_match("remote.b.url")
        );
        assert!(Regex::new("[a-z]+\\.x$").unwrap().is_match("abc.x"));
        assert!(!Regex::new("[a-z]+\\.x$").unwrap().is_match("abc.xy"));
    }
}
