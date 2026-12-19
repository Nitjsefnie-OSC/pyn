//! Ends a long-running command soon after the reader of its output is gone, without waiting for the next write.

use std::time::Duration;

const CHECK_EVERY: Duration = Duration::from_secs(2);

/// Checks standard output every few seconds; once its pipe has no reader the process exits quietly.
/// A terminal or a file is never treated as closed. Windows has no safe check: an empty write there looks like the end to a live reader.
pub fn end_when_stdout_closes() {
    if !is_pipe() {
        return;
    }
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(CHECK_EVERY);
            if closed() {
                crate::workspace_lock::exit(0);
            }
        }
    });
}

#[cfg(unix)]
fn is_pipe() -> bool {
    use rustix::fs::FileType;
    rustix::fs::fstat(rustix::stdio::stdout()).is_ok_and(|s| {
        matches!(
            FileType::from_raw_mode(s.st_mode),
            FileType::Fifo | FileType::Socket
        )
    })
}

#[cfg(unix)]
fn closed() -> bool {
    use rustix::event::{PollFd, PollFlags, poll};
    let out = rustix::stdio::stdout();
    let mut fds = [PollFd::new(&out, PollFlags::empty())];
    let zero = rustix::event::Timespec::default();
    poll(&mut fds, Some(&zero)).is_ok()
        && fds[0]
            .revents()
            .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
}

#[cfg(not(unix))]
fn is_pipe() -> bool {
    false
}

#[cfg(not(unix))]
fn closed() -> bool {
    false
}
