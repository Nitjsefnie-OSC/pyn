//! A count that rises on one line, for work a person waits for at a terminal.

use std::io::Write;
use std::time::{Duration, Instant};

/// The least time between two counts, so that drawing them costs nothing.
const REDRAW: Duration = Duration::from_millis(100);

/// Draws `label:  45% (63/140)` over itself; dropping it ends the line.
pub(super) struct Meter<W: Write> {
    out: Option<W>,
    label: &'static str,
    done: usize,
    total: usize,
    drawn: Instant,
}

impl<W: Write> Meter<W> {
    /// Counts up to `total` on `out`; without an `out`, or with nothing to count, it writes nothing.
    pub fn new(out: Option<W>, label: &'static str, total: usize) -> Self {
        let mut meter = Self {
            out: out.filter(|_| total > 0),
            label,
            done: 0,
            total,
            drawn: Instant::now(),
        };
        meter.draw("\r");
        meter
    }

    pub fn add(&mut self, count: usize) {
        self.reach(self.done + count);
    }

    /// Counts to `done`, which is less than before when work is done again.
    pub fn reach(&mut self, done: usize) {
        self.done = done;
        if self.drawn.elapsed() >= REDRAW {
            self.draw("\r");
        }
    }

    fn draw(&mut self, end: &str) {
        let Some(out) = &mut self.out else {
            return;
        };
        let (label, done, total) = (self.label, self.done, self.total);
        let percent = done * 100 / total;
        // the work goes on when its count cannot be shown
        let _ = write!(out, "{label}: {percent:>3}% ({done}/{total}){end}");
        let _ = out.flush();
        self.drawn = Instant::now();
    }
}

impl<W: Write> Drop for Meter<W> {
    fn drop(&mut self) {
        self.draw(if self.done == self.total {
            ", done.\n"
        } else {
            "\n"
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(total: usize, counts: &[usize], wait: bool) -> String {
        let mut out = Vec::new();
        let mut meter = Meter::new(Some(&mut out), "Uploading files", total);
        for count in counts {
            if wait {
                std::thread::sleep(REDRAW);
            }
            meter.add(*count);
        }
        drop(meter);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_count_rises_on_one_line_and_ends_it() {
        assert_eq!(
            drawn(3, &[1, 2], true),
            "Uploading files:   0% (0/3)\rUploading files:  33% (1/3)\rUploading files: 100% (3/3)\r\
             Uploading files: 100% (3/3), done.\n"
        );
    }

    #[test]
    fn work_that_stops_early_is_not_called_done() {
        assert!(drawn(3, &[1], false).ends_with("\rUploading files:  33% (1/3)\n"));
    }

    #[test]
    fn nothing_to_count_shows_nothing() {
        assert_eq!(drawn(0, &[], false), "");
    }
}
