//! The one table format every listing command prints: header row, aligned columns, last column unpadded.

use crate::colour;

/// `1 file`, `2 files`.
pub fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// How a table is painted: the heading's color and, for the cell at `(row, column)`, its painted text (the same text, with escapes).
pub struct Look<'a> {
    pub heading: String,
    pub cell: &'a dyn Fn(usize, usize, &str) -> Option<String>,
}

/// Hands `print` the look of a table for standard output: none when standard output is not painted.
fn with_stdout_look(header: &[&str], print: impl FnOnce(Option<&Look<'_>>) -> String) -> String {
    if !colour::on(colour::Stream::Out, &["color.ui"]) {
        return print(None);
    }
    print(Some(&Look {
        heading: colour::heading(),
        cell: &|_, column, text| {
            colour::state_cell(header.get(column).copied().unwrap_or_default(), text)
        },
    }))
}

/// Renders `header` and `rows`; every column but the last is padded to its widest cell.
pub fn render(header: &[&str], rows: &[Vec<String>]) -> String {
    build(header, rows, None)
}

/// [`render`] with the painting `look` gives; without its escapes the text is the same.
pub fn render_with(header: &[&str], rows: &[Vec<String>], look: &Look<'_>) -> String {
    build(header, rows, Some(look))
}

/// [`render`] for standard output: painted when standard output is.
pub fn shown(header: &[&str], rows: &[Vec<String>]) -> String {
    with_stdout_look(header, |look| build(header, rows, look))
}

fn build(header: &[&str], rows: &[Vec<String>], look: Option<&Look<'_>>) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |cells: &mut dyn Iterator<Item = &str>, heading: bool, row: usize| {
        let last = widths.len().saturating_sub(1);
        // (text, column, padding after it)
        let mut pieces: Vec<(&str, usize, usize)> = Vec::new();
        for (i, cell) in cells.enumerate() {
            let width = widths.get(i).copied().unwrap_or_default();
            let pad = if i < last {
                width.saturating_sub(cell.chars().count()) + 2
            } else {
                0
            };
            pieces.push((cell, i, pad));
        }
        for piece in pieces.iter_mut().rev() {
            piece.2 = 0;
            piece.0 = piece.0.trim_end();
            if !piece.0.is_empty() {
                break;
            }
        }
        let mut out = String::new();
        for (text, column, pad) in pieces {
            match look {
                Some(l) if heading && !text.is_empty() => {
                    out.push_str(&colour::paint(&l.heading, text));
                }
                Some(l) if !heading => match (l.cell)(row, column, text) {
                    Some(painted) if !text.is_empty() => out.push_str(&painted),
                    _ => out.push_str(text),
                },
                _ => out.push_str(text),
            }
            out.extend(std::iter::repeat_n(' ', pad));
        }
        out
    };
    let mut lines = vec![line(&mut header.iter().copied(), true, 0)];
    lines.extend(
        rows.iter()
            .enumerate()
            .map(|(n, r)| line(&mut r.iter().map(String::as_str), false, n)),
    );
    lines.join("\n")
}

/// Like `render`, with each row's note (a message body) indented four spaces under it.
/// Notes do not affect column widths.
#[cfg(test)]
pub fn render_notes(header: &[&str], rows: &[(Vec<String>, String)]) -> String {
    notes(header, rows, None)
}

fn notes(header: &[&str], rows: &[(Vec<String>, String)], look: Option<&Look<'_>>) -> String {
    let cells: Vec<Vec<String>> = rows.iter().map(|(c, _)| c.clone()).collect();
    let table = build(header, &cells, look);
    let mut lines = table.lines();
    let mut out = vec![lines.next().unwrap_or_default().to_string()];
    for ((_, note), line) in rows.iter().zip(lines) {
        out.push(line.to_string());
        for l in note.trim_end().lines() {
            out.push(if l.trim().is_empty() {
                String::new()
            } else {
                format!("    {l}")
            });
        }
    }
    out.join("\n")
}

/// Prints the table with notes, or `empty` alone when there are no rows.
pub fn show_notes(header: &[&str], rows: &[(Vec<String>, String)], empty: &str) {
    if rows.is_empty() {
        println!("{empty}");
    } else {
        println!(
            "{}",
            with_stdout_look(header, |look| notes(header, rows, look))
        );
    }
}

/// Prints the table, or `empty` alone when there are no rows.
pub fn show(header: &[&str], rows: &[Vec<String>], empty: &str) {
    if rows.is_empty() {
        println!("{empty}");
    } else {
        println!("{}", shown(header, rows));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn columns_align_to_the_widest_cell() {
        let out = render(
            &["MODE", "REV", "PATH"],
            &[
                row(&["exclusive", "r1", "a"]),
                row(&["shared", "r12", "b/c"]),
            ],
        );
        assert_eq!(
            out,
            "MODE       REV  PATH\nexclusive  r1   a\nshared     r12  b/c"
        );
    }

    #[test]
    fn the_last_column_is_not_padded() {
        let out = render(
            &["A", "LAST"],
            &[row(&["x", "short"]), row(&["yy", "a longer one"])],
        );
        assert!(out.lines().all(|l| l == l.trim_end()), "{out:?}");
        assert!(out.ends_with("yy  a longer one"));
    }

    #[test]
    fn an_empty_last_cell_leaves_no_trailing_space() {
        assert_eq!(render(&["A", "B"], &[row(&["x", ""])]), "A  B\nx");
    }

    #[test]
    fn wide_characters_count_as_one_column() {
        let out = render(&["WHO", "N"], &[row(&["a\u{b7}b", "1"])]);
        assert_eq!(out, "WHO  N\na\u{b7}b  1");
    }

    #[test]
    fn notes_indent_under_their_row_without_widening_columns() {
        let rows = vec![
            (row(&["a", "one"]), "first\n\nsecond\n".to_string()),
            (row(&["bb", "two"]), String::new()),
        ];
        assert_eq!(
            render_notes(&["A", "B"], &rows),
            "A   B\na   one\n    first\n\n    second\nbb  two"
        );
    }

    #[test]
    fn no_rows_renders_the_header_only() {
        assert_eq!(render(&["A", "B"], &[]), "A  B");
    }
}
