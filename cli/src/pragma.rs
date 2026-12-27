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

#[cfg(test)]
mod tests {
    use super::without_pragmas;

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
