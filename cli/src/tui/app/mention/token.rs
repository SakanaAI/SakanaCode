//! The `@` mention under the cursor, read from the draft and written back.

use std::ops::Range;
use std::path::Path;

/// One mention in a draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Token {
    /// The whole mention in the draft, from its `@` to its end.
    pub(super) span: Range<usize>,
    /// The path typed so far, without quotes or line numbers.
    pub(super) query: String,
    /// The trailing `:120` or `:120-160`, also half typed, else empty.
    pub(super) suffix: String,
}

impl Token {
    /// The mention in `text` that holds `cursor`.
    ///
    /// A mention starts at an `@` that opens the text or follows whitespace,
    /// and runs to the next whitespace. In `@"a b.rs"` the quotes keep the
    /// spaces, and what touches the closing quote still belongs to the mention.
    /// While the closing quote is missing, the mention ends with the word the
    /// cursor is in.
    ///
    /// # Returns
    /// `None` outside a mention, and for a path that leaves the workspace:
    /// absolute, under `~`, or through `..`.
    pub(super) fn at(text: &str, cursor: usize) -> Option<Self> {
        let mut from = 0;
        loop {
            let at = text[from..]
                .match_indices('@')
                .map(|(i, _)| from + i)
                .find(|&i| i == 0 || text[..i].ends_with(char::is_whitespace))
                .filter(|&at| at < cursor)?;
            let token = Self::parse(text, at, cursor);
            if cursor <= token.span.end {
                return (!leaves_workspace(&token.query)).then_some(token);
            }
            from = token.span.end;
        }
    }

    /// Read the mention whose `@` is at `at`.
    fn parse(text: &str, at: usize, cursor: usize) -> Self {
        let word_end = |from: usize| {
            text[from..]
                .find(char::is_whitespace)
                .map_or(text.len(), |i| from + i)
        };
        let mut quoted = "";
        let mut rest = at + 1;
        let mut end = word_end(rest);
        if text[rest..].starts_with('"') {
            rest += 1;
            let line = text[rest..].split('\n').next().unwrap_or_default();
            if let Some(close) = line.find('"') {
                quoted = &line[..close];
                rest += close + 1;
                end = word_end(rest);
            } else {
                end = word_end(cursor.clamp(rest, rest + line.len()));
            }
        }
        let tail = &text[rest..end];
        // `@:12` has no path before the colon, so the colon is the path's.
        let cut = suffix_start(tail).filter(|&cut| cut > 0 || !quoted.is_empty());
        let (path, suffix) = tail.split_at(cut.unwrap_or(tail.len()));
        Self {
            span: at..end,
            query: format!("{quoted}{path}"),
            suffix: suffix.to_string(),
        }
    }

    /// The mention rewritten to name `path`, its line numbers kept.
    pub(super) fn completed(&self, path: &str) -> String {
        if path.contains(char::is_whitespace) {
            format!("@\"{path}\"{}", self.suffix)
        } else {
            format!("@{path}{}", self.suffix)
        }
    }
}

/// Where the line reference that ends `word` starts, if it ends in one.
///
/// A reference still being typed counts: `:`, `:120-`.
fn suffix_start(word: &str) -> Option<usize> {
    let colon = word.rfind(':')?;
    let lines = &word[colon + 1..];
    let (first, last) = lines.split_once('-').unwrap_or((lines, ""));
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let ranged = lines.contains('-');
    (digits(first) && digits(last) && !(ranged && first.is_empty())).then_some(colon)
}

/// Whether `query` points outside the workspace.
fn leaves_workspace(query: &str) -> bool {
    query.starts_with(['/', '\\', '~'])
        || Path::new(query).is_absolute()
        || query.split(['/', '\\']).any(|part| part == "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mention at the `|` in `marked`, as `(mention, query, suffix)`.
    fn at(marked: &str) -> Option<(String, String, String)> {
        let cursor = marked.find('|').expect("mark the cursor with |");
        let text = marked.replacen('|', "", 1);
        let token = Token::at(&text, cursor)?;
        Some((text[token.span].to_string(), token.query, token.suffix))
    }

    fn found(mention: &str, query: &str, suffix: &str) -> Option<(String, String, String)> {
        Some((mention.into(), query.into(), suffix.into()))
    }

    #[test]
    fn a_mention_starts_the_draft_or_follows_whitespace() {
        assert_eq!(at("@|"), found("@", "", ""));
        assert_eq!(at("@src|"), found("@src", "src", ""));
        assert_eq!(at("read @src|"), found("@src", "src", ""));
        assert_eq!(at("read\n@src|"), found("@src", "src", ""));
        assert_eq!(at("読む\u{3000}@日本|"), found("@日本", "日本", ""));

        assert_eq!(at("user@example.com|"), None);
        assert_eq!(at("(@src|"), None);
        assert_eq!(at("plain|"), None);
    }

    #[test]
    fn the_cursor_has_to_be_inside_it() {
        assert_eq!(at("|@src"), None);
        assert_eq!(at("@src |"), None);
        assert_eq!(at("@src and| more"), None);
        // Anywhere inside takes the whole mention.
        assert_eq!(at("see @s|rc/a.rs now"), found("@src/a.rs", "src/a.rs", ""));
        assert_eq!(at("@one @t|wo @three"), found("@two", "two", ""));
    }

    #[test]
    fn quotes_keep_spaces_in_one_mention() {
        let whole = found("@\"a b.rs\"", "a b.rs", "");
        assert_eq!(at("@\"a b.rs\"|"), whole);
        assert_eq!(at("see @\"a| b.rs\" now"), whole);
        assert_eq!(at("@\"a b.rs\" |"), None);
        // An `@` inside the quotes starts nothing.
        assert_eq!(at("@\"a @b|\""), found("@\"a @b\"", "a @b", ""));
        // The path goes on after the quote a completed directory ends with.
        assert_eq!(
            at("@\"my dir/\"no|"),
            found("@\"my dir/\"no", "my dir/no", "")
        );
    }

    #[test]
    fn an_open_quote_ends_with_the_word_at_the_cursor() {
        assert_eq!(at("@\"|"), found("@\"", "", ""));
        assert_eq!(at("@\"a b|"), found("@\"a b", "a b", ""));
        assert_eq!(at("@\"a b| and more"), found("@\"a b", "a b", ""));
        assert_eq!(at("@\"a b\nnext \"line|\""), None);
        assert_eq!(at("@\"a b\n@src|"), found("@src", "src", ""));
    }

    #[test]
    fn line_numbers_are_kept_apart_from_the_path() {
        assert_eq!(at("@a.rs:120|"), found("@a.rs:120", "a.rs", ":120"));
        assert_eq!(
            at("@a|.rs:120-160"),
            found("@a.rs:120-160", "a.rs", ":120-160")
        );
        assert_eq!(at("@\"a b\":12|"), found("@\"a b\":12", "a b", ":12"));
        // One still being typed is one already.
        assert_eq!(at("@a.rs:|"), found("@a.rs:", "a.rs", ":"));
        assert_eq!(at("@a.rs:12-|"), found("@a.rs:12-", "a.rs", ":12-"));
        assert_eq!(at("@\"a b\":|"), found("@\"a b\":", "a b", ":"));

        assert_eq!(at("@a:1:2|"), found("@a:1:2", "a:1", ":2"));
        for plain in ["a.rs:x", "a.rs:-3", "a.rs:1-2-3", ":12"] {
            assert_eq!(
                at(&format!("@{plain}|")),
                found(&format!("@{plain}"), plain, "")
            );
        }
    }

    #[test]
    fn a_path_out_of_the_workspace_is_no_mention() {
        for query in ["/etc/passwd", "~", "~/notes", "..", "../x", "src/../../x"] {
            assert_eq!(at(&format!("@{query}|")), None, "{query}");
            assert_eq!(at(&format!("@\"{query}|")), None, "{query}");
        }
        assert_eq!(at("@a..b|"), found("@a..b", "a..b", ""));
    }

    #[test]
    fn a_completed_mention_quotes_whitespace_and_keeps_the_lines() {
        let token = Token::at("@x:12-14", 2).unwrap();
        assert_eq!(token.completed("src/a.rs"), "@src/a.rs:12-14");
        assert_eq!(token.completed("my dir/a.rs"), "@\"my dir/a.rs\":12-14");
        let token = Token::at("@x:12-", 2).unwrap();
        assert_eq!(token.completed("src/a.rs"), "@src/a.rs:12-");
    }
}
