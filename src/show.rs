//! `rgit show` - show a commit (header, message, and diff vs its parent).
//!
//! For root commits the diff is against the empty tree; merge commits print
//! header and message only, matching Git's default. Blobs print raw, trees
//! print as a listing, and annotated tags print their tag header followed by
//! the tagged commit. `--stat`, `--name-only`, `--name-status` and `-U<n>`
//! format the diff section as in `git diff`, and pathspecs after the revision
//! (or `--`) restrict it.
//!
//! Signature headers beyond author/date (e.g. GPG signatures) are not printed.

use anyhow::{Context, Result, anyhow, bail};
use bstr::ByteSlice;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit show [--stat|--name-only|--name-status] [-U<n>] [-M[<n>]|-C[<n>]|-B[<n>[/<m>]]|--no-renames] [<rev>] [-- <path>...]";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Output {
    Patch,
    Stat,
    NameOnly,
    NameStatus,
}

struct Options {
    output: Output,
    context: u32,
    rename_ops: Vec<crate::diff::RenameOp>,
    rev: Option<String>,
    paths: Vec<Vec<u8>>,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let rename_options = crate::diff::resolve_rename_options(&repo, &options.rename_ops)?;
    let spec = options.rev.as_deref().unwrap_or("HEAD");
    let prefix = crate::index::current_prefix(&repo);
    let pathspecs: Vec<Vec<u8>> = options
        .paths
        .iter()
        .map(|p| {
            if prefix.is_empty() || p.is_empty() {
                p.clone()
            } else {
                let mut next = prefix.clone();
                next.extend_from_slice(p);
                next
            }
        })
        .collect();

    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("invalid object name '{spec}'"))?;
    let object = repo.find_object(id)?;
    let mut stdout = std::io::stdout().lock();
    let mut warning: Option<String> = None;
    let result = match object.kind {
        gix::object::Kind::Blob => {
            stdout.write_all(&object.data)?;
            Ok(())
        }
        gix::object::Kind::Tree => {
            write_tree_listing(&object.data, object.id.kind(), spec, &mut stdout)
        }
        gix::object::Kind::Tag => {
            write_tag_header(&object.data, &mut stdout)?;
            let commit = object.peel_to_commit().context("tag does not point to a commit")?;
            warning = write_commit(
                &repo,
                commit.id,
                &options,
                &rename_options,
                &pathspecs,
                &mut stdout,
            )?;
            Ok(())
        }
        gix::object::Kind::Commit => {
            warning = write_commit(&repo, id, &options, &rename_options, &pathspecs, &mut stdout)?;
            Ok(())
        }
    };
    drop(stdout);
    if let Some(warning) = warning {
        eprint!("{warning}");
    }
    result
}

fn write_commit(
    repo: &gix::Repository,
    commit_id: gix::ObjectId,
    options: &Options,
    rename_options: &crate::diff::ResolvedRenameOptions,
    pathspecs: &[Vec<u8>],
    out: &mut dyn Write,
) -> Result<Option<String>> {
    let object = repo.find_object(commit_id)?;
    let commit = object
        .peel_to_commit()
        .context("object is not a commit")?;
    let author = commit.author().context("commit has no author")?;
    writeln!(out, "commit {commit_id}")?;
    let parents: Vec<gix::ObjectId> = commit.parent_ids().map(|id| id.detach()).collect();
    if parents.len() > 1 {
        let shorts: Vec<String> = parents.iter().map(|p| crate::diff::abbreviate(repo, *p)).collect();
        writeln!(out, "Merge: {}", shorts.join(" "))?;
    }
    writeln!(
        out,
        "Author: {} <{}>",
        author.name.to_str_lossy(),
        author.email.to_str_lossy()
    )?;
    let author_time = author.time().unwrap_or_default();
    writeln!(
        out,
        "Date:   {}",
        format_git_time(author_time.seconds, author_time.offset / 60)
    )?;
    writeln!(out)?;

    let text = match commit.message_raw() {
        Ok(message) => message.to_str_lossy().into_owned(),
        Err(_) => String::new(),
    };
    let trimmed = text.trim_end_matches('\n');
    if !trimmed.is_empty() {
        for line in trimmed.lines() {
            // Git indents every message line with four spaces, including
            // blank ones (which therefore carry trailing spaces).
            writeln!(out, "    {line}")?;
        }
    }

    let parents: Vec<gix::ObjectId> = commit.parent_ids().map(|id| id.detach()).collect();
    if parents.len() > 1 {
        // Merge commit: Git prints no diff by default, just a blank line
        // after the message.
        writeln!(out)?;
        return Ok(None);
    }
    let after_map = crate::diff::tree_map_for_spec(repo, &commit_id.to_string())?;
    let before_map: BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)> = match parents.first() {
        Some(parent) => crate::diff::tree_map_for_spec(repo, &parent.to_string())?,
        None => BTreeMap::new(),
    };
    // Pathspecs filter each side before rename detection, as in Git.
    let (changes, warning) = crate::diff::changes_between_maps_with_options(
        repo,
        &before_map,
        &after_map,
        pathspecs,
        rename_options,
    )?;
    if changes.is_empty() {
        return Ok(warning);
    }
    writeln!(out)?;
    match options.output {
        Output::Patch => {
            for change in &changes {
                crate::diff::write_patch(repo, change, options.context, out)?;
            }
        }
        Output::Stat => crate::diff::write_stat(&changes, out)?,
        Output::NameOnly => crate::diff::write_name_output(&changes, false, out)?,
        Output::NameStatus => crate::diff::write_name_output(&changes, true, out)?,
    }
    Ok(warning)
}

fn write_tag_header(data: &[u8], out: &mut dyn Write) -> Result<()> {
    // Parse the raw tag object: header lines, blank line, then the message.
    let text = String::from_utf8_lossy(data).into_owned();
    let mut headers = text.splitn(2, "\n\n");
    let header_block = headers.next().unwrap_or(&text);
    let message = headers.next().unwrap_or("");
    let mut tag_name: Option<String> = None;
    let mut tagger_line: Option<String> = None;
    for line in header_block.lines() {
        if let Some(rest) = line.strip_prefix("tag ") {
            tag_name = Some(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("tagger ") {
            tagger_line = Some(rest.to_owned());
        }
    }
    writeln!(out, "tag {}", tag_name.as_deref().unwrap_or(""))?;
    if let Some(tagger) = &tagger_line {
        // Format: `Name <email> <seconds> <±HHMM>`.
        let mut parts = tagger.rsplitn(2, ' ');
        let offset_text = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        let mut rest_parts = rest.rsplitn(2, ' ');
        let seconds_text = rest_parts.next().unwrap_or("");
        let identity = rest_parts.next().unwrap_or(rest);
        writeln!(out, "Tagger: {identity}")?;
        if let (Ok(seconds), Some(offset)) = (seconds_text.parse::<i64>(), parse_offset(offset_text)) {
            writeln!(out, "Date:   {}", format_git_time(seconds, offset))?;
        }
    }
    writeln!(out)?;
    if !message.is_empty() {
        out.write_all(message.as_bytes())?;
        if !message.ends_with('\n') {
            writeln!(out)?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn parse_offset(text: &str) -> Option<i32> {
    let bytes = text.as_bytes();
    if bytes.len() != 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours: i32 = text[1..3].parse().ok()?;
    let minutes: i32 = text[3..5].parse().ok()?;
    Some(sign * (hours * 60 + minutes))
}

fn write_tree_listing(data: &[u8], hash: gix::hash::Kind, spec: &str, out: &mut dyn Write) -> Result<()> {
    // `git show <tree>` prints `tree <rev>`, a blank line, then entry names.
    let tree = gix_object::TreeRef::from_bytes(data, hash)
        .context("corrupt tree object")?;
    writeln!(out, "tree {spec}")?;
    writeln!(out)?;
    for entry in tree.entries {
        writeln!(out, "{}", entry.filename)?;
    }
    Ok(())
}

/// Format a signature time the way Git's default date format does, e.g.
/// `Thu Apr 7 22:13:13 2005 +0200` (offset in minutes).
fn format_git_time(seconds: i64, offset_minutes: i32) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local = seconds + i64::from(offset_minutes) * 60;
    let days = local.div_euclid(86_400);
    let sod = local.rem_euclid(86_400);
    let weekday = WEEKDAYS[(days + 4).rem_euclid(7) as usize];
    let (year, month, day) = civil_from_days(days);
    let (hh, mm, ss) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.abs();
    format!(
        "{weekday} {} {day} {hh:02}:{mm:02}:{ss:02} {year} {sign}{:02}{:02}",
        MONTHS[(month - 1) as usize],
        abs / 60,
        abs % 60,
    )
}

/// Days since 1970-01-01 -> (year, month 1-12, day 1-31). Howard Hinnant's
/// civil-from-days algorithm.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        output: Output::Patch,
        context: 3,
        rename_ops: Vec::new(),
        rev: None,
        paths: Vec::new(),
    };
    let mut parse_options = true;
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--" => {
                    parse_options = false;
                    continue;
                }
                "--stat" => options.output = Output::Stat,
                "--name-only" => options.output = Output::NameOnly,
                "--name-status" => options.output = Output::NameStatus,
                "-p" | "--patch" => options.output = Output::Patch,
                _ => {
                    if let Some(rest) = arg.strip_prefix("--unified=") {
                        options.context = parse_context(rest)?;
                        continue;
                    }
                    if let Some(result) =
                        crate::diff::parse_rename_long_option(&arg, &mut options.rename_ops)
                    {
                        result?;
                        continue;
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        let token = &arg[1..];
                        let mut consumed = false;
                        for (pos, ch) in token.char_indices() {
                            let rest = &token[pos + ch.len_utf8()..];
                            match ch {
                                'h' => return Ok(None),
                                'p' => options.output = Output::Patch,
                                'U' => {
                                    options.context = parse_context(rest)?;
                                    consumed = true;
                                    break;
                                }
                                'M' => {
                                    options
                                        .rename_ops
                                        .push(crate::diff::find_renames_op(rest)?);
                                    consumed = true;
                                    break;
                                }
                                'C' => {
                                    options
                                        .rename_ops
                                        .push(crate::diff::find_copies_op(rest)?);
                                    consumed = true;
                                    break;
                                }
                                'B' => {
                                    options
                                        .rename_ops
                                        .push(crate::diff::break_rewrites_op(rest)?);
                                    consumed = true;
                                    break;
                                }
                                'l' => {
                                    let value = if rest.is_empty() {
                                        iter.next()
                                            .map(|v| v.to_string_lossy().into_owned())
                                            .ok_or_else(|| anyhow!("option `l` requires a value"))?
                                    } else {
                                        rest.to_owned()
                                    };
                                    options
                                        .rename_ops
                                        .push(crate::diff::RenameOp::RenameLimit(
                                            parse_rename_limit(&value)?,
                                        ));
                                    consumed = true;
                                    break;
                                }
                                _ => {
                                    bail!("unsupported show argument `{arg}`\n\n{USAGE}");
                                }
                            }
                        }
                        if !consumed && token.is_empty() {
                            push_operand(&mut options, &arg);
                        }
                        continue;
                    }
                    push_operand(&mut options, &arg);
                }
            }
        } else {
            options.paths.push(arg.replace('\\', "/").into_bytes());
        }
    }
    Ok(Some(options))
}

fn parse_rename_limit(value: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .map_err(|_| anyhow!("invalid rename limit `{value}`"))
}

fn push_operand(options: &mut Options, arg: &str) {
    if options.rev.is_none() {
        options.rev = Some(arg.to_owned());
    } else {
        options.paths.push(arg.replace('\\', "/").into_bytes());
    }
}

fn parse_context(value: &str) -> Result<u32> {
    value
        .parse::<u32>()
        .map_err(|_| anyhow!("invalid context size `{value}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_show_forms() {
        let opts = parse_args(&args(&[])).unwrap().expect("opts");
        assert!(opts.rev.is_none());

        let opts = parse_args(&args(&["--stat", "HEAD~1"])).unwrap().expect("opts");
        assert_eq!(opts.output, Output::Stat);
        assert_eq!(opts.rev.as_deref(), Some("HEAD~1"));

        let opts = parse_args(&args(&["HEAD", "--", "a.txt"])).unwrap().expect("opts");
        assert_eq!(opts.paths, [b"a.txt".to_vec()]);

        let opts = parse_args(&args(&["-U0", "HEAD", "b.txt"])).unwrap().expect("opts");
        assert_eq!(opts.context, 0);
        assert_eq!(opts.paths, [b"b.txt".to_vec()]);

        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn formats_git_dates() {
        // 2005-04-07T22:13:13+02:00 (the test harness fixed date).
        assert_eq!(
            format_git_time(1_112_904_793, 120),
            "Thu Apr 7 22:13:13 2005 +0200"
        );
        assert_eq!(format_git_time(0, 0), "Thu Jan 1 00:00:00 1970 +0000");
        assert_eq!(format_git_time(0, -300), "Wed Dec 31 19:00:00 1969 -0500");
    }
}
