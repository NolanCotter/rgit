use anyhow::{Result, bail};
use std::ffi::OsString;

/// Command name, synopsis, and one-line description, in the order shown by `rgit help`.
const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "init",
        "init [--bare] [<directory>]",
        "Create an empty Git repository",
    ),
    (
        "clone",
        "clone <url> [<directory>]",
        "Clone a repository into a new directory",
    ),
    (
        "fetch",
        "fetch [<remote>]",
        "Download objects and refs from a remote",
    ),
    (
        "push",
        "push [<remote>] [<refspec>]",
        "Update remote refs along with objects",
    ),
    ("add", "add <pathspec>...", "Add file contents to the index"),
    (
        "commit",
        "commit [-a] [-m <message>] [--amend]",
        "Record changes to the repository",
    ),
    ("status", "status", "Show the working tree status"),
    ("log", "log [<revision>]", "Show commit logs"),
    ("branch", "branch [-a] [-v] [-u <upstream>] [<name> [<start>]]", "List, create, delete branches"),
    (
        "rev-parse",
        "rev-parse [--verify] [--short[=<n>]] <rev>...",
        "Resolve revisions to object ids",
    ),
    (
        "checkout",
        "checkout [-f] [--detach] [-b <name>] <branch|commit>",
        "Switch branches or restore worktree files",
    ),
    (
        "switch",
        "switch [-f] [-c <name>] <branch>",
        "Switch to a branch",
    ),
    ("ls-files", "ls-files [-s] [-t] [-d] [-m] [<path>...]", "List index files"),
    (
        "grep",
        "grep [-n|--line-number] [-i] [-F] [-l] [-c] [--] <pattern> [<path>...]",
        "Search tracked files for a pattern",
    ),
    ("cat-file", "cat-file (-t|-s|-p|-e) <object>", "Show object contents"),
    ("rm", "rm [-f] [--cached] [-r] <path>...", "Remove files from worktree and index"),
    ("mv", "mv [-f] <source>... <destination>", "Move or rename a tracked file"),
    (
        "diff",
        "diff [--staged] [-M|-C] [--stat|--name-only|--name-status] [<rev> [<rev>]] [-- <path>...]",
        "Show changes between commits, index, and worktree",
    ),
    (
        "show",
        "show [-M|-C] [--stat|--name-only|--name-status] [<rev>] [-- <path>...]",
        "Show a commit, tag, tree, or blob",
    ),
    (
        "merge",
        "merge [--ff-only|--no-ff] <commit>",
        "Join two development histories together",
    ),
    (
        "cherry-pick",
        "cherry-pick [-m <parent>] <commit>",
        "Apply the changes introduced by a commit",
    ),
    (
        "rebase",
        "rebase [--onto <newbase>] [<upstream> [<branch>]]",
        "Reapply commits on top of another base",
    ),
    (
        "restore",
        "restore [--source=<rev>] [--staged] [--worktree] <path>...",
        "Restore worktree and index paths",
    ),
    (
        "reset",
        "reset [--soft|--mixed|--hard] [-q] [<tree-ish>] [-- <path>...]",
        "Reset HEAD and index/worktree to a tree-ish",
    ),
    (
        "tag",
        "tag [-l] [-n[<num>]] [--points-at <rev>] [<pattern>]",
        "List, create, and delete tags",
    ),
    (
        "config",
        "config [--global|--system|--file <f>] [--get|--get-all|--list] <name> [<value>]",
        "Get and set repository configuration",
    ),
    (
        "remote",
        "remote [-v] | add|rm|get-url|set-url|show|prune|set-head ...",
        "Manage remote repository configuration",
    ),
    (
        "stash",
        "stash [push|pop|apply|show|list|drop] [<options>]",
        "Stash tracked changes in a stack",
    ),
    (
        "reflog",
        "reflog [show] [-n <count>] [<ref>] | reflog exists <ref>",
        "Show the reference log of HEAD or a branch",
    ),
    (
        "ls-tree",
        "ls-tree [-r] [-t] [-d] [-l] <tree-ish> [<path>...]",
        "List the contents of a tree object",
    ),
    (
        "hash-object",
        "hash-object [-t <type>] [-w] [--stdin] <file>...",
        "Compute an object id and optionally write the object",
    ),
    (
        "symbolic-ref",
        "symbolic-ref [-q] [--short] <name> [<ref>]",
        "Read or set a symbolic reference",
    ),
    (
        "update-ref",
        "update-ref [-m <reason>] (-d <ref> [<old>] | <ref> <new> [<old>])",
        "Update a reference with an optional old-value check",
    ),
    (
        "clean",
        "clean [-n] [-f] [-d] [-x|-X] [-q] [<pathspec>...]",
        "Remove untracked files from the working tree",
    ),
];

pub fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    let _program = args.next();
    let Some(command) = args.next() else {
        print_usage();
        return Ok(());
    };
    let command = command.to_string_lossy().into_owned();
    let rest = args.collect::<Vec<_>>();
    match command.as_str() {
        "init" => crate::init::run(rest),
        "clone" => crate::network::clone(rest),
        "fetch" => crate::network::fetch(rest),
        "push" => crate::network::push(rest),
        "add" => crate::add::run(rest),
        "commit" => crate::commit::run(rest),
        "status" => crate::status::run(rest),
        "log" => crate::log::run(rest),
        "branch" => crate::branch::run(rest),
        "rev-parse" => crate::revparse::run(rest),
        "checkout" => crate::checkout::run(rest, crate::checkout::Mode::Checkout),
        "switch" => crate::checkout::run(rest, crate::checkout::Mode::Switch),
        "ls-files" => crate::lsfiles::run(rest),
        "grep" => crate::grep::run(rest),
        "cat-file" => crate::catfile::run(rest),
        "rm" => crate::rm_mv::run_rm(rest),
        "mv" => crate::rm_mv::run_mv(rest),
        "diff" => crate::diff::run(rest),
        "show" => crate::show::run(rest),
        "merge" => crate::merge::run(rest),
        "cherry-pick" => crate::cherry_pick::run(rest),
        "rebase" => crate::rebase::run(rest),
        "restore" => crate::restore::run(rest),
        "reset" => crate::reset::run(rest),
        "tag" => crate::tag::run(rest),
        "config" => crate::config::run(rest),
        "remote" => crate::remote::run(rest),
        "stash" => crate::stash::run(rest),
        "reflog" => crate::reflog::run(rest),
        "ls-tree" => crate::plumbing::run_lstree(rest),
        "hash-object" => crate::plumbing::run_hashobject(rest),
        "symbolic-ref" => crate::plumbing::run_symbolicref(rest),
        "update-ref" => crate::plumbing::run_updateref(rest),
        "clean" => crate::clean::run(rest),
        "help" => help(rest),
        "--help" | "-h" => {
            print_usage();
            Ok(())
        }
        "--version" | "-V" | "version" => {
            println!("rgit {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => bail!("unknown command `{command}`\n\n{}", usage()),
    }
}

fn help(args: Vec<OsString>) -> Result<()> {
    let Some(topic) = args.first() else {
        print_usage();
        return Ok(());
    };
    if args.len() > 1 {
        bail!("too many arguments for `rgit help`\n\n{}", usage());
    }
    let topic = topic.to_string_lossy();
    match topic.as_ref() {
        "init" => crate::init::run(vec![OsString::from("--help")]),
        _ => match COMMANDS.iter().find(|(name, _, _)| *name == topic.as_ref()) {
            Some((_, synopsis, description)) => {
                println!("usage: rgit {synopsis}\n\n{description}");
                Ok(())
            }
            None => bail!("unknown command `{topic}`\n\n{}", usage()),
        },
    }
}

fn usage() -> String {
    let mut text = String::from("usage: rgit <command> [args]\n\nCommands:\n");
    for (_, synopsis, description) in COMMANDS {
        text.push_str(&format!("  {synopsis:<32} {description}\n"));
    }
    text.push_str(
        "\nOptions:\n  -h, --help     Show this help\n  -V, --version  Show version\n\
         \nRun `rgit help <command>` for command-specific help.",
    );
    text
}

fn print_usage() {
    println!("{}", usage());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_lists_every_milestone_command() {
        let usage = usage();

        for (name, _, _) in COMMANDS {
            assert!(usage.contains(*name), "`{name}` missing from usage");
        }
    }

    #[test]
    fn unknown_command_is_an_error() {
        let err = run([OsString::from("rgit"), OsString::from("nope")].into_iter()).unwrap_err();

        assert!(err.to_string().contains("unknown command `nope`"));
    }

    #[test]
    fn help_rejects_more_than_one_topic() {
        let err = run([
            OsString::from("rgit"),
            OsString::from("help"),
            OsString::from("init"),
            OsString::from("extra"),
        ]
        .into_iter())
        .unwrap_err();

        assert!(err.to_string().contains("too many arguments"));
    }
}
