//! `println!`, `print!` and `eprintln!` for the whole crate. They replace
//! std's, which panic when nobody reads the output any more: `bork issue
//! start ... | head -1` would stop halfway, with the card saved but no
//! worktree or agent. Here a closed pipe only loses the text.
//!
//! Commands bork runs with their output shown to the user have the same
//! problem, see `external::run::shown`.

use std::fmt::Arguments;
use std::io::{ErrorKind, Write};

macro_rules! print {
    ($($arg:tt)*) => { $crate::output::to_stdout(format_args!($($arg)*)) };
}

macro_rules! println {
    () => { $crate::output::to_stdout(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::output::to_stdout(format_args!("{}\n", format_args!($($arg)*))) };
}

macro_rules! eprintln {
    () => { $crate::output::to_stderr(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::output::to_stderr(format_args!("{}\n", format_args!($($arg)*))) };
}

pub fn to_stdout(text: Arguments) {
    // Only std's macro goes through the test harness's output capture.
    if cfg!(test) {
        std::print!("{text}");
        return;
    }
    check(std::io::stdout().write_fmt(text), "stdout");
}

pub fn to_stderr(text: Arguments) {
    if cfg!(test) {
        std::eprint!("{text}");
        return;
    }
    check(std::io::stderr().write_fmt(text), "stderr");
}

/// Any other failure (a full disk behind `> file`) still panics like std's.
fn check(result: std::io::Result<()>, stream: &str) {
    match result {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => {
            panic!("failed printing to {stream}: {error}")
        }
        _ => {}
    }
}
