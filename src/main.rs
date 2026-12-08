//! Small hot-path entry point.
//!
//! Init/add/commit have a conservative dependency-free implementation here.
//! Unknown or complex cases are forwarded to the full implementation with
//! `execvp`, so forwarding costs no extra process in the common cold path.

mod hotcmd;
mod hotcore;

use std::ffi::{CString, OsString};
use std::process::exit;

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = run_hot(&args) {
        exit(code);
    }
    exec_full(&args);
}

fn run_hot(args: &[OsString]) -> Option<i32> {
    let command = args.first()?;
    let rest = &args[1..];
    let result = match command.to_string_lossy().as_ref() {
        "init" => hotcmd::init(rest),
        "add" => hotcmd::add(rest),
        "commit" => hotcmd::commit(rest),
        "batch" => hotcmd::batch(rest),
        "--version" | "-V" | "version" => {
            println!("rgit 0.1.0");
            return Some(0);
        }
        _ => return None,
    };
    match result {
        Ok(hotcmd::Action::Done(code)) => Some(code),
        Ok(hotcmd::Action::Fallback) => None,
        Err(err) => {
            eprintln!("rgit: {err}");
            Some(1)
        }
    }
}

#[cfg(unix)]
fn exec_full(args: &[OsString]) -> ! {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn execvp(file: *const std::ffi::c_char, argv: *const *const std::ffi::c_char) -> i32;
    }

    let sibling = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.join("rgit-full")))
        .filter(|path| path.is_file());
    let mut programs = Vec::new();
    if let Some(path) = sibling {
        programs.push(path.as_os_str().as_bytes().to_vec());
    }
    programs.push(b"rgit-full".to_vec());
    programs.push(b"git".to_vec());

    let program_name = CString::new("rgit").expect("fixed program name");
    let mut argv_storage = vec![program_name];
    for arg in args {
        match CString::new(arg.as_bytes()) {
            Ok(arg) => argv_storage.push(arg),
            Err(_) => {
                eprintln!("rgit: argument contains a NUL byte");
                exit(1);
            }
        }
    }
    let argv_ptrs: Vec<*const std::ffi::c_char> = argv_storage
        .iter()
        .map(|arg| arg.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();

    for program in programs {
        let Ok(program) = CString::new(program) else {
            continue;
        };
        unsafe {
            execvp(program.as_ptr(), argv_ptrs.as_ptr());
        }
    }
    eprintln!("rgit: failed to execute rgit-full or system git");
    exit(1);
}

#[cfg(not(unix))]
fn exec_full(_args: &[OsString]) -> ! {
    eprintln!("rgit: this hot binary currently requires a Unix platform");
    exit(1);
}
