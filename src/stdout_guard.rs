//! Turn a failed write to stdout or stderr into an ordinary exit.
//!
//! `println!` panics when the stream cannot be written. For a command-line
//! tool that is an everyday event, not a bug: `mcp-repl ... | head -1` closes
//! the pipe after one line, and a redirect can land on a full disk. A panic
//! there printed a Rust backtrace hint and exited 101, a status outside the
//! documented set, so a script could not tell a satisfied reader from a crash.

use crate::exit_status::{self, ExitStatus};

const STDOUT: &str = "failed printing to stdout: ";
const STDERR: &str = "failed printing to stderr: ";

/// What a panic message says about the stream it could not write.
#[derive(Debug, PartialEq, Eq)]
enum WriteFailure<'a> {
    /// The reader went away. Nothing is wrong and nothing is left to say.
    ReaderGone,
    /// The stream is there but refuses bytes (a full disk, an I/O error).
    Unwritable(&'a str),
}

fn classify(message: &str) -> Option<WriteFailure<'_>> {
    let cause = message
        .strip_prefix(STDOUT)
        .or_else(|| message.strip_prefix(STDERR))?;
    // EPIPE on Unix; ERROR_BROKEN_PIPE and ERROR_NO_DATA on Windows.
    let reader_gone = ["(os error 32)", "(os error 109)", "(os error 232)"]
        .iter()
        .any(|code| cause.ends_with(code))
        && (cfg!(windows) || cause.ends_with("(os error 32)"));
    Some(if reader_gone {
        WriteFailure::ReaderGone
    } else {
        WriteFailure::Unwritable(cause)
    })
}

/// Install the hook. Every other panic keeps the default report.
pub(crate) fn install() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        match classify(message) {
            // The reader has what it wanted. Keep the status the run had
            // earned so far, as if the remaining output had been written.
            Some(WriteFailure::ReaderGone) => std::process::exit(exit_status::current().code()),
            Some(WriteFailure::Unwritable(cause)) => {
                use std::io::Write;
                // Best effort: stderr may be the stream that failed.
                let _ = writeln!(std::io::stderr(), "error: could not write output: {cause}");
                std::process::exit(ExitStatus::Transport.code());
            }
            None => default(info),
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_closed_pipe_is_a_reader_that_left_not_a_failure() {
        assert_eq!(
            classify("failed printing to stdout: Broken pipe (os error 32)"),
            Some(WriteFailure::ReaderGone)
        );
    }

    #[test]
    fn a_full_disk_is_reported_with_its_cause() {
        assert_eq!(
            classify("failed printing to stdout: No space left on device (os error 28)"),
            Some(WriteFailure::Unwritable(
                "No space left on device (os error 28)"
            ))
        );
    }

    #[test]
    fn any_other_panic_is_left_alone() {
        assert_eq!(classify("index out of bounds"), None);
        assert_eq!(classify(""), None);
    }
}
