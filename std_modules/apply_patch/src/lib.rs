//! `@std/apply-patch` — the apply_patch editing dialect as a wasm tool
//! module.
//!
//! OpenAI/Codex's V4A patch format: one call may add, delete, move and
//! update several files, located with tiered fuzzy context matching and
//! verified in full before the first write. The dialect's locating rules and
//! failure wording are reproduced verbatim — that is the surface its model
//! family was reinforced on. Confinement, the `_ctx` session context, and
//! the atomic file operations live in the SDK's `scoped_fs`, shared with the
//! sibling dialect module.

#[allow(warnings)]
mod bindings;

use bindings::Guest;

use sakanacode_sdk::scoped_fs::{apply_ops, check_write_scope, respond, Ctx, FileOp};
use serde_json::Value;

struct Component;

/// Under the sandbox, writes go through the host's atomic, permission-
/// preserving `replace-file`; the native test builds keep the shared
/// crate's local stand-in (the generated import is an unlinkable stub off
/// wasm).
#[cfg(target_arch = "wasm32")]
fn host_replace_file(path: &str, content: &str) -> Result<(), String> {
    bindings::sakanacode::tool::host::replace_file(path, content)
}

#[cfg(target_arch = "wasm32")]
fn host_remove_file(path: &str) -> Result<(), String> {
    bindings::sakanacode::tool::host::remove_file(path)
}

impl Guest for Component {
    fn invoke(tool_name: String, args_json: String) -> String {
        #[cfg(target_arch = "wasm32")]
        {
            sakanacode_sdk::scoped_fs::set_host_replace_file(host_replace_file);
            sakanacode_sdk::scoped_fs::set_host_remove_file(host_remove_file);
        }
        let result = match tool_name.as_str() {
            "apply_patch" => run(&args_json),
            other => Err(format!("unknown tool: {other}")),
        };
        respond(result)
    }
}

pub fn run(args_json: &str) -> Result<String, String> {
    let args: Value =
        serde_json::from_str(args_json).map_err(|e| format!("invalid arguments: {e}"))?;
    let ctx = Ctx::from_args(&args);
    let input = args["input"]
        .as_str()
        .ok_or("missing required argument: input")?;

    let hunks = parse_patch(input).map_err(|e| format!("apply_patch verification failed: {e}"))?;
    // Scope before the verify reads: inside the sandbox an out-of-scope
    // file reads as missing, and the model must hear "denied", not
    // "failed to read".
    let scope_probe: Vec<FileOp> = hunks
        .iter()
        .flat_map(|hunk| hunk.touched(&ctx))
        .map(|path| FileOp::Delete { path })
        .collect();
    if scope_probe.is_empty() {
        return Err("No files were modified.".to_owned());
    }
    check_write_scope(&ctx, &scope_probe)?;
    let verified =
        verify(&ctx, &hunks).map_err(|e| format!("apply_patch verification failed: {e}"))?;
    apply_ops(&verified.ops)?;

    let mut out = String::from("Success. Updated the following files:\n");
    for p in &verified.added {
        out.push_str(&format!("A {p}\n"));
    }
    for p in &verified.modified {
        out.push_str(&format!("M {p}\n"));
    }
    for p in &verified.deleted {
        out.push_str(&format!("D {p}\n"));
    }
    Ok(out)
}

// -- parsing (a faithful port of codex-rs/apply-patch) ------------------

const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
const END_PATCH_MARKER: &str = "*** End Patch";
const ADD_FILE_MARKER: &str = "*** Add File: ";
const DELETE_FILE_MARKER: &str = "*** Delete File: ";
const UPDATE_FILE_MARKER: &str = "*** Update File: ";
const MOVE_TO_MARKER: &str = "*** Move to: ";
const EOF_MARKER: &str = "*** End of File";
const CHANGE_CONTEXT_MARKER: &str = "@@ ";
const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) enum Hunk {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_path: Option<String>,
        chunks: Vec<UpdateFileChunk>,
    },
}

impl Hunk {
    /// Every path the hunk writes or removes, resolved.
    fn touched(&self, ctx: &Ctx) -> Vec<String> {
        match self {
            Self::Add { path, .. } | Self::Delete { path } => vec![ctx.resolve(path)],
            Self::Update {
                path,
                move_path: None,
                ..
            } => vec![ctx.resolve(path)],
            Self::Update {
                path,
                move_path: Some(dest),
                ..
            } => vec![ctx.resolve(path), ctx.resolve(dest)],
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Add { path, .. } | Self::Delete { path } | Self::Update { path, .. } => path,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub(crate) struct UpdateFileChunk {
    /// A single line of context (`@@ …`) that narrows where the chunk
    /// sits; `old_lines` must occur after it.
    pub(crate) change_context: Option<String>,
    pub(crate) old_lines: Vec<String>,
    pub(crate) new_lines: Vec<String>,
    /// `*** End of File`: `old_lines` must sit at the end of the file.
    pub(crate) is_end_of_file: bool,
}

/// Parse a whole patch. Lenient about the GPT-4.1 heredoc wrapping
/// (`<<'EOF' … EOF`) exactly like Codex.
pub(crate) fn parse_patch(patch: &str) -> Result<Vec<Hunk>, String> {
    let lines: Vec<&str> = patch.trim().lines().collect();
    let body = check_patch_boundaries_lenient(&lines)?;
    let mut hunks = Vec::new();
    let mut remaining = body;
    let mut line_number = 2;
    while !remaining.is_empty() {
        let (hunk, n) = parse_one_hunk(remaining, line_number)?;
        hunks.push(hunk);
        line_number += n;
        remaining = &remaining[n..];
    }
    Ok(hunks)
}

fn check_patch_boundaries_strict<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str], String> {
    let (first, last) = match lines {
        [] => (None, None),
        [one] => (Some(one), Some(one)),
        [first, .., last] => (Some(first), Some(last)),
    };
    check_start_and_end_lines_strict(first, last)?;
    Ok(&lines[1..lines.len() - 1])
}

fn check_patch_boundaries_lenient<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str], String> {
    let original_err = match check_patch_boundaries_strict(lines) {
        Ok(body) => return Ok(body),
        Err(e) => e,
    };
    match lines {
        [first, .., last]
            if (*first == "<<EOF" || *first == "<<'EOF'" || *first == "<<\"EOF\"")
                && last.ends_with("EOF")
                && lines.len() >= 4 =>
        {
            check_patch_boundaries_strict(&lines[1..lines.len() - 1])
        }
        _ => Err(original_err),
    }
}

fn check_start_and_end_lines_strict(
    first: Option<&&str>,
    last: Option<&&str>,
) -> Result<(), String> {
    let first = first.map(|l| l.trim());
    let last = last.map(|l| l.trim());
    match (first, last) {
        (Some(f), Some(l)) if f == BEGIN_PATCH_MARKER && l == END_PATCH_MARKER => Ok(()),
        (Some(f), _) if f != BEGIN_PATCH_MARKER => {
            Err("invalid patch: The first line of the patch must be '*** Begin Patch'".to_owned())
        }
        _ => Err("invalid patch: The last line of the patch must be '*** End Patch'".to_owned()),
    }
}

fn invalid_hunk(line_number: usize, message: String) -> String {
    format!("invalid hunk at line {line_number}, {message}")
}

/// Parse one file operation from the head of `lines`; returns it and how
/// many lines it consumed.
fn parse_one_hunk(lines: &[&str], line_number: usize) -> Result<(Hunk, usize), String> {
    let first_line = lines[0].trim();
    if let Some(path) = first_line.strip_prefix(ADD_FILE_MARKER) {
        let mut contents = String::new();
        let mut parsed = 1;
        for l in &lines[1..] {
            if let Some(added) = l.strip_prefix('+') {
                contents.push_str(added);
                contents.push('\n');
                parsed += 1;
            } else {
                break;
            }
        }
        return Ok((
            Hunk::Add {
                path: path.to_owned(),
                contents,
            },
            parsed,
        ));
    }
    if let Some(path) = first_line.strip_prefix(DELETE_FILE_MARKER) {
        return Ok((
            Hunk::Delete {
                path: path.to_owned(),
            },
            1,
        ));
    }
    if let Some(path) = first_line.strip_prefix(UPDATE_FILE_MARKER) {
        let mut remaining = &lines[1..];
        let mut parsed = 1;
        let move_path = remaining
            .first()
            .and_then(|l| l.strip_prefix(MOVE_TO_MARKER))
            .map(str::to_owned);
        if move_path.is_some() {
            remaining = &remaining[1..];
            parsed += 1;
        }
        let mut chunks = Vec::new();
        while !remaining.is_empty() {
            if remaining[0].trim().is_empty() {
                parsed += 1;
                remaining = &remaining[1..];
                continue;
            }
            if remaining[0].starts_with('*') {
                break;
            }
            let (chunk, n) =
                parse_update_file_chunk(remaining, line_number + parsed, chunks.is_empty())?;
            chunks.push(chunk);
            parsed += n;
            remaining = &remaining[n..];
        }
        if chunks.is_empty() {
            return Err(invalid_hunk(
                line_number,
                format!("Update file hunk for path '{path}' is empty"),
            ));
        }
        return Ok((
            Hunk::Update {
                path: path.to_owned(),
                move_path,
                chunks,
            },
            parsed,
        ));
    }
    Err(invalid_hunk(
        line_number,
        format!(
            "'{first_line}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
        ),
    ))
}

fn parse_update_file_chunk(
    lines: &[&str],
    line_number: usize,
    allow_missing_context: bool,
) -> Result<(UpdateFileChunk, usize), String> {
    if lines.is_empty() {
        return Err(invalid_hunk(
            line_number,
            "Update hunk does not contain any lines".to_owned(),
        ));
    }
    let (change_context, start_index) = if lines[0] == EMPTY_CHANGE_CONTEXT_MARKER {
        (None, 1)
    } else if let Some(ctx) = lines[0].strip_prefix(CHANGE_CONTEXT_MARKER) {
        (Some(ctx.to_owned()), 1)
    } else {
        if !allow_missing_context {
            return Err(invalid_hunk(
                line_number,
                format!(
                    "Expected update hunk to start with a @@ context marker, got: '{}'",
                    lines[0]
                ),
            ));
        }
        (None, 0)
    };
    if start_index >= lines.len() {
        return Err(invalid_hunk(
            line_number + 1,
            "Update hunk does not contain any lines".to_owned(),
        ));
    }
    let mut chunk = UpdateFileChunk {
        change_context,
        ..Default::default()
    };
    let mut parsed = 0;
    for line in &lines[start_index..] {
        if *line == EOF_MARKER {
            if parsed == 0 {
                return Err(invalid_hunk(
                    line_number + 1,
                    "Update hunk does not contain any lines".to_owned(),
                ));
            }
            chunk.is_end_of_file = true;
            parsed += 1;
            break;
        }
        match line.chars().next() {
            None => {
                // A bare empty line stands for an empty context line.
                chunk.old_lines.push(String::new());
                chunk.new_lines.push(String::new());
            }
            Some(' ') => {
                chunk.old_lines.push(line[1..].to_owned());
                chunk.new_lines.push(line[1..].to_owned());
            }
            Some('+') => chunk.new_lines.push(line[1..].to_owned()),
            Some('-') => chunk.old_lines.push(line[1..].to_owned()),
            _ => {
                if parsed == 0 {
                    return Err(invalid_hunk(
                        line_number + 1,
                        format!(
                            "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                        ),
                    ));
                }
                // Start of the next hunk.
                break;
            }
        }
        parsed += 1;
    }
    Ok((chunk, parsed + start_index))
}

// -- verification: locate every hunk, derive every new content ----------

pub(crate) struct Verified {
    pub(crate) ops: Vec<FileOp>,
    /// Paths as written in the patch, for the summary.
    pub(crate) added: Vec<String>,
    pub(crate) modified: Vec<String>,
    pub(crate) deleted: Vec<String>,
}

pub(crate) fn verify(ctx: &Ctx, hunks: &[Hunk]) -> Result<Verified, String> {
    let mut seen: Vec<String> = Vec::new();
    let mut v = Verified {
        ops: Vec::new(),
        added: Vec::new(),
        modified: Vec::new(),
        deleted: Vec::new(),
    };
    for hunk in hunks {
        let written = hunk.path();
        let full = ctx.resolve(written);
        // Every path the hunk writes or removes joins the collision check —
        // move destinations included, so two operations cannot silently
        // overwrite one another, and a move onto its own source is refused
        // rather than deleting what it just wrote.
        for target in hunk.touched(ctx) {
            if seen.contains(&target) {
                return Err(format!(
                    "invalid patch: multiple operations target {target}"
                ));
            }
            seen.push(target);
        }
        match hunk {
            Hunk::Add { contents, .. } => {
                v.ops.push(FileOp::Write {
                    path: full,
                    content: contents.clone(),
                });
                v.added.push(written.to_owned());
            }
            Hunk::Delete { .. } => {
                std::fs::read_to_string(&full)
                    .map_err(|e| format!("Failed to read {full}: {e}"))?;
                v.ops.push(FileOp::Delete { path: full });
                v.deleted.push(written.to_owned());
            }
            Hunk::Update {
                move_path, chunks, ..
            } => {
                let original = std::fs::read_to_string(&full)
                    .map_err(|e| format!("Failed to read file to update {full}: {e}"))?;
                let content = derive_new_contents(&original, &full, chunks)?;
                if let Some(dest) = move_path {
                    let to = ctx.resolve(dest);
                    v.ops.push(FileOp::Move {
                        from: full,
                        to,
                        content,
                    });
                    v.modified.push(dest.clone());
                } else {
                    v.ops.push(FileOp::Write {
                        path: full,
                        content,
                    });
                    v.modified.push(written.to_owned());
                }
            }
        }
    }
    Ok(v)
}

/// `(start_index, old_len, new_lines)`.
type Replacement = (usize, usize, Vec<String>);

/// Codex's `NormalizeToLf` update mode: split on `\n`, drop the trailing
/// empty element a final newline produces, apply, re-join, and guarantee
/// a final newline.
pub(crate) fn derive_new_contents(
    original: &str,
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<String, String> {
    let mut lines: Vec<String> = original.split('\n').map(String::from).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let replacements = compute_replacements(&lines, path, chunks)?;
    let mut new_lines = apply_replacements(lines, &replacements);
    if !new_lines.last().is_some_and(String::is_empty) {
        new_lines.push(String::new());
    }
    Ok(new_lines.join("\n"))
}

fn compute_replacements(
    original_lines: &[String],
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<Vec<Replacement>, String> {
    let mut replacements: Vec<Replacement> = Vec::new();
    let mut line_index: usize = 0;

    for chunk in chunks {
        if let Some(ctx) = &chunk.change_context {
            match seek_sequence(original_lines, std::slice::from_ref(ctx), line_index, false) {
                Some(idx) => line_index = idx + 1,
                None => return Err(format!("Failed to find context '{ctx}' in {path}")),
            }
        }

        if chunk.old_lines.is_empty() {
            // Pure insertion: goes after the last real line.
            let insertion_idx = if original_lines.last().is_some_and(String::is_empty) {
                original_lines.len() - 1
            } else {
                original_lines.len()
            };
            replacements.push((insertion_idx, 0, chunk.new_lines.clone()));
            continue;
        }

        let mut pattern: &[String] = &chunk.old_lines;
        let mut new_slice: &[String] = &chunk.new_lines;
        let mut found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
        if found.is_none() && pattern.len() > 1 && pattern.last().is_some_and(String::is_empty) {
            // A trailing empty old line often stands for the file's final
            // newline, which the line split does not carry; retry without
            // it.
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }
            found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
        }

        match found {
            Some(start) => {
                replacements.push((start, pattern.len(), new_slice.to_vec()));
                line_index = start + pattern.len();
            }
            None => {
                return Err(format!(
                    "Failed to find expected lines in {}:\n{}",
                    path,
                    chunk.old_lines.join("\n")
                ))
            }
        }
    }

    replacements.sort_by_key(|(idx, _, _)| *idx);
    Ok(replacements)
}

fn apply_replacements(mut lines: Vec<String>, replacements: &[Replacement]) -> Vec<String> {
    for (start, old_len, new_segment) in replacements.iter().rev() {
        for _ in 0..*old_len {
            if *start < lines.len() {
                lines.remove(*start);
            }
        }
        for (offset, l) in new_segment.iter().enumerate() {
            lines.insert(start + offset, l.clone());
        }
    }
    lines
}

/// Find `pattern` in `lines` at or after `start`, with decreasing
/// strictness: exact, then trailing-whitespace-insensitive, then trimmed,
/// then with common Unicode punctuation folded to ASCII. With `eof`, the
/// only candidate is the end-of-file position.
pub(crate) fn seek_sequence(
    lines: &[String],
    pattern: &[String],
    start: usize,
    eof: bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let search_start = if eof {
        lines.len() - pattern.len()
    } else {
        start
    };
    let last = lines.len() - pattern.len();
    let pass = |eq: &dyn Fn(&str, &str) -> bool| -> Option<usize> {
        (search_start..=last).find(|&i| {
            pattern
                .iter()
                .enumerate()
                .all(|(p, pat)| eq(&lines[i + p], pat))
        })
    };
    pass(&|a, b| a == b)
        .or_else(|| pass(&|a, b| a.trim_end() == b.trim_end()))
        .or_else(|| pass(&|a, b| a.trim() == b.trim()))
        .or_else(|| pass(&|a, b| normalise(a) == normalise(b)))
}

fn normalise(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
            | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
            | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

bindings::export!(Component with_types_in bindings);

#[cfg(test)]
mod tests;
