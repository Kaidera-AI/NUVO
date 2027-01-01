// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Rules for an answer to a model:
//!
//! 1. Say first whether it worked: the caller's part.
//! 2. On failure say what was wrong, what was expected and the next call that works: the caller's part. [`similar_name`] helps find a nearby name.
//! 3. After a change show what is there now: [`edit_preview`].
//! 4. Cut long output in the middle and say how much is missing and where all of it is: [`Ends::render`]; saving it and providing the location is the caller's part. [`shorten_to`] cuts text without a location.
//! 5. Put the name on it: the caller's part.
//! 6. Name every argument that was not used: [`unused_arguments`]; finding them is the caller's part.
//! 7. Mention only tools that exist: the caller's part.
//! 8. Never end something the model started without saying so: the caller's part.
//! 9. Take out what only a screen needs: [`Progress::push`].
//! 10. No secrets: the caller's part.

#[derive(Default)]
/// Incrementally separate terminal output from screen controls.
pub struct Progress {
    escape: Escape,
    returned: bool,
}

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Start,
    Intermediate,
    Csi,
    String {
        osc: bool,
        esc: bool,
    },
}

/// A piece of terminal output, a newline, or a line to replace.
pub enum Part<'a> {
    /// Bytes to add to the current line.
    Text(&'a [u8]),
    /// Finish the current line.
    Line,
    /// Discard the current line before adding more bytes.
    Rewrite,
}

impl Progress {
    /// Process a chunk; retain incomplete controls for the next chunk.
    ///
    /// ```
    /// use nuvo_answers::{Part, Progress};
    /// let mut output = Vec::new();
    /// Progress::default().push(b"\x1b[31mred\x1b[0m\n", |part| match part {
    ///     Part::Text(bytes) => output.extend_from_slice(bytes),
    ///     Part::Line => output.push(b'\n'),
    ///     Part::Rewrite => output.clear(),
    /// });
    /// assert_eq!(output, b"red\n");
    /// ```
    pub fn push(&mut self, mut bytes: &[u8], mut emit: impl FnMut(Part<'_>)) {
        while let Some((&byte, rest)) = bytes.split_first() {
            if matches!(self.escape, Escape::Text) {
                match byte {
                    0x1b => self.escape = Escape::Start,
                    b'\n' => {
                        self.returned = false;
                        emit(Part::Line);
                    }
                    b'\r' => self.returned = true,
                    _ => {
                        if std::mem::take(&mut self.returned) {
                            emit(Part::Rewrite);
                        }
                        let end = rest
                            .iter()
                            .position(|&byte| matches!(byte, b'\n' | b'\r' | 0x1b))
                            .map_or(bytes.len(), |at| at + 1);
                        emit(Part::Text(&bytes[..end]));
                        bytes = &bytes[end..];
                        continue;
                    }
                }
            } else {
                self.escape = match self.escape {
                    Escape::Start => match byte {
                        b'[' => Escape::Csi,
                        b']' | b'P' | b'X' | b'^' | b'_' => Escape::String {
                            osc: byte == b']',
                            esc: false,
                        },
                        0x20..=0x2f => Escape::Intermediate,
                        0x1b => Escape::Start,
                        _ => Escape::Text,
                    },
                    Escape::Intermediate if (0x20..=0x2f).contains(&byte) => Escape::Intermediate,
                    Escape::Csi if (0x20..=0x3f).contains(&byte) => Escape::Csi,
                    Escape::String { osc, esc } if !(osc && byte == 7 || esc && byte == b'\\') => {
                        Escape::String {
                            osc,
                            esc: byte == 0x1b,
                        }
                    }
                    _ => Escape::Text,
                };
            }
            bytes = rest;
        }
    }
}

/// Keep the ends of streamed text without storing its middle.
pub struct Ends {
    most: usize,
    len: usize,
    first: String,
    last: String,
    newline: bool,
}

impl Ends {
    /// Start with a byte limit for the rendered answer.
    ///
    /// ```
    /// let ends = nuvo_answers::Ends::new(100);
    /// assert_eq!(ends.byte_count(), 0);
    /// ```
    pub fn new(most: usize) -> Self {
        Self {
            most,
            len: 0,
            first: String::new(),
            last: String::new(),
            newline: false,
        }
    }

    /// Return the number of bytes seen.
    ///
    /// ```
    /// let mut ends = nuvo_answers::Ends::new(100);
    /// ends.push("hello");
    /// assert_eq!(ends.byte_count(), 5);
    /// ```
    pub fn byte_count(&self) -> usize {
        self.len
    }

    /// Return the initial text retained for saving the full output.
    ///
    /// ```
    /// let mut ends = nuvo_answers::Ends::new(100);
    /// ends.push("hello");
    /// assert_eq!(ends.first(), "hello");
    /// ```
    pub fn first(&self) -> &str {
        &self.first
    }

    /// Forget the text seen so far.
    ///
    /// ```
    /// let mut ends = nuvo_answers::Ends::new(100);
    /// ends.push("text");
    /// ends.clear();
    /// assert_eq!(ends.byte_count(), 0);
    /// ```
    pub fn clear(&mut self) {
        self.len = 0;
        self.first.clear();
        self.last.clear();
        self.newline = false;
    }

    /// Add a chunk of text.
    ///
    /// ```
    /// let mut ends = nuvo_answers::Ends::new(100);
    /// ends.push("hello");
    /// assert_eq!(ends.first(), "hello");
    /// ```
    pub fn push(&mut self, text: &str) {
        if self.len == self.first.len() {
            let left = self.most - self.first.len();
            self.first.push_str(&text[..text.floor_char_boundary(left)]);
        }
        self.len = self.len.saturating_add(text.len());
        if !text.is_empty() {
            self.newline = text.ends_with('\n');
        }
        self.push_last(text);
    }

    fn push_last(&mut self, text: &str) {
        let start = text.ceil_char_boundary(text.len().saturating_sub(self.most));
        if start > 0 {
            self.last.clear();
        }
        self.last.push_str(&text[start..]);
        if self.last.len() > self.most.saturating_mul(2) {
            let start = self.last.ceil_char_boundary(self.last.len() - self.most);
            self.last.drain(..start);
        }
    }

    /// Add another stream, including the bytes it no longer stores.
    /// Both streams must have the same byte limit.
    ///
    /// ```
    /// let mut first = nuvo_answers::Ends::new(100);
    /// let mut second = nuvo_answers::Ends::new(100);
    /// first.push("one");
    /// second.push("two");
    /// first.append(&second);
    /// assert_eq!(first.render("", false), "onetwo");
    /// ```
    pub fn append(&mut self, after: &Self) {
        let end = self.len.saturating_add(after.len);
        self.push(&after.first);
        if after.len > after.first.len() {
            self.last.clear();
            self.push_last(&after.last);
            self.newline = after.newline;
        }
        self.len = end;
    }

    /// Count bytes, optionally leaving out the last newline.
    ///
    /// ```
    /// let mut ends = nuvo_answers::Ends::new(100);
    /// ends.push("hi\n");
    /// assert_eq!(ends.bytes(true), 2);
    /// ```
    pub fn bytes(&self, trim_end: bool) -> usize {
        self.len - usize::from(trim_end && self.newline)
    }

    /// Render both ends, adding `note` inside the omission notice when cut.
    /// Supply the location of the saved output in `note` when available.
    ///
    /// ```
    /// let mut ends = nuvo_answers::Ends::new(64);
    /// ends.push(&"x".repeat(200));
    /// let answer = ends.render("; all of it is in output.txt", false);
    /// assert!(answer.contains("bytes left out; all of it is in output.txt"));
    /// ```
    pub fn render(&self, note: &str, trim_end: bool) -> String {
        let len = self.bytes(trim_end);
        if len <= self.most {
            return self.first[..len].to_owned();
        }
        let last = if trim_end {
            self.last.strip_suffix('\n').unwrap_or(&self.last)
        } else {
            &self.last
        };
        // Leave room for the notice and the largest possible omitted byte count.
        let room = self
            .most
            .saturating_sub(note.len() + len.to_string().len() + "[ bytes left out]\n\n".len());
        let head = self.first.floor_char_boundary(room / 3);
        let head = &self.first[..head];
        let head = head.rfind('\n').map_or(head, |end| &head[..=end]);
        let tail = last.ceil_char_boundary(last.len().saturating_sub(room - room / 3));
        let tail = &last[tail..];
        let tail = if tail.len() == last.len()
            || (last.as_bytes().get(last.len() - tail.len() - 1) == Some(&b'\n'))
        {
            tail
        } else {
            tail.split_once('\n')
                .filter(|(_, rest)| !rest.is_empty())
                .map_or(tail, |(_, rest)| rest)
        };
        let before = if head.is_empty() || head.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!(
            "{head}{before}[{} bytes left out{note}]\n{tail}",
            len - head.len() - tail.len()
        )
    }
}
/// Show changed lines and their neighbours within the answer's limits.
///
/// ```
/// assert_eq!(nuvo_answers::edit_preview("one\ntwo\n", &[(2, 2)], "Saved."), "1\tone\n2\ttwo\n");
/// ```
pub fn edit_preview(text: &str, places: &[(usize, usize)], saved: &str) -> String {
    const MAX_LINES: usize = 60;
    const MAX_CHARS: usize = 3_000;
    const NOTE: &str = "[More lines left out.]\n";
    const GAP: &str = "...\n";
    let row_limit = MAX_LINES - 2;
    let total = text.lines().count();
    let mut places = places.to_vec();
    places.sort_unstable();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (start, end) in places {
        let start = start.min(total).max(1);
        let end = end.min(total);
        if let Some(last) = ranges.last_mut().filter(|last| start <= last.1 + 1) {
            last.1 = last.1.max(end);
        } else if start <= end {
            ranges.push((start, end));
        }
    }
    let mut changed = Vec::new();
    let mut context = Vec::new();
    let mut omitted = false;
    let mut previous_end = 0;
    let mut ranges = ranges.into_iter().peekable();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        while ranges.peek().is_some_and(|&(_, end)| end < number) {
            previous_end = ranges.next().unwrap().1;
        }
        if ranges.peek().is_none() && (previous_end == 0 || number - previous_end > 2) {
            break;
        }
        let rows = if ranges.peek().is_some_and(|&(start, _)| number >= start) {
            &mut changed
        } else if previous_end != 0 && number - previous_end <= 2
            || ranges.peek().is_some_and(|&(start, _)| start - number <= 2)
        {
            &mut context
        } else {
            continue;
        };
        if rows.len() < row_limit {
            rows.push((number, format!("{number}\t"), line));
        } else {
            omitted = true;
        }
    }
    let mut room = MAX_CHARS.saturating_sub(saved.len() + NOTE.len() + 1);
    let mut rows = Vec::new();
    let wanted: usize = changed
        .iter()
        .map(|(_, prefix, line)| prefix.len() + 1 + line.len())
        .sum();
    let shorten_changes = wanted > room;
    let changes = changed.len();
    for (index, (number, prefix, line)) in changed.into_iter().chain(context).enumerate() {
        let overhead = prefix.len() + 1;
        if room < overhead || rows.len() == row_limit {
            omitted = true;
            break;
        }
        let budget = if index < changes && shorten_changes {
            (room / (changes - index)).max(overhead)
        } else {
            room
        };
        let end = line.floor_char_boundary((budget - overhead).min(line.len()));
        omitted |= end < line.len();
        rows.push((number, prefix, &line[..end]));
        room -= overhead + end;
    }
    let mut gaps_left = row_limit - rows.len();
    rows.sort_unstable_by_key(|row| row.0);
    let mut out = String::new();
    let mut previous = None;
    for (number, prefix, line) in rows {
        if gaps_left > 0
            && room >= GAP.len()
            && previous.is_some_and(|previous| number > previous + 1)
        {
            out.push_str(GAP);
            gaps_left -= 1;
            room -= GAP.len();
        }
        out.push_str(&prefix);
        out.push_str(line);
        out.push('\n');
        previous = Some(number);
    }
    if omitted {
        out.push_str(NOTE);
    }
    out
}

/// Keep both ends of text, reporting the number of bytes left out.
/// The limit applies to retained text; the notice is additional.
///
/// ```
/// assert_eq!(nuvo_answers::shorten_to("abcdefgh".into(), 4), "a\n[4 bytes left out]\nfgh");
/// ```
pub fn shorten_to(text: String, most: usize) -> String {
    if text.len() <= most {
        return text;
    }
    let (mut head, mut tail) = (most / 4, text.len() - most * 3 / 4);
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n[{} bytes left out]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

/// Rank a similar name: different case in the same folder, the same name in
/// another folder, or one character edit in the same folder, in that order.
///
/// ```
/// assert_eq!(nuvo_answers::similar_name("config.toml", "Config.toml", true), Some(0));
/// assert_eq!(nuvo_answers::similar_name("config.toml", "config.toml", false), Some(1));
/// assert_eq!(nuvo_answers::similar_name("config.toml", "confg.toml", true), Some(2));
/// assert_eq!(nuvo_answers::similar_name("same", "same", true), None);
/// ```
pub fn similar_name(wanted: &str, candidate: &str, same_folder: bool) -> Option<u8> {
    if same_folder && candidate != wanted && candidate.eq_ignore_ascii_case(wanted) {
        Some(0)
    } else if !same_folder && candidate == wanted {
        Some(1)
    } else if same_folder && one_edit(wanted, candidate) {
        Some(2)
    } else {
        None
    }
}

fn one_edit(a: &str, b: &str) -> bool {
    let a: Vec<_> = a.chars().collect();
    let b: Vec<_> = b.chars().collect();
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let mut i = 0;
    let mut j = 0;
    let mut edits = 0;
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
        } else {
            edits += 1;
            if a.len() >= b.len() {
                i += 1;
            }
            if b.len() >= a.len() {
                j += 1;
            }
        }
    }
    edits + (a.len() - i) + (b.len() - j) == 1
}

/// Name unused arguments and the arguments a tool accepts, if any were unused.
///
/// ```
/// assert_eq!(nuvo_answers::unused_arguments(&["extra"], &["path"]),
///     Some("[Not used: extra. This tool takes: path.]".into()));
/// assert_eq!(nuvo_answers::unused_arguments(&[], &["path"]), None);
/// ```
pub fn unused_arguments(unused: &[&str], accepted: &[&str]) -> Option<String> {
    (!unused.is_empty()).then(|| {
        format!(
            "[Not used: {}. This tool takes: {}.]",
            unused.join(", "),
            accepted.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_preview_keeps_changes_next_to_a_long_line() {
        let text = format!(
            "{}\nchanged here\n{}\nalso changed\n",
            "é".repeat(2_000),
            "y".repeat(4_000)
        );
        for places in [[(2, 2), (4, 4)], [(1, 2), (4, 4)]] {
            let preview = edit_preview(&text, &places, "Saved.");
            assert!(preview.contains("1\té"));
            assert!(preview.contains("2\tchanged here\n"));
            assert!(preview.contains("4\talso changed\n"));
            assert!(preview.len() + "Saved.".len() <= 3_000);
        }
    }

    #[test]
    fn output_ends_count_a_final_newline_with_zero_room() {
        let mut ends = Ends::new(0);
        let mut tail = Ends::new(0);
        ends.push("one\n");
        assert_eq!(ends.bytes(true), 3);
        tail.push("two\n");
        ends.append(&tail);
        assert_eq!(ends.bytes(true), 7);
        assert_eq!(ends.render("", true), "[7 bytes left out]\n");
        ends.clear();
        assert_eq!(ends.bytes(true), 0);
    }
}
