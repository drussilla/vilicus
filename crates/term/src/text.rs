//! Reading text off the screen as shown: ranges, words, logical lines and links. UI-free.

/// A cell of the screen as shown (scroll position applied). `Ord` is row-major.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub row: u16,
    pub col: u16,
}

/// A link found on the screen; cell bounds are inclusive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    pub start: Pos,
    pub end: Pos,
}

/// One character of a logical line with the cells it covers (two for a wide character).
#[derive(Clone, Copy)]
struct Item {
    ch: char,
    start: Pos,
    end: Pos,
}

/// The rows of a logical line (wrapped rows joined) and its characters.
fn logical(vt: &vt100::Screen, row: u16) -> (u16, u16, Vec<Item>) {
    let (rows, cols) = vt.size();
    let (rows, cols) = (rows.get(), cols.get());
    let row = row.min(rows - 1);
    let mut first = row;
    while first > 0 && vt.row_wrapped(first - 1) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < rows && vt.row_wrapped(last) {
        last += 1;
    }
    let mut items = Vec::new();
    for r in first..=last {
        for c in 0..cols {
            let Some(cell) = vt.cell(r, c) else { continue };
            if cell.is_wide_continuation() {
                continue;
            }
            let start = Pos { row: r, col: c };
            let end = Pos {
                row: r,
                col: if cell.is_wide() { c + 1 } else { c },
            };
            let text = cell.contents();
            if text.is_empty() {
                items.push(Item {
                    ch: ' ',
                    start,
                    end,
                });
            }
            items.extend(text.chars().map(|ch| Item { ch, start, end }));
        }
    }
    (first, last, items)
}

fn index_at(items: &[Item], at: Pos) -> Option<usize> {
    items
        .iter()
        .position(|i| i.start.row == at.row && i.start.col <= at.col && at.col <= i.end.col)
}

/// Text of the cells from `a` to `b`, both inclusive, in either order. Wrapped rows are
/// joined without a newline, other rows end with one, and spaces at the end of each line
/// are dropped.
pub fn text_between(vt: &vt100::Screen, a: Pos, b: Pos) -> String {
    // Screen sizes are at least 1x1 (NonZeroU16), so the clamp cannot underflow.
    let (rows, cols) = vt.size();
    let clamp = |p: Pos| Pos {
        row: p.row.min(rows.get() - 1),
        col: p.col.min(cols.get() - 1),
    };
    let (a, b) = (clamp(a), clamp(b));
    let (s, e) = if a <= b { (a, b) } else { (b, a) };
    let raw = vt.contents_between(s.row, s.col, e.row, e.col.saturating_add(1));
    let mut lines: Vec<&str> = raw.split('\n').map(|l| l.trim_end_matches(' ')).collect();
    // Nothing after the last selected cell.
    while lines.len() > 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    lines.join("\n")
}

fn is_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '`' | ',' | ';' | '|'
        )
        || ('\u{2500}'..='\u{257F}').contains(&c)
}

/// The word under `at` (inclusive bounds within its logical line); `None` on a blank or
/// delimiter cell.
pub fn word_at(vt: &vt100::Screen, at: Pos) -> Option<(Pos, Pos)> {
    let (_, _, items) = logical(vt, at.row);
    let i = index_at(&items, at)?;
    if is_delimiter(items[i].ch) {
        return None;
    }
    let mut lo = i;
    while lo > 0 && !is_delimiter(items[lo - 1].ch) {
        lo -= 1;
    }
    let mut hi = i;
    while hi + 1 < items.len() && !is_delimiter(items[hi + 1].ch) {
        hi += 1;
    }
    Some((items[lo].start, items[hi].end))
}

/// The logical line containing `row`: its first row at column 0 to its last row at the
/// last column.
pub fn line_at(vt: &vt100::Screen, row: u16) -> (Pos, Pos) {
    let cols = vt.size().1.get();
    let (first, last, _) = logical(vt, row);
    (
        Pos { row: first, col: 0 },
        Pos {
            row: last,
            col: cols - 1,
        },
    )
}

fn is_link_char(c: char) -> bool {
    c.is_ascii_graphic() && !matches!(c, '<' | '>' | '"' | '\'' | '`')
}

fn scheme_len(chars: &[char]) -> Option<usize> {
    let starts = |s: &str| {
        chars.len() >= s.len()
            && chars
                .iter()
                .zip(s.chars())
                .all(|(c, p)| c.to_ascii_lowercase() == p)
    };
    if starts("https://") {
        Some(8)
    } else if starts("http://") {
        Some(7)
    } else {
        None
    }
}

/// The `http://` / `https://` link whose cells contain `at`.
pub fn link_at(vt: &vt100::Screen, at: Pos) -> Option<Link> {
    let (_, last, items) = logical(vt, at.row);
    // The line continues below the last visible row (scrolled back): the link would be cut
    // short, so it is not offered.
    if last + 1 == vt.size().0.get() && vt.row_wrapped(last) {
        return None;
    }
    let at_i = index_at(&items, at)?;
    let chars: Vec<char> = items.iter().map(|i| i.ch).collect();
    let mut i = 0;
    while i < chars.len() {
        let Some(scheme) = scheme_len(&chars[i..]) else {
            i += 1;
            continue;
        };
        let mut end = i + scheme;
        while end < chars.len() && is_link_char(chars[end]) {
            end += 1;
        }
        // Drop trailing punctuation and closers without an opening partner. Counted once, then
        // decremented as characters go, so a long run of closers stays linear.
        let mut counts = [0usize; 6]; // ( ) [ ] { }
        let slot = |c: char| "()[]{}".find(c);
        for &c in &chars[i..end] {
            if let Some(k) = slot(c) {
                counts[k] += 1;
            }
        }
        while end > i + scheme {
            let last = chars[end - 1];
            let drop = match last {
                '.' | ',' | ';' | ':' | '!' | '?' => true,
                ')' => counts[1] > counts[0],
                ']' => counts[3] > counts[2],
                '}' => counts[5] > counts[4],
                _ => false,
            };
            if !drop {
                break;
            }
            if let Some(k) = slot(last) {
                counts[k] -= 1;
            }
            end -= 1;
        }
        if end > i + scheme {
            if (i..end).contains(&at_i) {
                return Some(Link {
                    url: chars[i..end].iter().collect(),
                    start: items[i].start,
                    end: items[end - 1].end,
                });
            }
            if at_i < end {
                return None;
            }
            i = end;
        } else {
            i += scheme;
        }
    }
    None
}

/// A literal path on a logical terminal line. Resolution is the source helper's job.
pub fn file_at(vt: &vt100::Screen, at: Pos) -> Option<Link> {
    let (_, last, items) = logical(vt, at.row);
    if last + 1 == vt.size().0.get() && vt.row_wrapped(last) {
        return None;
    }
    let index = index_at(&items, at)?;
    let mut i = 0;
    while i < items.len() {
        let c = items[i].ch;
        let in_word = |i: usize| items.get(i).is_some_and(|v| v.ch.is_alphanumeric());
        // A ' right after a letter is an apostrophe ("agent's"), not an opening quote.
        let quoted = matches!(c, '"' | '\x60') || (c == '\'' && (i == 0 || !in_word(i - 1)));
        let (start, mut end) = if quoted {
            let start = i + 1;
            // Nor does a ' before a letter close one.
            let closes = |k: usize| items[k].ch == c && (c != '\'' || !in_word(k + 1));
            let Some(len) = (start..items.len()).position(closes) else {
                i += 1;
                continue;
            };
            i = start + len + 1;
            (start, i - 1)
        } else {
            if is_delimiter(c) {
                i += 1;
                continue;
            }
            let start = i;
            while i < items.len() && !is_delimiter(items[i].ch) {
                i += 1;
            }
            (start, i)
        };
        if !(start..end).contains(&index) {
            continue;
        }
        let mut path: String = items[start..end].iter().map(|v| v.ch).collect();
        if !quoted {
            path.truncate(path.trim_end_matches(['.', ':', '!', '?']).len());
            // Rust and other compiler diagnostics append :line or :line:column.
            for _ in 0..2 {
                let Some((file, number)) = path.rsplit_once(':') else {
                    break;
                };
                if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                    break;
                }
                path.truncate(file.len());
            }
            end = start + path.chars().count();
        }
        let path_like = path.contains(['/', '\\'])
            || path
                .rsplit_once('.')
                .is_some_and(|(_, ext)| !ext.is_empty() && ext.chars().all(char::is_alphanumeric));
        if index < end && path_like && !path.contains("://") && !path.ends_with(['/', '\\']) {
            return Some(Link {
                url: path,
                start: items[start].start,
                end: items[end - 1].end,
            });
        }
        break;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Screen;

    fn pos(row: u16, col: u16) -> Pos {
        Pos { row, col }
    }

    #[test]
    fn file_paths_follow_soft_wraps_quotes_and_diagnostic_suffixes() {
        let mut s = Screen::new(16, 8, 0);
        s.process(b"see \"C:\\My Files\\report.pdf\"\r\nsrc/main.rs:42:7\r\nhttps://host/foo.pdf");
        assert_eq!(
            file_at(s.vt(), pos(1, 4)).unwrap().url,
            r"C:\My Files\report.pdf"
        );
        let file = file_at(s.vt(), pos(2, 1)).unwrap();
        assert_eq!((file.url.as_str(), file.end), ("src/main.rs", pos(2, 10)));
        assert!(file_at(s.vt(), pos(2, 13)).is_none());
        assert!(file_at(s.vt(), pos(4, 1)).is_none());
    }

    #[test]
    fn apostrophes_around_a_file_path_are_not_quotes() {
        let mut s = Screen::new(60, 2, 0);
        s.process(b"it's in src/main.rs, the users' copy isn't");
        let file = file_at(s.vt(), pos(0, 10)).unwrap();
        assert_eq!(
            (file.url.as_str(), file.start, file.end),
            ("src/main.rs", pos(0, 8), pos(0, 18))
        );
        assert_eq!(file_at(s.vt(), pos(0, 6)), None);
    }

    #[test]
    fn a_file_path_between_rows_painted_to_the_full_width_is_found_alone() {
        // Rows painted to the last column without a newline count as wrapped.
        let mut s = Screen::new(40, 6, 0);
        for row in [
            "It appears in the agent's prompt.",
            "",
            r"  C:\Users\me\file-drop.png",
            "",
            "The app types the file's full path.",
        ] {
            s.process(format!("{row:<40}").as_bytes());
        }
        assert!((0..4).all(|row| s.vt().row_wrapped(row)));
        let file = file_at(s.vt(), pos(2, 10)).unwrap();
        assert_eq!(
            (file.url.as_str(), file.start, file.end),
            (r"C:\Users\me\file-drop.png", pos(2, 2), pos(2, 26))
        );
        assert_eq!(file_at(s.vt(), pos(0, 30)), None);
    }

    #[test]
    fn single_quoted_file_paths_keep_spaces_and_apostrophes() {
        let mut s = Screen::new(60, 2, 0);
        s.process(br"don't open 'C:\Bob's Files\a b.pdf', it's old");
        let file = file_at(s.vt(), pos(0, 20)).unwrap();
        assert_eq!(file.url, r"C:\Bob's Files\a b.pdf");
    }

    #[test]
    fn parenthesized_drive_link_keeps_the_whole_path_for_the_source_machine() {
        let mut screen = Screen::new(22, 4, 0);
        screen.process(b"[logos](/C:/project/brand/logos.zip)");
        let link = file_at(screen.vt(), pos(1, 7)).unwrap();
        assert_eq!(link.url, "/C:/project/brand/logos.zip");
    }

    #[test]
    fn text_between_joins_wrapped_rows_and_trims() {
        let mut s = Screen::new(10, 5, 0);
        s.process(b"hello world!\r\nab   \r\n");
        // Row 0 "hello worl" wrapped into row 1 "d!"; row 2 "ab" plus spaces.
        assert_eq!(
            text_between(s.vt(), pos(0, 0), pos(2, 9)),
            "hello world!\nab"
        );
        assert_eq!(
            text_between(s.vt(), pos(2, 9), pos(0, 0)),
            "hello world!\nab"
        );
        assert_eq!(text_between(s.vt(), pos(0, 6), pos(0, 8)), "wor");
    }

    #[test]
    fn text_between_clamps_positions_to_the_screen() {
        let mut s = Screen::new(10, 3, 0);
        s.process(b"hello\r\nworld");
        assert_eq!(text_between(s.vt(), pos(0, 500), pos(900, 900)), "\nworld");
        assert_eq!(
            text_between(s.vt(), pos(900, 900), pos(0, 0)),
            "hello\nworld"
        );
        assert_eq!(text_between(s.vt(), pos(0, 2), pos(0, 900)), "llo");
        let z = Screen::new(0, 0, 0);
        assert_eq!(text_between(z.vt(), pos(5, 5), pos(0, 0)), "");
    }

    #[test]
    fn text_between_reads_the_rows_shown_while_scrolled_back() {
        let mut s = Screen::new(10, 2, 10);
        s.process(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!(s.set_scroll(2), 2);
        assert_eq!(text_between(s.vt(), pos(0, 0), pos(1, 9)), "one\ntwo");
    }

    #[test]
    fn words_take_paths_whole() {
        let mut s = Screen::new(40, 2, 0);
        s.process(b"see src/app.rs:42 (now)");
        let w = |col| word_at(s.vt(), pos(0, col)).map(|(a, b)| text_between(s.vt(), a, b));
        assert_eq!(w(6).as_deref(), Some("src/app.rs:42"));
        assert_eq!(w(19).as_deref(), Some("now"));
        assert_eq!(w(18), None); // '('
        assert_eq!(w(3), None); // space
    }

    #[test]
    fn a_line_spans_its_wrapped_rows() {
        let mut s = Screen::new(10, 4, 0);
        s.process(b"x\r\nhello world!\r\ny");
        assert_eq!(line_at(s.vt(), 2), (pos(1, 0), pos(2, 9)));
        assert_eq!(line_at(s.vt(), 0), (pos(0, 0), pos(0, 9)));
    }

    #[test]
    fn links_are_found_whole_across_wrapped_rows() {
        let mut s = Screen::new(20, 3, 0);
        s.process(b"go https://example.com/a/b. ok");
        let link = link_at(s.vt(), pos(1, 2)).unwrap();
        assert_eq!(link.url, "https://example.com/a/b");
        // Row 0 "go https://example.c", row 1 "om/a/b. ok".
        assert_eq!((link.start, link.end), (pos(0, 3), pos(1, 5)));
        assert_eq!(link_at(s.vt(), pos(0, 0)), None);
        assert_eq!(link_at(s.vt(), pos(1, 6)), None); // the '.'
    }

    #[test]
    fn link_ends_drop_punctuation_and_unpaired_closers() {
        let url = |text: &[u8]| {
            let mut s = Screen::new(60, 2, 0);
            s.process(text);
            link_at(s.vt(), pos(0, 6)).map(|l| l.url)
        };
        assert_eq!(
            url(b"(see https://x.io/a_(b)).").as_deref(),
            Some("https://x.io/a_(b)")
        );
        assert_eq!(
            url(b"(see https://x.io/a)").as_deref(),
            Some("https://x.io/a")
        );
        assert_eq!(
            url(b"<see HTTPS://X.IO/Q?a=1>").as_deref(),
            Some("HTTPS://X.IO/Q?a=1")
        );
        assert_eq!(url(b"(see ftp://x.io/a)"), None);
    }

    #[test]
    fn a_link_wrapping_past_the_bottom_visible_row_is_not_offered() {
        let mut s = Screen::new(20, 2, 10);
        s.process(b"a\r\nhttps://example.com/aaaaaaaa/bbbb\r\nz");
        // Scrolled back two lines: the rows are "a" and the first 20 cells of the URL, whose
        // wrap flag says it continues below the window.
        assert_eq!(s.set_scroll(2), 2);
        let last = s.vt().size().0.get() - 1;
        assert!(s.vt().row_wrapped(last));
        assert_eq!(link_at(s.vt(), pos(last, 3)), None);
        // With a third row the same link is fully visible, and found.
        let mut s = Screen::new(20, 3, 10);
        s.process(b"a\r\nhttps://example.com/aaaaaaaa/bbbb\r\nz");
        assert_eq!(s.set_scroll(1), 1);
        let link = link_at(s.vt(), pos(1, 3)).unwrap();
        assert_eq!(link.url, "https://example.com/aaaaaaaa/bbbb");
    }

    #[test]
    fn a_long_run_of_closers_is_stripped_in_linear_time() {
        let mut s = Screen::new(20_100, 2, 0);
        let mut text = b"https://a".to_vec();
        text.extend(std::iter::repeat_n(b')', 20_000));
        s.process(&text);
        assert_eq!(
            link_at(s.vt(), pos(0, 3)).map(|l| l.url).as_deref(),
            Some("https://a")
        );
    }

    #[test]
    fn wide_characters_keep_columns() {
        let mut s = Screen::new(30, 2, 0);
        s.process("日本 https://a.io x".as_bytes());
        // 日 and 本 take two columns each: the link starts at column 5.
        let link = link_at(s.vt(), pos(0, 8)).unwrap();
        assert_eq!(
            (link.url.as_str(), link.start, link.end),
            ("https://a.io", pos(0, 5), pos(0, 16))
        );
        assert_eq!(text_between(s.vt(), pos(0, 0), pos(0, 3)), "日本");
    }
}
