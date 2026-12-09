#[path = "../add.rs"]
mod add;
#[path = "../branch.rs"]
mod branch;
#[path = "../catfile.rs"]
mod catfile;
#[path = "../checkout.rs"]
mod checkout;
#[path = "../clean.rs"]
mod clean;
#[path = "../cherry_pick.rs"]
mod cherry_pick;
#[path = "../cli.rs"]
mod cli;
#[path = "../commit.rs"]
mod commit;
#[path = "../config.rs"]
mod config;
#[path = "../diff.rs"]
mod diff;
#[path = "../fastblob.rs"]
mod fastblob;
#[path = "../grep.rs"]
mod grep;
#[path = "../hooks.rs"]
mod hooks;
#[path = "../index.rs"]
mod index;
#[path = "../init.rs"]
mod init;
#[path = "../lsfiles.rs"]
mod lsfiles;
#[path = "../merge.rs"]
mod merge;
#[path = "../log.rs"]
mod log;
#[path = "../network.rs"]
mod network;
#[path = "../plumbing.rs"]
mod plumbing;
#[path = "../remote.rs"]
mod remote;
#[path = "../reflog.rs"]
mod reflog;
#[path = "../repo_safety.rs"]
mod repo_safety;
#[path = "../rebase.rs"]
mod rebase;
#[path = "../restore.rs"]
mod restore;
#[path = "../reset.rs"]
mod reset;
#[path = "../show.rs"]
mod show;
#[path = "../stash.rs"]
mod stash;
#[path = "../rm_mv.rs"]
mod rm_mv;
#[path = "../revparse.rs"]
mod revparse;
#[path = "../status.rs"]
mod status;
#[path = "../tag.rs"]
mod tag;
#[path = "../tree.rs"]
mod tree;

fn main() {
    if let Err(err) = cli::run(std::env::args_os()) {
        eprintln!("rgit: {err:#}");
        std::process::exit(1);
    }
}
