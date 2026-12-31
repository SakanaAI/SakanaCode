//! Reading the edit dialects' ARGUMENTS for display.
//!
//! `apply_patch` and `edit_file` carry the whole change in their arguments: a
//! V4A patch already is a diff, and an `edit_file` call names the exact
//! strings it swaps. Both become unified-diff text here, which the tool card
//! then colorizes like any other diff.
//!
//! Deriving the view from the arguments — rather than asking the modules to
//! return a diff — leaves each dialect's RESULT wording untouched. Those
//! strings are ported verbatim from the provider whose dialect the module
//! imitates, and rewording them to feed our renderer would trade model
//! fidelity for a view we can build for free on this side.
//!
//! Every function here is total: malformed arguments yield `None` and the
//! card falls back to the generic one-line summary. A preview is a nicety,
//! never a parse the transcript depends on.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::Value;

use super::ui;

/// Unchanged lines a transcript row shows on each side of an `edit_file`
/// change. Three is the unified-diff convention.
pub(in crate::tui) const EDIT_CONTEXT: usize = 3;

/// The verbs a row gives an edit.
const ADDED: &str = "Added";
const DELETED: &str = "Deleted";
const EDITED: &str = "Edited";

/// V4A envelope markers that carry no diff content of their own.
const ENVELOPE: [&str; 3] = ["*** Begin Patch", "*** End Patch", "*** End of File"];

/// A tool card built from an edit call's arguments.
pub(in crate::tui) struct EditPreview {
    /// Header summary: the path(s) the call touches.
    pub header: String,
    /// Unified-diff body, ready for the card's diff renderer.
    pub diff: String,
    /// What the diff does, for a row that leaves it out.
    pub change: Change,
}

/// What an edit call does to its files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::tui) struct Change {
    /// `Added` or `Deleted` when that is all the call does, else `Edited`.
    pub verb: &'static str,
    /// The header summary, with both paths of a file that moves.
    pub files: String,
}

/// The preview for an edit-dialect call; `None` for every other tool.
///
/// Both dialects ship as separately-activatable modules, so either may be
/// absent from a session — matching on the tool name (rather than on some
/// registry lookup) keeps this working whichever pair is enabled.
///
/// `context` caps the unchanged lines kept around an `edit_file` change;
/// `usize::MAX` keeps both strings whole. A patch carries its own context.
///
/// File paths inside the workspace `cwd` show relative to it; `None` keeps
/// them as the call sent them.
pub(in crate::tui) fn preview(
    tool: &str,
    args: &str,
    context: usize,
    cwd: Option<&Path>,
) -> Option<EditPreview> {
    match tool {
        "apply_patch" => apply_patch(args, cwd),
        "edit_file" => edit_file(args, context, cwd),
        _ => None,
    }
}

/// Rewrite a V4A patch as unified-diff text.
///
/// The hunk bodies pass through untouched — V4A already prefixes its lines
/// with ` `, `-` and `+`. Only the file operations need translating, since a
/// `*** Update File:` header has no `---`/`+++` counterpart, and Add/Delete
/// carry no `@@` at all.
fn apply_patch(args: &str, cwd: Option<&Path>) -> Option<EditPreview> {
    let value: Value = serde_json::from_str(args).ok()?;
    let input = value.get("input")?.as_str()?;

    let mut files: Vec<String> = Vec::new();
    let mut verbs: Vec<&'static str> = Vec::new();
    // Where the first file, the one the summary names, moves to.
    let mut moved: Option<String> = None;
    let mut diff = String::new();
    // The file header waits until a body line actually needs it, so a
    // `*** Move to:` arriving after the op can still redirect the `+++` side.
    let mut pending: Option<(String, String)> = None;
    // Add and Delete have no `@@` of their own; one is synthesized on first use.
    let mut synthetic: Option<&str> = None;

    for line in input.lines() {
        let marker = line.trim_end();
        if ENVELOPE.contains(&marker) {
            continue;
        }
        if let Some(path) = op_path(marker, "*** Add File: ", cwd) {
            // The file before may have no body (a bare `*** Delete File:`):
            // its header goes out before this one takes its place.
            flush_file_header(&mut diff, &mut pending, &mut synthetic);
            files.push(path.clone());
            verbs.push(ADDED);
            pending = Some(("/dev/null".to_owned(), path));
            synthetic = Some("@@ added @@");
            continue;
        }
        if let Some(path) = op_path(marker, "*** Delete File: ", cwd) {
            flush_file_header(&mut diff, &mut pending, &mut synthetic);
            files.push(path.clone());
            verbs.push(DELETED);
            pending = Some((path, "/dev/null".to_owned()));
            synthetic = Some("@@ deleted @@");
            continue;
        }
        if let Some(path) = op_path(marker, "*** Update File: ", cwd) {
            flush_file_header(&mut diff, &mut pending, &mut synthetic);
            files.push(path.clone());
            verbs.push(EDITED);
            pending = Some((path.clone(), path));
            synthetic = None;
            continue;
        }
        if let Some(path) = op_path(marker, "*** Move to: ", cwd) {
            if let Some((_, new)) = pending.as_mut() {
                if files.len() == 1 {
                    moved = Some(path.clone());
                }
                *new = path;
            }
            continue;
        }
        if let Some(rest) = marker.strip_prefix("@@") {
            // A real hunk header follows, so the synthesized one is dropped
            // before the file header flushes.
            synthetic = None;
            flush_file_header(&mut diff, &mut pending, &mut synthetic);
            diff.push_str(&hunk_marker(rest));
            diff.push('\n');
            continue;
        }
        flush_file_header(&mut diff, &mut pending, &mut synthetic);
        diff.push_str(line);
        diff.push('\n');
    }
    // A file operation with no body of its own — a bare `*** Delete File:` is
    // the ordinary case — still names both sides.
    flush_file_header(&mut diff, &mut pending, &mut synthetic);

    // No file operation means this was not a patch we understand; the generic
    // summary is a better answer than an empty diff.
    if files.is_empty() {
        return None;
    }
    let header = file_summary(&files);
    if let Some(path) = moved {
        let _ = write!(files[0], " → {path}");
    }
    let same_verb = verbs.iter().all(|verb| *verb == verbs[0]);
    Some(EditPreview {
        header,
        diff,
        change: Change {
            verb: if same_verb { verbs[0] } else { EDITED },
            files: file_summary(&files),
        },
    })
}

/// Rewrite an `edit_file` call as unified-diff text.
///
/// The exact replacement is known from the arguments alone, so the diff needs
/// no file read: the strings' common leading and trailing lines become
/// context, and what remains between them is the change.
fn edit_file(args: &str, context: usize, cwd: Option<&Path>) -> Option<EditPreview> {
    let value: Value = serde_json::from_str(args).ok()?;
    let path = shown_path(value.get("file_path")?.as_str()?, cwd);
    let old = value.get("old_string")?.as_str()?;
    let new = value.get("new_string")?.as_str()?;
    let every = value
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let old_lines: Vec<&str> = old.split('\n').collect();
    let new_lines: Vec<&str> = new.split('\n').collect();
    let (pre, suf) = common_edges(&old_lines, &new_lines);

    let mut diff = String::new();
    let _ = writeln!(diff, "--- {path}");
    let _ = writeln!(diff, "+++ {path}");
    diff.push_str(if every {
        "@@ every occurrence @@\n"
    } else {
        "@@ @@\n"
    });
    for line in &old_lines[pre.saturating_sub(context)..pre] {
        let _ = writeln!(diff, " {line}");
    }
    for line in &old_lines[pre..old_lines.len() - suf] {
        let _ = writeln!(diff, "-{line}");
    }
    for line in &new_lines[pre..new_lines.len() - suf] {
        let _ = writeln!(diff, "+{line}");
    }
    let after = old_lines.len() - suf;
    for line in &old_lines[after..after.saturating_add(context).min(old_lines.len())] {
        let _ = writeln!(diff, " {line}");
    }

    let header = if every {
        format!("{path} (every occurrence)")
    } else {
        path.to_owned()
    };
    Some(EditPreview {
        diff,
        change: Change {
            // The dialect creates a file from an empty `old_string`, and
            // refuses one for a file that exists.
            verb: if old.is_empty() { ADDED } else { EDITED },
            files: header.clone(),
        },
        header,
    })
}

/// The path named by a `*** <Op>: <path>` line.
fn op_path(line: &str, prefix: &str, cwd: Option<&Path>) -> Option<String> {
    let path = line.strip_prefix(prefix)?.trim();
    (!path.is_empty()).then(|| shown_path(path, cwd).to_owned())
}

/// `path` relative to the workspace `cwd`, or as sent without one.
fn shown_path<'a>(path: &'a str, cwd: Option<&Path>) -> &'a str {
    cwd.map_or(path, |cwd| ui::relative_path(path, cwd))
}

/// Emit the held `---`/`+++` pair and any synthesized hunk marker, in that
/// order, so the body line that triggered the flush lands under both.
fn flush_file_header(
    diff: &mut String,
    pending: &mut Option<(String, String)>,
    synthetic: &mut Option<&str>,
) {
    if let Some((old, new)) = pending.take() {
        let _ = writeln!(diff, "--- {old}");
        let _ = writeln!(diff, "+++ {new}");
    }
    if let Some(head) = synthetic.take() {
        diff.push_str(head);
        diff.push('\n');
    }
}

/// Normalize a V4A `@@` line into a hunk header the card recognizes.
///
/// V4A locates a hunk by context (`@@ class BaseClass`) rather than by line
/// numbers, so no `-old +new` range can be reconstructed — the card renders
/// these with a blank gutter, which is the honest result.
fn hunk_marker(rest: &str) -> String {
    let rest = rest.trim();
    if rest.is_empty() {
        "@@ @@".to_owned()
    } else {
        format!("@@ {rest} @@")
    }
}

/// How many leading and trailing lines the two sides share.
fn common_edges(old: &[&str], new: &[&str]) -> (usize, usize) {
    let max = old.len().min(new.len());
    let mut pre = 0;
    while pre < max && old[pre] == new[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < max - pre && old[old.len() - 1 - suf] == new[new.len() - 1 - suf] {
        suf += 1;
    }
    (pre, suf)
}

/// The header summary for a patch: its first file, and how many others it
/// touches. A multi-file patch is common enough that the count matters more
/// than a list that would be clipped anyway.
fn file_summary(files: &[String]) -> String {
    match files.len() {
        0 => String::new(),
        1 => files[0].clone(),
        n => format!("{} +{} more", files[0], n - 1),
    }
}

// ── tests ─────────────────────────────────────────────────────────────────
// Asserts on the generated diff TEXT: the card's colorizing and gutters are
// toolcard's tests, and both meet at the `@@ ` prefix asserted here.
#[cfg(test)]
mod tests {
    use super::*;

    fn args(json: serde_json::Value) -> String {
        json.to_string()
    }

    fn change(verb: &'static str, files: &str) -> Change {
        Change {
            verb,
            files: files.to_owned(),
        }
    }

    /// A patch's hunk body passes through, under a synthesized file header.
    #[test]
    fn update_becomes_a_unified_diff() {
        let patch = "*** Begin Patch\n\
                     *** Update File: src/main.py\n\
                     @@ def greet():\n\
                     -print(\"Hi\")\n\
                     +print(\"Hello\")\n\
                     *** End Patch";
        let p = preview(
            "apply_patch",
            &args(serde_json::json!({ "input": patch })),
            EDIT_CONTEXT,
            None,
        )
        .unwrap();
        assert_eq!(p.header, "src/main.py");
        assert_eq!(
            p.diff,
            "--- src/main.py\n\
             +++ src/main.py\n\
             @@ def greet(): @@\n\
             -print(\"Hi\")\n\
             +print(\"Hello\")\n"
        );
    }

    /// A rename redirects the `+++` side even though it follows the op line.
    #[test]
    fn move_to_redirects_the_new_side() {
        let patch = "*** Begin Patch\n\
                     *** Update File: src/app.py\n\
                     *** Move to: src/main.py\n\
                     @@\n\
                     -old\n\
                     +new\n\
                     *** End Patch";
        let p = preview(
            "apply_patch",
            &args(serde_json::json!({ "input": patch })),
            EDIT_CONTEXT,
            None,
        )
        .unwrap();
        assert_eq!(p.header, "src/app.py");
        assert_eq!(p.change, change(EDITED, "src/app.py → src/main.py"));
        assert!(
            p.diff
                .starts_with("--- src/app.py\n+++ src/main.py\n@@ @@\n"),
            "{}",
            p.diff
        );
    }

    /// Add and Delete get a hunk marker of their own, so the card sees a diff.
    #[test]
    fn add_and_delete_are_given_hunk_markers() {
        let patch = "*** Begin Patch\n\
                     *** Add File: hello.txt\n\
                     +Hello world\n\
                     *** Delete File: obsolete.txt\n\
                     *** End Patch";
        let p = preview(
            "apply_patch",
            &args(serde_json::json!({ "input": patch })),
            EDIT_CONTEXT,
            None,
        )
        .unwrap();
        assert_eq!(p.header, "hello.txt +1 more");
        // Two different operations have no verb in common.
        assert_eq!(p.change, change(EDITED, "hello.txt +1 more"));
        assert_eq!(
            p.diff,
            concat!(
                "--- /dev/null\n",
                "+++ hello.txt\n",
                "@@ added @@\n",
                "+Hello world\n",
                "--- obsolete.txt\n",
                "+++ /dev/null\n",
                "@@ deleted @@\n",
            )
        );
    }

    /// File operations with no body, one after another, each keep their
    /// header: none is replaced by the next.
    #[test]
    fn consecutive_deletes_each_show() {
        let patch = "*** Begin Patch\n\
                     *** Delete File: a.txt\n\
                     *** Delete File: b.txt\n\
                     *** Delete File: c.txt\n\
                     *** End Patch";
        let p = preview(
            "apply_patch",
            &args(serde_json::json!({ "input": patch })),
            EDIT_CONTEXT,
            None,
        )
        .unwrap();
        assert_eq!(p.header, "a.txt +2 more");
        assert_eq!(p.change, change(DELETED, "a.txt +2 more"));
        assert_eq!(
            p.diff,
            concat!(
                "--- a.txt\n+++ /dev/null\n@@ deleted @@\n",
                "--- b.txt\n+++ /dev/null\n@@ deleted @@\n",
                "--- c.txt\n+++ /dev/null\n@@ deleted @@\n",
            )
        );
    }

    /// An `edit_file` swap keeps the shared lines as context.
    #[test]
    fn edit_keeps_common_lines_as_context() {
        let p = preview(
            "edit_file",
            &args(serde_json::json!({
                "file_path": "src/lib.rs",
                "old_string": "fn a() {\n    one();\n}",
                "new_string": "fn a() {\n    two();\n}",
            })),
            EDIT_CONTEXT,
            None,
        )
        .unwrap();
        assert_eq!(p.header, "src/lib.rs");
        assert_eq!(
            p.diff,
            concat!(
                "--- src/lib.rs\n",
                "+++ src/lib.rs\n",
                "@@ @@\n",
                " fn a() {\n",
                "-    one();\n",
                "+    two();\n",
                " }\n",
            )
        );
    }

    /// An empty `old_string` creates the file.
    #[test]
    fn edit_without_an_old_string_adds_the_file() {
        let verb = |old: &str| {
            let args = args(serde_json::json!({
                "file_path": "a.rs",
                "old_string": old,
                "new_string": "x",
            }));
            preview("edit_file", &args, EDIT_CONTEXT, None)
                .unwrap()
                .change
                .verb
        };
        assert_eq!((verb(""), verb("y")), (ADDED, EDITED));
    }

    /// `replace_all` is said once, in both the header and the hunk marker.
    #[test]
    fn replace_all_is_announced() {
        let p = preview(
            "edit_file",
            &args(serde_json::json!({
                "file_path": "a.rs",
                "old_string": "x",
                "new_string": "y",
                "replace_all": true,
            })),
            EDIT_CONTEXT,
            None,
        )
        .unwrap();
        assert_eq!(p.header, "a.rs (every occurrence)");
        assert!(p.diff.contains("@@ every occurrence @@"));
    }

    /// Context is capped, so a large surrounding block does not flood the
    /// card; uncapped, the diff holds every line of both strings.
    #[test]
    fn context_is_capped_at_three_lines() {
        let shared = (1..=8)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let edit = args(serde_json::json!({
            "file_path": "a.rs",
            "old_string": format!("{shared}\nold\n{shared}"),
            "new_string": format!("{shared}\nnew\n{shared}"),
        }));
        let context = |cap| {
            let p = preview("edit_file", &edit, cap, None).unwrap();
            p.diff.lines().filter(|l| l.starts_with(' ')).count()
        };
        assert_eq!(context(EDIT_CONTEXT), EDIT_CONTEXT * 2);
        assert_eq!(context(usize::MAX), 16);
    }

    /// Every other tool, and every unparseable argument, opts out.
    #[test]
    fn non_edit_tools_and_bad_arguments_have_no_preview() {
        assert!(preview("bash", r#"{"command":"ls"}"#, EDIT_CONTEXT, None).is_none());
        assert!(preview("apply_patch", "not json", EDIT_CONTEXT, None).is_none());
        assert!(preview(
            "apply_patch",
            r#"{"input":"no file ops"}"#,
            EDIT_CONTEXT,
            None
        )
        .is_none());
        assert!(preview("edit_file", r#"{"file_path":"a.rs"}"#, EDIT_CONTEXT, None).is_none());
    }
}
