use super::*;

/// Mutable feed API: appending does not clone, render or scan retained scrollback.
/// Materialize a snapshot only when a consumer needs to display or serialize it.
pub struct TerminalOutput {
    terminal: Terminal,
    pending: String,
    truncated: bool,
    utf8: Vec<u8>,
}

/// A reader's place in the settled text, for [`TerminalOutput::settled_since`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettledCursor {
    epoch: u64,
    offset: usize,
}

/// Settled text a reader has not seen yet, as whole lines each ending in `\n`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettledChange {
    /// Lines settled since the cursor; empty when nothing settled.
    Appended(String),
    /// Settled text was trimmed or cleared since the cursor: all of it now, from the start.
    Reset(String),
}
impl Default for TerminalOutput {
    fn default() -> Self {
        Self::new(TERMINAL_OUTPUT_TAIL_CHARS)
    }
}
impl TerminalOutput {
    pub fn new(max_chars: usize) -> Self {
        Self {
            terminal: Terminal {
                screen: TerminalOutputState::default().screen,
                dropped: false,
                max: max_chars,
                settled_units: 0,
                settled_epoch: 0,
            },
            pending: String::new(),
            truncated: false,
            utf8: vec![],
        }
    }
    pub fn push(&mut self, chunk: &str) {
        self.push_units(&chunk.encode_utf16().collect::<Vec<_>>());
    }
    /// Also accepts JavaScript chunks split between the halves of a surrogate pair.
    pub fn push_units(&mut self, chunk: &[u16]) {
        let input: Vec<_> = self
            .pending
            .encode_utf16()
            .chain(chunk.iter().copied())
            .collect();
        if input.is_empty() {
            return;
        }
        self.pending = self.terminal.feed(&input);
        let max = self.terminal.max;
        bound_window(&mut self.terminal, &mut self.truncated, max);
        self.truncated |= self.terminal.dropped;
        if !self.truncated {
            let window = self
                .terminal
                .screen
                .lines
                .iter()
                .map(|line| {
                    let mut current = "";
                    let mut units = 0;
                    for run in line {
                        if run.pen != current {
                            units += sgr(&run.pen).len();
                            current = &run.pen;
                        }
                        units += run.len;
                    }
                    units + if current.is_empty() { 0 } else { sgr("").len() }
                })
                .sum::<usize>()
                + self.terminal.screen.lines.len()
                - 1;
            self.truncated = self.terminal.settled_units + window > max;
        }
    }
    /// Streaming UTF-8 decoding retains at most three incomplete bytes between chunks.
    pub fn push_bytes(&mut self, chunk: &[u8]) {
        let mut input = std::mem::take(&mut self.utf8);
        input.extend_from_slice(chunk);
        let mut cursor = 0;
        while cursor < input.len() {
            match std::str::from_utf8(&input[cursor..]) {
                Ok(text) => {
                    self.push(text);
                    return;
                }
                Err(error) => {
                    let end = cursor + error.valid_up_to();
                    if let Ok(text) = std::str::from_utf8(&input[cursor..end]) {
                        self.push(text);
                    }
                    match error.error_len() {
                        Some(length) => {
                            self.push("\u{fffd}");
                            cursor = end + length;
                        }
                        None => {
                            self.utf8.extend_from_slice(&input[end..]);
                            return;
                        }
                    }
                }
            }
        }
    }
    pub fn finish_bytes(&mut self) {
        if !self.utf8.is_empty() {
            self.utf8.clear();
            self.push("\u{fffd}");
        }
    }
    /// Settled lines since `cursor`, advancing it: work proportional to what settled since,
    /// except after a trim or clear, which hands back all settled text once.
    pub fn settled_since(&self, cursor: &mut SettledCursor) -> SettledChange {
        let [first, second] = &self.terminal.screen.settled;
        if cursor.epoch != self.terminal.settled_epoch || cursor.offset > second.len() {
            *cursor = SettledCursor {
                epoch: self.terminal.settled_epoch,
                offset: second.len(),
            };
            let mut all = first.clone();
            all.extend_from_slice(second);
            return SettledChange::Reset(String::from_utf16_lossy(&all));
        }
        let appended = String::from_utf16_lossy(&second[cursor.offset..]);
        cursor.offset = second.len();
        SettledChange::Appended(appended)
    }
    /// The live window (at most 64 lines the cursor can still change), one string per line.
    pub fn window_lines(&self) -> Vec<String> {
        self.terminal
            .screen
            .lines
            .iter()
            .map(|line| String::from_utf16_lossy(&serialize_line(line)))
            .collect()
    }
    /// Whether output was dropped to stay within the cap.
    pub fn truncated(&self) -> bool {
        self.truncated || self.terminal.dropped
    }
    pub fn snapshot(&self) -> TerminalOutputState {
        let (settled, dropped) = tail_parts(&self.terminal.screen.settled, self.terminal.max);
        let window = self
            .terminal
            .screen
            .lines
            .iter()
            .map(serialize_line)
            .collect::<Vec<_>>()
            .join(&10);
        let mut parts = settled;
        parts.push(window);
        let (tail, cut) = tail_parts(&parts, self.terminal.max);
        TerminalOutputState {
            text: String::from_utf16_lossy(&tail.concat()),
            truncated: self.truncated || dropped || cut,
            pending: self.pending.clone(),
            screen: self.terminal.screen.clone(),
        }
    }
}

#[cfg(test)]
mod reader_tests {
    use super::*;

    fn read(output: &TerminalOutput, cursor: &mut SettledCursor, settled: &mut String) -> String {
        match output.settled_since(cursor) {
            SettledChange::Appended(text) => settled.push_str(&text),
            SettledChange::Reset(text) => *settled = text,
        }
        format!("{settled}{}", output.window_lines().join("\n"))
    }

    #[test]
    fn settled_lines_and_the_window_rebuild_the_snapshot_and_appends_hand_back_only_new_lines() {
        let mut output = TerminalOutput::new(TERMINAL_OUTPUT_TAIL_CHARS);
        let (mut cursor, mut settled) = (SettledCursor::default(), String::new());
        for line in 0..200 {
            output.push(&format!("line {line} \u{1b}[32mok\u{1b}[0m\n"));
            assert_eq!(
                read(&output, &mut cursor, &mut settled),
                output.snapshot().text
            );
        }
        // A redraw changes only the window.
        output.push("50%\r100%");
        assert_eq!(
            output.settled_since(&mut cursor),
            SettledChange::Appended(String::new())
        );
        assert_eq!(
            read(&output, &mut cursor, &mut settled),
            output.snapshot().text
        );
        // One more line settles exactly one line.
        let before = cursor;
        output.push("\n");
        let mut probe = before;
        match output.settled_since(&mut probe) {
            SettledChange::Appended(text) => assert_eq!(text.matches('\n').count(), 1, "{text:?}"),
            reset => panic!("{reset:?}"),
        }
        assert!(output.window_lines().len() <= 64);
    }

    #[test]
    fn oversize_write_after_cursor_forward_keeps_only_tail_capacity() {
        let mut output = TerminalOutput::new(64);
        let mut reference = TerminalOutput::new(64);
        output.push("\x1b[5C\x1b7");
        reference.push("\x1b[5C\x1b7");
        let payload = "abcde".repeat(4096);
        output.push(&payload);
        for offset in (0..payload.len()).step_by(5) {
            reference.push(&payload[offset..offset + 5]);
        }
        assert_eq!(output.snapshot().text, reference.snapshot().text);
        assert_eq!(output.truncated(), reference.truncated());
        assert_eq!(output.terminal.screen.col, reference.terminal.screen.col);
        assert!(
            output.terminal.screen.lines[0].text.capacity() <= 128,
            "an oversize write should allocate only for the retained tail"
        );
    }

    #[test]
    fn a_trim_or_clear_resets_readers() {
        let mut output = TerminalOutput::new(400);
        let (mut cursor, mut settled) = (SettledCursor::default(), String::new());
        let mut resets = 0;
        for line in 0..400 {
            output.push(&format!("line {line}\n"));
            let mut probe = cursor;
            if matches!(output.settled_since(&mut probe), SettledChange::Reset(_)) {
                resets += 1;
            }
            read(&output, &mut cursor, &mut settled);
        }
        assert!(resets > 0, "the 400-unit cap trims settled text");
        assert!(output.truncated());
        output.push("\u{1b}[3J");
        assert!(
            matches!(output.settled_since(&mut cursor), SettledChange::Reset(text) if text.is_empty())
        );
    }

    /// What a reader holds must always equal the terminal's settled text.
    fn assert_reader_matches(
        output: &TerminalOutput,
        cursor: &mut SettledCursor,
        held: &mut String,
    ) {
        match output.settled_since(cursor) {
            SettledChange::Appended(text) => held.push_str(&text),
            SettledChange::Reset(text) => *held = text,
        }
        let [first, second] = &output.terminal.screen.settled;
        let mut all = first.clone();
        all.extend_from_slice(second);
        assert_eq!(*held, String::from_utf16_lossy(&all));
    }

    #[test]
    fn a_clear_that_settles_at_least_as_much_again_still_resets_readers() {
        let mut output = TerminalOutput::new(TERMINAL_OUTPUT_TAIL_CHARS);
        let (mut cursor, mut held) = (SettledCursor::default(), String::new());
        let old: String = (0..100).map(|n| format!("OLD_{n}\n")).collect();
        output.push(&old);
        assert_reader_matches(&output, &mut cursor, &mut held);
        // One chunk clears the scrollback and settles as many units as were cleared.
        let new: String = (0..120).map(|n| format!("NEW_{n}\n")).collect();
        output.push(&format!("\u{1b}[3J{new}"));
        assert_reader_matches(&output, &mut cursor, &mut held);
        // The cleared scrollback is gone; only the old window's lines settled after the clear.
        assert!(!held.lines().any(|line| line == "OLD_0"), "{held:?}");
        assert!(held.lines().any(|line| line == "NEW_0"), "{held:?}");
    }

    #[test]
    fn a_trim_that_leaves_the_same_lengths_still_resets_readers() {
        // Every line is the same width and each chunk settles the same number of them, so a
        // trim lands on the first part's length again while the second part is no shorter.
        for lines_per_chunk in [1, 2, 3, 5, 8, 13, 21] {
            let mut output = TerminalOutput::new(300);
            let (mut cursor, mut held) = (SettledCursor::default(), String::new());
            for chunk in 0..120 {
                let text: String = (0..lines_per_chunk)
                    .map(|line| format!("\u{1b}[31m{:04}_{:04}\u{1b}[0m\n", chunk, line))
                    .collect();
                output.push(&text);
                assert_reader_matches(&output, &mut cursor, &mut held);
            }
        }
    }

    #[test]
    fn one_ten_mebibyte_line_in_one_frame_keeps_a_bounded_line() {
        let max = TERMINAL_OUTPUT_TAIL_CHARS;
        let chunked = {
            let mut output = TerminalOutput::new(max);
            for _ in 0..640 {
                output.push(&"x".repeat(16 * 1024));
            }
            output.push("\nafter");
            output.snapshot().text
        };
        let mut output = TerminalOutput::new(max);
        output.push(&"x".repeat(10 * 1024 * 1024));
        let capacity = output.terminal.screen.lines[0].text.capacity();
        assert!(capacity <= 2 * max, "line capacity {capacity} units");
        output.push("\nafter");
        assert_eq!(output.snapshot().text, chunked);
        assert!(output.truncated());
    }

    #[test]
    fn a_huge_overwrite_matches_the_same_text_fed_in_pieces() {
        let max = TERMINAL_OUTPUT_TAIL_CHARS;
        let huge: String = (0..3 * max)
            .map(|n| char::from(b'a' + (n % 26) as u8))
            .collect();
        for prefix in ["", "short", "\r", "short\r", "short\x08\x08"] {
            let pieces = {
                let mut output = TerminalOutput::new(max);
                output.push(prefix);
                for piece in huge.as_bytes().chunks(1000) {
                    output.push(std::str::from_utf8(piece).expect("ascii"));
                }
                output.push("Z");
                (output.snapshot().text, output.terminal.screen.col)
            };
            let mut output = TerminalOutput::new(max);
            output.push(prefix);
            output.push(&huge);
            output.push("Z");
            assert_eq!(
                (output.snapshot().text, output.terminal.screen.col),
                pieces,
                "{prefix:?}"
            );
        }
    }
}
