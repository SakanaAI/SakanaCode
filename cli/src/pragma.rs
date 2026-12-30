//! Pragma comments: directives a module asks the model to append for the
//! host.
//!
//! A frontend removes them from text a person or a script reads: the plain
//! output of `exec`, its `-o` file, and what `/copy` takes. Output that
//! reports the message as stored, such as the `exec --json` items, keeps
//! them.

/// `text` without the pragma comments a module asked the model to append
/// (`@std/session-title`): directives for the host, not output for a script.
/// Any other HTML comment is the model's own text and passes through.
pub(crate) fn without_pragmas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("<!--") {
        let Some(len) = rest[at + 4..].find("-->") else {
            break;
        };
        let end = at + 4 + len + 3;
        // Modules trim the comment body before matching their marker.
        if rest[at + 4..at + 4 + len]
            .trim_start()
            .starts_with("pragma[")
        {
            // The whitespace that set the pragma apart goes with it.
            out.push_str(rest[..at].trim_end());
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// A reply read piece by piece, with its pragma comments left out.
///
/// The text of a comment is held until the comment closes, since only then
/// is it known to be a pragma.
#[derive(Clone, Debug, Default)]
pub(crate) struct PragmaStream {
    /// Text not yet released: from the start of an open comment on.
    held: String,
}

impl PragmaStream {
    /// Add the next piece of the reply and return the text that is safe to
    /// show now.
    pub(crate) fn push(&mut self, piece: &str) -> String {
        self.held.push_str(piece);
        let keep_from = match self.held.rfind("<!--") {
            // The last comment is still open.
            Some(at) if !self.held[at..].contains("-->") => at,
            // The text may end partway into a comment's opening.
            _ => {
                let opening = ["<!-", "<!", "<"]
                    .into_iter()
                    .find(|start| self.held.ends_with(start))
                    .map_or(0, str::len);
                self.held.len() - opening
            }
        };
        let held = self.held.split_off(keep_from);
        let ready = std::mem::replace(&mut self.held, held);
        without_pragmas(&ready)
    }

    /// End the reply and return the text still held.
    pub(crate) fn finish(&mut self) -> String {
        without_pragmas(&std::mem::take(&mut self.held))
    }
}

#[cfg(test)]
mod tests {
    use super::without_pragmas;
    use super::PragmaStream;

    #[test]
    fn a_streamed_reply_loses_its_pragmas_however_it_is_cut() {
        let reply = "See <!-- a note --> this < that.\n\n<!-- pragma[title]: Fix -->";
        for size in 1..reply.len() {
            let mut stream = PragmaStream::default();
            let pieces: Vec<&str> = reply
                .as_bytes()
                .chunks(size)
                .map(|piece| std::str::from_utf8(piece).unwrap())
                .collect();
            let mut shown: String = pieces.iter().map(|piece| stream.push(piece)).collect();
            shown.push_str(&stream.finish());
            assert_eq!(
                shown.trim_end(),
                "See <!-- a note --> this < that.",
                "{size}"
            );
        }
        // A comment that never closes is the model's own text.
        let mut stream = PragmaStream::default();
        assert_eq!(stream.push("a <!-- pragma["), "a ");
        assert_eq!(stream.finish(), "<!-- pragma[");
    }

    #[test]
    fn pragma_comments_leave_the_text_output() {
        let pragma = r#"<!--pragma[@std/session-title] {"title":"Rust errors"}-->"#;
        assert_eq!(without_pragmas(&format!("Done.\n\n{pragma}")), "Done.");
        assert_eq!(without_pragmas(&format!("a {pragma} b")), "a b");
        assert_eq!(without_pragmas(pragma), "");
        // Spelled with padding or over two lines, as the module's parser accepts.
        let padded = "Done.\n<!-- pragma[@std/session-title]\n{\"title\":\"Rust\"} -->";
        assert_eq!(without_pragmas(padded), "Done.");
        assert_eq!(
            without_pragmas("<!-- a --> x <!--pragma[y] 1-->"),
            "<!-- a --> x"
        );
        // The model's own comments, and an unclosed pragma, are its text.
        let html = "<!-- header -->\n<p>hi</p>";
        assert_eq!(without_pragmas(html), html);
        assert_eq!(without_pragmas("x <!--pragma[y] {"), "x <!--pragma[y] {");
    }
}
