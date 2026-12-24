//! The composer: the input buffer under the transcript.
//!
//! Owns the text and the byte cursor (always on a char boundary) plus the
//! UTF-8-safe editing operations on them. Pure string-and-cursor state — no
//! UI, no `App` — so the editing behavior is testable in isolation.
//!
//! Words are WHITESPACE-delimited throughout, the shell's rule rather than
//! the editor's: at this prompt a "word" is usually a path or a flag, and
//! stopping Ctrl+W at every `/` or `-` would make it useless for the thing
//! people reach for it to do.

use std::ops::Range;

use sakanacode_core::protocol::Attachment;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Undo steps kept. A run of typing collapses into one, so this is deeper
/// than it looks; the cap is only here to bound a long-lived buffer.
const UNDO_DEPTH: usize = 64;

/// A paste longer than either limit goes in as a label instead of its text:
/// ten lines already fill the composer.
const PASTE_BLOCK_CHARS: usize = 1000;
const PASTE_BLOCK_LINES: usize = 10;

/// What a label in the draft stands for.
#[derive(Clone, Debug)]
enum Pasted {
    Text(String),
    Image(Attachment),
}

/// Paste labels in a text as `(start, index into pastes)`, in text order.
type Labels = Vec<(usize, usize)>;

/// One editing operation on the composer. The keys that produce each one are
/// listed in `Edit::from_key`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Insert(char),
    Backspace,
    DeleteForward,
    DeleteWordBack,
    KillToLineStart,
    KillToLineEnd,
    Undo,
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
}

impl Edit {
    /// Whether this only moves the cursor, leaving the text as it is.
    pub fn is_motion(self) -> bool {
        matches!(
            self,
            Edit::Left | Edit::Right | Edit::WordLeft | Edit::WordRight | Edit::Home | Edit::End
        )
    }
}

/// The input buffer and its cursor.
pub struct Composer {
    /// The buffer; may span multiple lines (Shift/Alt+Enter).
    pub(crate) text: String,
    /// Byte index into `text`; always on a char boundary.
    pub(crate) cursor: usize,
    /// Undo snapshots of `(text, cursor, labels)`, oldest first.
    undo: Vec<(String, usize, Labels)>,
    /// Whether the last mutation was a plain insertion. A run of typing takes
    /// ONE snapshot, so undo steps back over a word rather than a keystroke.
    coalescing: bool,
    /// The column a vertical run is aiming for. Crossing a SHORT line parks
    /// the cursor at its end but remembers where it was headed, so Up/Up
    /// returns to the original column instead of drifting left. Any other key
    /// clears it.
    goal_col: Option<usize>,
    /// Large pastes and images as `(label, content)`. The label stands in the
    /// text and edits as one unit; submitting sends the content. Kept until
    /// then even when the label is deleted, so undo can bring it back.
    pastes: Vec<(String, Pasted)>,
    /// The labels in the text. Position, not wording, is what makes text a
    /// label: the same words typed or pasted by hand are plain text.
    labels: Labels,
    /// The labelled buffer `set` last replaced. A history walk returns to
    /// its draft by setting the same text again, and gets the labels back.
    away: Option<(String, Labels)>,
}

impl Composer {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            undo: Vec::new(),
            coalescing: false,
            goal_col: None,
            pastes: Vec::new(),
            labels: Vec::new(),
            away: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The buffer as display rows at most `width` columns wide: every `\n`
    /// line soft-wrapped, after whitespace where there is any. Byte ranges
    /// into the text, so the cursor maps onto a row exactly. Rows break
    /// between graphemes, so a joined emoji stays whole.
    pub fn rows(&self, width: usize) -> Vec<Range<usize>> {
        let labels = self.label_ranges();
        let mut rows = Vec::new();
        let mut line_start = 0;
        for line in self.text.split('\n') {
            let mut row = line_start;
            let mut used = 0;
            // Byte after the last whitespace on this row.
            let mut word_break = None;
            for (i, grapheme) in line.grapheme_indices(true) {
                let i = line_start + i;
                let w = cols(grapheme);
                // A paste label wraps as one word, whatever touches it.
                if i > row && labels.iter().any(|l| l.start == i || l.end == i) {
                    word_break = Some(i);
                }
                if used + w > width && i > row {
                    // A word too wide to share the next row with this
                    // grapheme is hard-broken here instead.
                    let cut = word_break
                        .take()
                        .filter(|&cut| cols(&self.text[cut..i]) + w <= width)
                        .unwrap_or(i);
                    rows.push(row..cut);
                    used = cols(&self.text[cut..i]);
                    row = cut;
                }
                used += w;
                if grapheme.chars().all(char::is_whitespace)
                    && !labels.iter().any(|l| l.contains(&i))
                {
                    word_break = Some(i + grapheme.len());
                }
            }
            let line_end = line_start + line.len();
            rows.push(row..line_end);
            line_start = line_end + 1;
        }
        rows
    }

    /// The row of [`Composer::rows`] the cursor is on. A cursor at a soft
    /// wrap belongs to the row it starts, not the one it ends.
    pub fn cursor_row(&self, rows: &[Range<usize>]) -> usize {
        rows.iter()
            .rposition(|row| row.start <= self.cursor)
            .unwrap_or(0)
    }

    /// Clear the buffer and park the cursor at the start, undoably — this is
    /// the Esc/Ctrl+C path, where the whole point is that a mis-hit is
    /// recoverable.
    pub fn reset(&mut self) {
        self.snapshot();
        self.text.clear();
        self.labels.clear();
        self.cursor = 0;
    }

    /// Clear after the buffer's contents were SUBMITTED. No undo step: the
    /// text did not vanish, it became a turn, and `Up` is how it comes back.
    pub fn clear_submitted(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.undo.clear();
        self.pastes.clear();
        self.labels.clear();
        self.away = None;
        self.moved();
    }

    /// Replace the whole buffer, cursor at the end.
    pub fn set(&mut self, text: String) {
        self.snapshot();
        let labels = match &self.away {
            Some((draft, labels)) if *draft == text => labels.clone(),
            _ => Vec::new(),
        };
        let replaced = std::mem::replace(&mut self.labels, labels);
        if !replaced.is_empty() {
            self.away = Some((std::mem::take(&mut self.text), replaced));
        }
        self.cursor = text.len();
        self.text = text;
    }

    /// Replace `range` of the text, keeping the labels where they are: one
    /// that starts inside the range goes with it, later ones shift.
    fn splice(&mut self, range: Range<usize>, with: &str) {
        self.labels.retain(|(start, _)| !range.contains(start));
        for (start, _) in &mut self.labels {
            if *start >= range.end {
                *start = *start - range.len() + with.len();
            }
        }
        self.text.replace_range(range, with);
    }

    pub fn insert(&mut self, s: &str) {
        if !self.coalescing {
            self.snapshot();
        }
        self.splice(self.cursor..self.cursor, s);
        self.cursor += s.len();
        self.coalescing = true;
        self.goal_col = None;
    }

    /// Insert pasted text as its own undo step. A large paste goes in as a
    /// label that [`Composer::expanded`] turns back into the text.
    pub fn paste(&mut self, text: &str) {
        let lines = text.lines().count();
        let chars = text.chars().count();
        self.coalescing = false;
        if chars <= PASTE_BLOCK_CHARS && lines <= PASTE_BLOCK_LINES {
            self.insert(text);
        } else {
            let size = if lines > 1 {
                format!("+{lines} lines")
            } else {
                format!("{chars} chars")
            };
            let n = self.count_pastes(|p| matches!(p, Pasted::Text(_))) + 1;
            self.insert_label(
                format!("[Pasted text #{n} {size}]"),
                Pasted::Text(text.to_string()),
            );
        }
        self.coalescing = false;
    }

    /// Insert a marker for each image, with a space between them, as one undo
    /// step.
    pub fn paste_images(&mut self, images: Vec<Attachment>) {
        self.coalescing = false;
        for (i, image) in images.into_iter().enumerate() {
            if i > 0 {
                self.insert(" ");
            }
            let n = self.count_pastes(|p| matches!(p, Pasted::Image(_))) + 1;
            self.insert_label(image_marker(n), Pasted::Image(image));
        }
        self.coalescing = false;
    }

    /// Insert `label` at the cursor, standing for `pasted`.
    fn insert_label(&mut self, label: String, pasted: Pasted) {
        let at = self.cursor;
        self.insert(&label);
        self.labels.push((at, self.pastes.len()));
        self.labels.sort_unstable();
        self.pastes.push((label, pasted));
    }

    /// How many pastes of one `kind` the draft has taken.
    fn count_pastes(&self, kind: impl Fn(&Pasted) -> bool) -> usize {
        self.pastes
            .iter()
            .filter(|(_, pasted)| kind(pasted))
            .count()
    }

    /// The draft as text alone: every paste label replaced by what was
    /// pasted, an image's by its path.
    pub fn expanded(&self) -> String {
        self.fill_labels(|image| image.path.as_ref().unwrap_or(&image.name).clone())
    }

    /// The draft as a message: its text, and the images its markers name.
    ///
    /// The markers are numbered from 1 in text order, so the k-th one names
    /// the k-th image.
    pub fn message(&self) -> (String, Vec<Attachment>) {
        let mut images = Vec::new();
        let text = self.fill_labels(|image| {
            images.push(image.clone());
            image_marker(images.len())
        });
        (text, images)
    }

    /// The text with every text paste in place of its label, and what `image`
    /// returns in place of each image's.
    fn fill_labels(&self, mut image: impl FnMut(&Attachment) -> String) -> String {
        let mut out = String::new();
        let mut at = 0;
        for (range, &(_, paste)) in self.label_ranges().into_iter().zip(&self.labels) {
            out.push_str(&self.text[at..range.start]);
            match &self.pastes[paste].1 {
                Pasted::Text(text) => out.push_str(text),
                Pasted::Image(attachment) => out.push_str(&image(attachment)),
            }
            at = range.end;
        }
        out.push_str(&self.text[at..]);
        out
    }

    /// Where the paste labels sit in the text, in order.
    pub fn label_ranges(&self) -> Vec<Range<usize>> {
        self.labels
            .iter()
            .map(|&(start, paste)| start..start + self.pastes[paste].0.len())
            .collect()
    }

    /// `pos`, or the near edge of the label it is inside: its start when
    /// travelling `back`, its end otherwise. The cursor never rests inside a
    /// label, and a deletion never takes part of one.
    fn out_of_label(&self, pos: usize, back: bool) -> usize {
        match self
            .label_ranges()
            .into_iter()
            .find(|l| l.start < pos && pos < l.end)
        {
            Some(label) if back => label.start,
            Some(label) => label.end,
            None => pos,
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.text[..self.cursor]
            .char_indices()
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
        let prev = self.out_of_label(prev, true);
        self.snapshot();
        self.splice(prev..self.cursor, "");
        self.cursor = prev;
    }

    /// Forward-delete the char under the cursor (Delete key).
    pub fn delete_forward(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = self.text[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
            .unwrap_or(self.text.len());
        let next = self.out_of_label(next, false);
        self.snapshot();
        self.splice(self.cursor..next, "");
    }

    /// Delete back to the start of the word before the cursor (Ctrl+W).
    pub fn delete_word_back(&mut self) {
        let start = self.out_of_label(self.word_start(self.cursor), true);
        if start == self.cursor {
            return;
        }
        self.snapshot();
        self.splice(start..self.cursor, "");
        self.cursor = start;
    }

    /// Delete from the cursor back to the start of its line (Ctrl+U).
    pub fn kill_to_line_start(&mut self) {
        let start = self.line_start(self.cursor);
        if start == self.cursor {
            return;
        }
        self.snapshot();
        self.splice(start..self.cursor, "");
        self.cursor = start;
    }

    /// Delete from the cursor to the end of its line (Ctrl+K).
    pub fn kill_to_line_end(&mut self) {
        let end = self.line_end(self.cursor);
        if end == self.cursor {
            return;
        }
        self.snapshot();
        self.splice(self.cursor..end, "");
    }

    pub fn apply(&mut self, edit: Edit) {
        match edit {
            Edit::Insert(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Edit::Backspace => self.backspace(),
            Edit::DeleteForward => self.delete_forward(),
            Edit::DeleteWordBack => self.delete_word_back(),
            Edit::KillToLineStart => self.kill_to_line_start(),
            Edit::KillToLineEnd => self.kill_to_line_end(),
            Edit::Undo => {
                self.undo();
            }
            Edit::Left => self.move_left(),
            Edit::Right => self.move_right(),
            Edit::WordLeft => self.move_word_left(),
            Edit::WordRight => self.move_word_right(),
            Edit::Home => self.home(),
            Edit::End => self.end(),
        }
    }

    /// Step back one edit. Returns whether anything was taken back.
    pub fn undo(&mut self) -> bool {
        let Some((text, cursor, labels)) = self.undo.pop() else {
            return false;
        };
        self.text = text;
        self.cursor = cursor;
        self.labels = labels;
        self.moved();
        true
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.text[..self.cursor]
            .char_indices()
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.cursor = self.out_of_label(prev, true);
        self.moved();
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = self.text[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
            .unwrap_or(self.text.len());
        self.cursor = self.out_of_label(next, false);
        self.moved();
    }

    /// Move to the start of the word before the cursor (Alt+Left).
    pub fn move_word_left(&mut self) {
        self.cursor = self.out_of_label(self.word_start(self.cursor), true);
        self.moved();
    }

    /// Move past the end of the word after the cursor (Alt+Right).
    pub fn move_word_right(&mut self) {
        self.cursor = self.out_of_label(self.word_end(self.cursor), false);
        self.moved();
    }

    /// Move one row of `rows` (see [`Composer::rows`]) up, keeping the
    /// cursor's column.
    ///
    /// Returns `false` when there is no row above — the caller reads that as
    /// "this Up was not a cursor move", and steps the prompt history instead.
    pub fn move_up(&mut self, rows: &[Range<usize>]) -> bool {
        let row = self.cursor_row(rows);
        if row == 0 {
            return false;
        }
        self.move_to_row(rows, row, row - 1);
        true
    }

    /// Move one row down, keeping the cursor's column. `false` when there is
    /// no row below (see [`Composer::move_up`]).
    pub fn move_down(&mut self, rows: &[Range<usize>]) -> bool {
        let row = self.cursor_row(rows);
        if row + 1 >= rows.len() {
            return false;
        }
        self.move_to_row(rows, row, row + 1);
        true
    }

    fn move_to_row(&mut self, rows: &[Range<usize>], from: usize, to: usize) {
        let col = self.aim(rows[from].start);
        let target = rows[to].clone();
        let line = &self.text[target.clone()];
        let mut offset = col_offset(line, col);
        // The end of a soft-wrapped row IS the start of the next one, so the
        // furthest the cursor goes on such a row is its last char.
        let soft_wrapped = rows
            .get(to + 1)
            .is_some_and(|next| next.start == target.end);
        if soft_wrapped && offset == line.len() {
            offset = line.char_indices().next_back().map_or(0, |(i, _)| i);
        }
        self.cursor = self.out_of_label(target.start + offset, to < from);
    }

    /// Move to the start of the line the cursor is on.
    pub fn home(&mut self) {
        self.cursor = self.line_start(self.cursor);
        self.moved();
    }

    /// Move to the end of the line the cursor is on.
    pub fn end(&mut self) {
        self.cursor = self.line_end(self.cursor);
        self.moved();
    }

    /// Record the buffer for undo, unless it already sits on top of the stack.
    fn snapshot(&mut self) {
        if self
            .undo
            .last()
            .is_some_and(|(text, _, labels)| text == &self.text && labels == &self.labels)
        {
            return;
        }
        self.undo
            .push((self.text.clone(), self.cursor, self.labels.clone()));
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.moved();
    }

    /// The column a vertical step is aiming for, starting (and remembering) a
    /// run from the cursor's current column.
    fn aim(&mut self, line_start: usize) -> usize {
        let col = self
            .goal_col
            .unwrap_or_else(|| self.text[line_start..self.cursor].chars().count());
        self.goal_col = Some(col);
        self.coalescing = false;
        col
    }

    /// End both runs a keystroke can be part of: the typing that undo
    /// coalesces, and the vertical travel that holds a column.
    fn moved(&mut self) {
        self.coalescing = false;
        self.goal_col = None;
    }

    /// Byte offset of the start of the line `pos` is on.
    fn line_start(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }

    /// Byte offset of the end of the line `pos` is on.
    fn line_end(&self, pos: usize) -> usize {
        self.text[pos..]
            .find('\n')
            .map(|i| pos + i)
            .unwrap_or(self.text.len())
    }

    /// Start of the word before `pos`: any whitespace immediately left of the
    /// cursor is crossed first, so Ctrl+W at the end of `foo bar   ` takes the
    /// spaces AND `bar`, the way a shell does.
    fn word_start(&self, pos: usize) -> usize {
        let mut in_word = false;
        for (i, ch) in self.text[..pos].char_indices().rev() {
            if ch.is_whitespace() {
                if in_word {
                    return i + ch.len_utf8();
                }
            } else {
                in_word = true;
            }
        }
        0
    }

    /// End of the word after `pos`, crossing any leading whitespace first.
    fn word_end(&self, pos: usize) -> usize {
        let mut in_word = false;
        for (i, ch) in self.text[pos..].char_indices() {
            if ch.is_whitespace() {
                if in_word {
                    return pos + i;
                }
            } else {
                in_word = true;
            }
        }
        self.text.len()
    }
}

/// The marker for the `n`-th image of a text.
fn image_marker(n: usize) -> String {
    format!("[Image #{n}]")
}

/// Display columns `text` takes when painted: ratatui measures each grapheme
/// and drops the ones holding a control character.
fn cols(text: &str) -> usize {
    text.graphemes(true)
        .filter(|g| !g.contains(char::is_control))
        .map(UnicodeWidthStr::width)
        .sum()
}

/// Byte offset of the `col`-th char of `line`, clamped to its end — a short
/// line parks the cursor at its end rather than past it.
fn col_offset(line: &str, col: usize) -> usize {
    line.char_indices()
        .nth(col)
        .map_or_else(|| line.len(), |(i, _)| i)
}

// ── tests ─────────────────────────────────────────────────────────────────
// Pure buffer behavior; the keymap that reaches it is tested in `keys`.
#[cfg(test)]
mod tests {
    use super::*;

    /// A composer holding `text` with the cursor at `|`.
    fn at(text: &str) -> Composer {
        let cursor = text.find('|').expect("mark the cursor with |");
        let mut c = Composer::new();
        c.text = text.replace('|', "");
        c.cursor = cursor;
        c
    }

    /// `text` with `|` written back in at the cursor.
    fn shown(c: &Composer) -> String {
        let mut out = c.text.clone();
        out.insert(c.cursor, '|');
        out
    }

    fn wrapped(text: &str, width: usize) -> Vec<String> {
        let c = at(&format!("{text}|"));
        c.rows(width)
            .into_iter()
            .map(|r| c.text[r].to_string())
            .collect()
    }

    #[test]
    fn rows_wrap_at_words_and_hard_break_a_long_word() {
        assert_eq!(wrapped("", 8), [""]);
        assert_eq!(wrapped("one two three", 8), ["one two ", "three"]);
        assert_eq!(wrapped("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrapped("ab\n\ncd ef", 4), ["ab", "", "cd ", "ef"]);
        // Wide glyphs count two columns each.
        assert_eq!(wrapped("日本語のテキスト", 6), ["日本語", "のテキ", "スト"]);
    }

    #[test]
    fn rows_never_exceed_the_width_or_split_a_grapheme() {
        // The word after the break fills the row; the wide glyph that
        // follows cannot join it.
        let word = "a".repeat(76);
        assert_eq!(
            wrapped(&format!(" {word}日"), 77),
            [format!(" {word}"), "日".to_string()]
        );
        // A joined emoji is one grapheme, two columns wide.
        let lead = "a".repeat(75);
        assert_eq!(
            wrapped(&format!("{lead}👩\u{200d}💻"), 76),
            [lead.clone(), "👩\u{200d}💻".to_string()]
        );
        assert_eq!(wrapped(&format!("{lead}👩\u{200d}💻"), 77).len(), 1);
    }

    #[test]
    fn the_cursor_at_a_soft_wrap_sits_on_the_next_row() {
        let c = at("abcd|efgh\nij");
        let rows = c.rows(4);
        assert_eq!(rows, [0..4, 4..8, 9..11]);
        assert_eq!(c.cursor_row(&rows), 1);
        assert_eq!(at("abcdefgh|\nij").cursor_row(&rows), 1);
        assert_eq!(at("abcdefgh\nij|").cursor_row(&rows), 2);
    }

    #[test]
    fn line_motion_steps_through_soft_wrapped_rows() {
        // Rows at width 4: "abcd", "efgh", "ij", then the `\n` line "kl".
        let mut c = at("abcdefghij\nk|l");
        let rows = c.rows(4);
        assert!(c.move_up(&rows));
        assert_eq!(shown(&c), "abcdefghi|j\nkl");
        assert!(c.move_up(&rows));
        assert_eq!(shown(&c), "abcde|fghij\nkl");
        assert!(c.move_up(&rows));
        assert_eq!(shown(&c), "a|bcdefghij\nkl");
        assert!(!c.move_up(&rows));

        // A long column stops on a wrapped row's last char, not past it,
        // where the cursor would already be on the next row.
        let mut c = at("abcdefghij\nklmn|");
        let rows = c.rows(4);
        assert!(c.move_up(&rows));
        assert_eq!(shown(&c), "abcdefghij|\nklmn");
        assert!(c.move_up(&rows));
        assert_eq!(shown(&c), "abcdefg|hij\nklmn");
        assert!(c.move_down(&rows) && c.move_down(&rows));
        assert_eq!(shown(&c), "abcdefghij\nklmn|");
        assert!(!c.move_down(&rows));
    }

    /// A composer with "see " typed, then `lines` lines pasted.
    fn pasted(lines: usize) -> Composer {
        let mut c = at("see |");
        c.paste(&format!("{}\n", vec!["line"; lines].join("\n")));
        c
    }

    #[test]
    fn a_large_paste_goes_in_as_a_label_and_expands() {
        let mut c = pasted(PASTE_BLOCK_LINES);
        assert_eq!(c.text, format!("see {}\n", ["line"; 10].join("\n")));
        assert_eq!(c.expanded(), c.text);

        let mut c2 = pasted(12);
        assert_eq!(shown(&c2), "see [Pasted text #1 +12 lines]|");
        c2.insert(" and ");
        c2.paste(&"x".repeat(PASTE_BLOCK_CHARS + 1));
        assert_eq!(
            shown(&c2),
            "see [Pasted text #1 +12 lines] and [Pasted text #2 1001 chars]|"
        );
        let twelve = format!("{}\n", ["line"; 12].join("\n"));
        assert_eq!(
            c2.expanded(),
            format!("see {twelve} and {}", "x".repeat(1001))
        );

        // Pasted content that looks like a label is not expanded again.
        c.reset();
        c.paste(&format!("[Pasted text #1 +12 lines]{}", "\n".repeat(11)));
        assert!(c.expanded().starts_with("[Pasted text #1 +12 lines]\n"));
    }

    /// Only a paste makes a label: the same words typed or pasted by hand
    /// stay plain text, before the label or after it exists.
    #[test]
    fn label_text_typed_by_hand_is_not_a_label() {
        let big = "x".repeat(PASTE_BLOCK_CHARS + 1);
        let mut c = at("Quote [Pasted text #1 1001 chars] then: |");
        c.paste(&big);
        assert_eq!(
            c.expanded(),
            format!("Quote [Pasted text #1 1001 chars] then: {big}")
        );

        let mut c = at("|");
        c.paste(&big);
        c.home();
        c.paste("[Pasted text #1 1001 chars] ");
        assert_eq!(
            c.text,
            "[Pasted text #1 1001 chars] [Pasted text #1 1001 chars]"
        );
        assert_eq!(c.expanded(), format!("[Pasted text #1 1001 chars] {big}"));
    }

    /// What is pasted is sent as pasted, invisible characters included.
    #[test]
    fn pasted_content_is_kept_verbatim() {
        let mut c = at("|");
        c.paste("A\u{2063}B");
        assert_eq!(c.expanded(), "A\u{2063}B");
        c.insert(" ");
        let large = format!("A\u{2063}B{}", "x".repeat(PASTE_BLOCK_CHARS));
        c.paste(&large);
        assert_eq!(c.expanded(), format!("A\u{2063}B {large}"));
    }

    /// A history walk replaces the draft and sets it again on the way back;
    /// the labels return with it, and with nothing else.
    #[test]
    fn a_draft_set_again_gets_its_labels_back() {
        let mut c = pasted(12);
        let (draft, sent) = (c.text.clone(), c.expanded());
        c.set("an older prompt".into());
        c.set("an even older prompt".into());
        assert_eq!(c.expanded(), "an even older prompt");
        c.set(draft.clone());
        assert_eq!(c.expanded(), sent);

        c.set(format!("{draft} "));
        assert_eq!(c.expanded(), format!("{draft} "));
    }

    #[test]
    fn a_label_moves_and_deletes_as_one_unit() {
        let mut c = pasted(12);
        c.insert(" end");
        c.move_word_left();
        c.move_left();
        assert_eq!(shown(&c), "see [Pasted text #1 +12 lines]| end");
        c.move_left();
        assert_eq!(shown(&c), "see |[Pasted text #1 +12 lines] end");
        c.move_right();
        assert_eq!(shown(&c), "see [Pasted text #1 +12 lines]| end");
        c.move_word_left();
        assert_eq!(shown(&c), "see |[Pasted text #1 +12 lines] end");
        c.move_word_right();
        assert_eq!(shown(&c), "see [Pasted text #1 +12 lines]| end");

        c.backspace();
        assert_eq!(shown(&c), "see | end");
        assert!(c.undo());
        assert_eq!(
            c.expanded(),
            format!("see {}\n end", ["line"; 12].join("\n"))
        );
        c.move_left();
        c.delete_forward();
        assert_eq!(shown(&c), "see | end");
        assert!(c.undo());
        c.move_right();
        c.delete_word_back();
        assert_eq!(shown(&c), "see | end");
    }

    #[test]
    fn a_label_wraps_whole_and_rows_step_over_it() {
        let mut c = at("ab|");
        c.paste(&"x".repeat(PASTE_BLOCK_CHARS + 1));
        c.insert("cd");
        let label = "[Pasted text #1 1001 chars]";
        let rows = c.rows(label.len() + 1);
        let shown: Vec<&str> = rows.iter().map(|r| &c.text[r.clone()]).collect();
        assert_eq!(shown, ["ab", label, "cd"]);

        // Too narrow for the label: it hard-breaks, and Up/Down still get
        // past it without stopping inside.
        let rows = c.rows(10);
        assert!(rows.len() > 3);
        while c.move_up(&rows) {
            assert!(c.cursor <= 2 || c.cursor >= 2 + label.len());
        }
        // The first row soft-wraps into the label, so its end is the label's row.
        assert_eq!(c.cursor, 1);
        while c.move_down(&rows) {
            assert!(c.cursor <= 2 || c.cursor >= 2 + label.len());
        }
        // The label's end is already on the last row.
        assert_eq!(c.cursor, 2 + label.len());
    }

    fn image(path: &str) -> Attachment {
        Attachment {
            name: path.to_string(),
            mime: "image/png".into(),
            size: 1,
            sha256: String::new(),
            path: Some(path.to_string()),
            data_url: String::new(),
        }
    }

    /// Images and text pastes count apart, and one paste is one undo step.
    #[test]
    fn images_go_in_as_markers_numbered_apart_from_text_pastes() {
        let mut c = pasted(12);
        c.insert(" ");
        c.paste_images(vec![image("/a.png"), image("/b.png")]);
        let images = "see [Pasted text #1 +12 lines] [Image #1] [Image #2]";
        assert_eq!(shown(&c), format!("{images}|"));
        c.paste(&"x".repeat(PASTE_BLOCK_CHARS + 1));
        c.paste_images(vec![image("/c.png")]);
        assert_eq!(
            shown(&c),
            format!("{images}[Pasted text #2 1001 chars][Image #3]|")
        );

        assert!(c.undo() && c.undo());
        assert_eq!(shown(&c), format!("{images}|"));
        assert!(c.undo());
        assert_eq!(shown(&c), "see [Pasted text #1 +12 lines] |");
        assert_eq!(c.message().1, []);
    }

    /// The message numbers the markers left in the draft by their place in
    /// it.
    #[test]
    fn a_message_holds_the_images_still_marked_in_text_order() {
        let mut c = at("|");
        c.paste_images(vec![image("/a.png"), image("/b.png")]);
        c.home();
        c.paste_images(vec![image("/c.png")]);
        c.insert(" vs [Image #9] ");
        assert_eq!(c.text, "[Image #3] vs [Image #9] [Image #1] [Image #2]");
        assert_eq!(
            c.message(),
            (
                "[Image #1] vs [Image #9] [Image #2] [Image #3]".to_string(),
                vec![image("/c.png"), image("/a.png"), image("/b.png")]
            )
        );
        assert_eq!(c.expanded(), "/c.png vs [Image #9] /a.png /b.png");

        c.delete_forward();
        assert_eq!(shown(&c), "[Image #3] vs [Image #9] | [Image #2]");
        assert_eq!(c.message().1, [image("/c.png"), image("/b.png")]);
        assert!(c.undo());
        assert_eq!(c.message().1.len(), 3);
    }

    /// A marker is a label: the cursor steps over it, and it wraps whole.
    #[test]
    fn an_image_marker_moves_and_wraps_as_one_unit() {
        let mut c = at("ab|");
        c.paste_images(vec![image("/a.png")]);
        c.insert("cd");
        let rows = c.rows("[Image #1]".len() + 1);
        let wrapped: Vec<&str> = rows.iter().map(|r| &c.text[r.clone()]).collect();
        assert_eq!(wrapped, ["ab", "[Image #1]", "cd"]);

        c.move_left();
        c.move_left();
        assert_eq!(shown(&c), "ab[Image #1]|cd");
        c.move_left();
        assert_eq!(shown(&c), "ab|[Image #1]cd");
        c.move_right();
        assert_eq!(shown(&c), "ab[Image #1]|cd");
    }

    #[test]
    fn submitting_forgets_the_pastes() {
        let mut c = pasted(12);
        let label = c.text.clone();
        c.clear_submitted();
        c.set(label.clone());
        assert_eq!(c.expanded(), label);
    }

    #[test]
    fn word_motion_crosses_whitespace_then_the_word() {
        let mut c = at("foo bar  baz|");
        c.move_word_left();
        assert_eq!(shown(&c), "foo bar  |baz");
        c.move_word_left();
        assert_eq!(shown(&c), "foo |bar  baz");
        c.move_word_right();
        assert_eq!(shown(&c), "foo bar|  baz");
        c.move_word_right();
        assert_eq!(shown(&c), "foo bar  baz|");
        // Both ends clamp rather than wrapping or panicking.
        c.move_word_right();
        assert_eq!(shown(&c), "foo bar  baz|");
        c.move_word_left();
        c.move_word_left();
        c.move_word_left();
        c.move_word_left();
        assert_eq!(shown(&c), "|foo bar  baz");
    }

    /// A path is one word: Ctrl+W takes all of it, not a slash-delimited part.
    #[test]
    fn delete_word_back_takes_a_whole_path() {
        let mut c = at("cat src/tui/app.rs|");
        c.delete_word_back();
        assert_eq!(shown(&c), "cat |");
        c.delete_word_back();
        assert_eq!(shown(&c), "|");
        // Nothing left to take.
        c.delete_word_back();
        assert_eq!(shown(&c), "|");
    }

    #[test]
    fn kills_cut_to_the_line_edges_only() {
        let mut c = at("first\nsec|ond\nthird");
        c.kill_to_line_end();
        assert_eq!(shown(&c), "first\nsec|\nthird");
        c.kill_to_line_start();
        assert_eq!(shown(&c), "first\n|\nthird");
    }

    /// Crossing a short line parks at its end but does not lose the column:
    /// the next step up returns to it, instead of dragging the cursor left.
    #[test]
    fn line_motion_holds_its_column_across_a_short_line() {
        let mut c = at("the longest line here\nab\nanother line|");
        assert!(c.move_up(&c.rows(usize::MAX)));
        // Column 12 does not exist on "ab": park at its end, still aiming.
        assert_eq!(shown(&c), "the longest line here\nab|\nanother line");
        assert!(c.move_up(&c.rows(usize::MAX)));
        assert_eq!(shown(&c), "the longest |line here\nab\nanother line");
        // A horizontal move ends the run, so the column is taken afresh.
        c.move_left();
        assert!(c.move_down(&c.rows(usize::MAX)));
        assert_eq!(shown(&c), "the longest line here\nab|\nanother line");
        assert!(c.move_down(&c.rows(usize::MAX)));
        assert_eq!(shown(&c), "the longest line here\nab\nanother lin|e");
    }

    /// The edges report "no line that way", which is what makes Up/Down fall
    /// through to the prompt history.
    #[test]
    fn line_motion_reports_the_edges() {
        let mut c = at("|only line");
        assert!(!c.move_up(&c.rows(usize::MAX)));
        assert!(!c.move_down(&c.rows(usize::MAX)));
        let mut c = at("first\nsec|ond");
        assert!(c.move_up(&c.rows(usize::MAX)));
        assert!(!c.move_up(&c.rows(usize::MAX)));
        assert!(c.move_down(&c.rows(usize::MAX)));
        assert!(!c.move_down(&c.rows(usize::MAX)));
    }

    /// Typing is one undo step; each deletion is its own.
    #[test]
    fn undo_coalesces_typing_and_separates_deletions() {
        let mut c = Composer::new();
        for ch in "hello".chars() {
            c.insert(&ch.to_string());
        }
        c.delete_word_back();
        assert_eq!(c.text, "");
        assert!(c.undo());
        assert_eq!(shown(&c), "hello|");
        assert!(c.undo());
        assert_eq!(shown(&c), "|");
        // Nothing older to take back.
        assert!(!c.undo());
    }

    /// Esc-clearing is recoverable; submitting is not — it left through `Up`.
    #[test]
    fn reset_is_undoable_and_submitting_is_not() {
        let mut c = Composer::new();
        c.insert("a prompt");
        c.reset();
        assert!(c.undo());
        assert_eq!(c.text, "a prompt");

        let mut c = Composer::new();
        c.insert("a prompt");
        c.clear_submitted();
        assert!(!c.undo());
        assert_eq!(c.text, "");
    }

    /// Multibyte text survives every operation with the cursor on a boundary.
    #[test]
    fn operations_stay_on_char_boundaries() {
        let mut c = at("héllo wörld|");
        c.delete_word_back();
        assert_eq!(shown(&c), "héllo |");
        c.insert("ünïcode");
        assert_eq!(shown(&c), "héllo ünïcode|");
        c.move_word_left();
        assert_eq!(shown(&c), "héllo |ünïcode");
        c.kill_to_line_end();
        assert_eq!(shown(&c), "héllo |");
    }
}
