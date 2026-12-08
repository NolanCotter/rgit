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
        "commit -m <message>",
        "Record changes to the repository",
    ),
    ("status", "status", "Show the working tree status"),
    ("log", "log [<revision>]", "Show commit logs"),
    ("branch", "branch [-a] [-v] [<name> [<start>]]", "List, create, delete branches"),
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
    ("cat-file", "cat-file (-t|-s|-p|-e) <object>", "Show object contents"),
    ("rm", "rm [-f] [--cached] [-r] <path>...", "Remove files from worktree and index"),
    ("mv", "mv [-f] <source>... <destination>", "Move or rename a tracked file"),
    (
        "diff",
        "diff [--staged] [--stat|--name-only|--name-status] [<rev> [<rev>]] [-- <path>...]",
        "Show changes between commits, index, and worktree",
    ),
    (
        "show",
        "show [--stat|--name-only|--name-status] [<rev>] [-- <path>...]",
        "Show a commit, tag, tree, or blob",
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
        "cat-file" => crate::catfile::run(rest),
        "rm" => crate::rm_mv::run_rm(rest),
        "mv" => crate::rm_mv::run_mv(rest),
        "diff" => crate::diff::run(rest),
        "show" => crate::show::run(rest),
        "reset" => crate::reset::run(rest),
        "tag" => crate::tag::run(rest),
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
