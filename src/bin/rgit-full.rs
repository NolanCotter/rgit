#[path = "../add.rs"]
mod add;
#[path = "../branch.rs"]
mod branch;
#[path = "../checkout.rs"]
mod checkout;
#[path = "../cli.rs"]
mod cli;
#[path = "../commit.rs"]
mod commit;
#[path = "../fastblob.rs"]
mod fastblob;
#[path = "../hooks.rs"]
mod hooks;
#[path = "../index.rs"]
mod index;
#[path = "../init.rs"]
mod init;
#[path = "../log.rs"]
mod log;
#[path = "../network.rs"]
mod network;
#[path = "../repo_safety.rs"]
mod repo_safety;
#[path = "../revparse.rs"]
mod revparse;
#[path = "../status.rs"]
mod status;
#[path = "../tree.rs"]
mod tree;

fn main() {
    if let Err(err) = cli::run(std::env::args_os()) {
        eprintln!("rgit: {err:#}");
        std::process::exit(1);
    }
}
