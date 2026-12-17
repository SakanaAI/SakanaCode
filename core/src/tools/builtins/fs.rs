//! `@std/fs` — read text/images and write files, confined by the session [`Policy`].
//!
//! [`Policy`]: crate::policy::Policy

use std::sync::Arc;

use anyhow::Context;
use base64::Engine as _;
use path_clean::PathClean;
use tokio::io::AsyncReadExt;

use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::constants::tool::fs::{READ_FILE_DEFAULT_LINES, READ_FILE_MAX_LINE_BYTES};
use crate::constants::tool::image::MAX_DECODED_BYTES as MAX_DECODED_IMAGE_BYTES;
use crate::constants::tool::CAPTURE_MAX_BYTES;
use crate::tools::macros::define_tool;
use crate::tools::media;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolImpl, ToolOutput};
use crate::tools::ToolCapability;

pub(super) struct FsModule;

impl BuiltinModule for FsModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/fs",
            "Files",
            "Read and write files in the workspace, subject to the session policy.",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![
            (
                read_file_spec(),
                ToolImpl::from_async_fn(read_file),
                vec![ToolCapability::FsRead],
            ),
            (
                read_image_spec(),
                ToolImpl::from_async_fn(read_image),
                vec![ToolCapability::FsRead],
            ),
            (
                write_file_spec(),
                ToolImpl::from_async_fn(write_file),
                vec![ToolCapability::FsWrite],
            ),
        ]
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum ImageDetail {
    High,
    Original,
}

define_tool!(
    name = "read_image",
    description = "Read a local PNG, JPEG, or WebP image for visual inspection. Large images may be resized. File and image limits apply at either detail level.",
    args = {
        path: String => ( type = "string", description = "Absolute path, or path relative to the current working directory, of the image." ),
        detail: Option<ImageDetail> => ( type = "string", description = "Use 'high' (default) for inspection, or 'original' to send the original image without client resizing." ),
    },
    required = ["path"],
    spec_fn = read_image_spec,
    async fn read_image(args, cwd, policy, cancel) {
        let full = cwd.join(&args.path).clean();
        let file = tokio::fs::File::from_std(policy.open_confined_read(&full)?);
        let max_bytes = MAX_DECODED_IMAGE_BYTES;
        let mut bytes = Vec::new();
        file.take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .with_context(|| format!("read {}", full.display()))?;
        anyhow::ensure!(bytes.len() <= max_bytes, "image file exceeds {max_bytes} bytes");
        let format = image::guess_format(&bytes)
            .with_context(|| format!("identify image {}", full.display()))?;
        let mut output = format!("Image: {}", full.display());
        if !matches!(args.detail, Some(ImageDetail::Original)) {
            (bytes, output) = media::prepare(bytes, format, output, &cancel).await?;
        }
        let mime = format.to_mime_type();
        let data_url = format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        Ok(ToolOutput::text(output).with_images([data_url]))
    }
);

define_tool!(
    name = "read_file",
    description = "Read a file's contents as UTF-8 text. Returns up to 2000 lines per call (individual lines over 2000 bytes are cut in place; inspect very long lines with bash, e.g. cut/sed/jq); page through large files with offset/limit. An oversized result is middle-truncated, so read a large file in smaller pages. Read a file before editing or overwriting it.",
    args = {
        path: String => ( type = "string", description = "Path to the file." ),
        offset: Option<u64> => (
            type = "integer",
            description = "1-based line number to start reading at (default 1). A partial read reports its line window and the offset to continue from."
        ),
        limit: Option<u64> => (
            type = "integer",
            description = "Maximum number of lines to return (default 2000). Combine with offset to page through a large file."
        ),
    },
    required = ["path"],
    spec_fn = read_file_spec,
    async fn read_file(args, cwd, policy, _cancel) {
        let full = cwd.join(&args.path).clean();
        let file = tokio::fs::File::from_std(policy.open_confined_read(&full)?);
        let start = args.offset.unwrap_or(1).max(1);
        let limit = args.limit.unwrap_or(READ_FILE_DEFAULT_LINES).max(1);
        let window = read_line_window(file, start, limit)
            .await
            .with_context(|| format!("read {}", full.display()))?;

        if window.lines_emitted == 0 {
            // An empty file read from the top is old-behavior bare content;
            // an offset past EOF reports the file's real length instead.
            if start == 1 {
                return Ok(ToolOutput::text(String::new()));
            }
            return Ok(ToolOutput::text(format!(
                "[read_file: offset {start} is past end of file ({} lines)]",
                window.lines_seen
            )));
        }
        if start == 1 && !window.more && !window.any_truncated {
            return Ok(ToolOutput::text(window.content));
        }
        let last = start + window.lines_emitted - 1;
        let next = if window.more {
            format!("continue with offset {}", last + 1)
        } else {
            "end of file".to_owned()
        };
        Ok(ToolOutput::text(format!(
            "[read_file: lines {start}-{last}; {next}]\n{}",
            window.content
        )))
    }
);

/// A line window read from a stream by [`read_line_window`].
struct LineWindow {
    content: String,
    lines_emitted: u64,
    /// Lines encountered from the start of the stream, skipped or emitted.
    lines_seen: u64,
    /// Content remains beyond the window.
    more: bool,
    /// Some emitted line was cut by the per-line or total byte cap.
    any_truncated: bool,
}

/// Read lines `start_line..start_line + max_lines` (1-based, inclusive) from
/// a stream.
///
/// The stream is consumed sequentially — no seeking, no reliance on metadata
/// size — so EOF is wherever the reader actually ends, which also covers
/// pseudo-files whose stat length is 0 or meaningless. Every consumed byte is
/// UTF-8 validated (across chunk boundaries); an invalid file errors rather
/// than being silently patched around. Retention is bounded: skipped lines are
/// never buffered, an emitted line is cut at [`READ_FILE_MAX_LINE_BYTES`]
/// (completing the char spanning the cut), and the window as a whole closes
/// early once [`CAPTURE_MAX_BYTES`] are retained. Cuts are marked in-band with
/// the line's true byte length.
async fn read_line_window<R>(
    mut reader: R,
    start_line: u64,
    max_lines: u64,
) -> anyhow::Result<LineWindow>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut out: Vec<u8> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 8192];
    let mut end_line = start_line.saturating_add(max_lines - 1);
    let mut line_no: u64 = 1;
    let mut counted_current = false;
    let mut lines_seen: u64 = 0;
    let mut lines_emitted: u64 = 0;
    let mut line_bytes: usize = 0;
    let mut line_kept: usize = 0;
    let mut line_open = true;
    let mut any_truncated = false;
    let mut window_done = false;
    let mut more = false;

    let truncation_marker =
        |line_bytes: usize| format!("…[line truncated; {line_bytes} bytes total]");

    'read: loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            anyhow::ensure!(
                pending.is_empty(),
                "not valid UTF-8: file ends mid-character"
            );
            break;
        }
        validate_utf8_chunk(&mut pending, &chunk[..n])?;
        for &b in &chunk[..n] {
            if window_done {
                more = true;
                break 'read;
            }
            let in_window = line_no >= start_line;
            if !counted_current {
                counted_current = true;
                lines_seen += 1;
                if in_window {
                    lines_emitted += 1;
                }
            }
            if b == b'\n' {
                if in_window {
                    if line_kept < line_bytes {
                        any_truncated = true;
                        out.extend_from_slice(truncation_marker(line_bytes).as_bytes());
                    }
                    out.push(b'\n');
                    // Budget check on the newline path too: without it a
                    // newline-only file grows `out` past the cap, since the
                    // per-byte check below never sees a newline.
                    if line_no >= end_line || out.len() >= CAPTURE_MAX_BYTES {
                        window_done = true;
                    }
                }
                line_no += 1;
                counted_current = false;
                line_bytes = 0;
                line_kept = 0;
                line_open = true;
                continue;
            }
            if !in_window {
                continue;
            }
            line_bytes += 1;
            if !line_open {
                continue;
            }
            let over = line_kept >= READ_FILE_MAX_LINE_BYTES || out.len() >= CAPTURE_MAX_BYTES;
            // A continuation byte past the cap still completes the character
            // spanning it, so the cut always lands on a boundary.
            if over && (b & 0xC0) != 0x80 {
                line_open = false;
                if out.len() >= CAPTURE_MAX_BYTES {
                    end_line = line_no;
                }
                continue;
            }
            out.push(b);
            line_kept += 1;
        }
    }
    // A final line cut mid-way that ends at EOF (no newline) still marks
    // its loss.
    if !window_done && counted_current && line_no >= start_line && line_kept < line_bytes {
        any_truncated = true;
        out.extend_from_slice(truncation_marker(line_bytes).as_bytes());
    }
    Ok(LineWindow {
        content: String::from_utf8(out).expect("emitted bytes are validated UTF-8"),
        lines_emitted,
        lines_seen,
        more,
        any_truncated,
    })
}

/// Validate one chunk of a UTF-8 stream, carrying an incomplete trailing
/// character (at most 3 bytes) into the next call via `pending`.
fn validate_utf8_chunk(pending: &mut Vec<u8>, chunk: &[u8]) -> anyhow::Result<()> {
    let mut data = std::mem::take(pending);
    data.extend_from_slice(chunk);
    match std::str::from_utf8(&data) {
        Ok(_) => Ok(()),
        Err(e) if e.error_len().is_none() => {
            *pending = data[e.valid_up_to()..].to_vec();
            Ok(())
        }
        Err(e) => anyhow::bail!("not valid UTF-8: {e}"),
    }
}

define_tool!(
    name = "write_file",
    description = "Write text to a file, creating or overwriting it. Use it for a new file or a complete rewrite, not to change part of an existing file.",
    args = {
        path: String => ( type = "string", description = "Path to the file."),
        content: String => ( type = "string", description = "Full file contents to write."),
    },
    required = ["path", "content"],
    spec_fn = write_file_spec,
    async fn write_file(args, cwd, policy, _cancel) {
        let full = cwd.join(&args.path).clean();
        let bytes = args.content.len();
        let policy = policy.clone();
        tokio::task::spawn_blocking(move || policy.confined_write(&full, args.content.as_bytes()))
            .await
            .context("join atomic write")??;
        Ok(ToolOutput::text(format!(
            "wrote {bytes} bytes to {}",
            args.path
        )))
    }
);

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::testing::{cwd, nocancel, nopolicy, tool_args};
    use super::*;

    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::policy::Policy;

    #[tokio::test]
    async fn read_image_defaults_to_high_and_allows_original_detail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot");
        let read = |args: &str| {
            read_image(tool_args(
                args,
                dir.path(),
                &Policy::read_only([dir.path().to_owned()]),
                &nocancel(),
                AgentState::test_default(LlmClient::new_null()),
            ))
        };
        let source = image::RgbImage::from_fn(4096, 64, |x, y| {
            image::Rgb([x as u8, y as u8, (x ^ y) as u8])
        });
        for format in [
            image::ImageFormat::Png,
            image::ImageFormat::Jpeg,
            image::ImageFormat::WebP,
        ] {
            source.save_with_format(&path, format).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let original = read(r#"{"path":"shot","detail":"original"}"#)
                .await
                .unwrap();
            assert_eq!(
                original.images[0],
                format!(
                    "data:{};base64,{}",
                    format.to_mime_type(),
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                )
            );
            let preview = read(r#"{"path":"shot"}"#).await.unwrap();
            let image = crate::tools::media::validate(&preview.images[0]).unwrap();
            assert_eq!(image.meta.mime, format.to_mime_type());
            assert_eq!(
                (image.meta.width, image.meta.height),
                (2048, 32),
                "{format:?}"
            );
            assert!(preview.images[0].len() < original.images[0].len());
            assert!(preview.output.contains("x * 4096/2048, y * 64/32"));
        }
        let high = read(r#"{"path":"shot","detail":"high"}"#).await.unwrap();
        let default = read(r#"{"path":"shot"}"#).await.unwrap();
        assert_eq!(high.images, default.images);
        assert!(read(r#"{"path":"shot","detail":"low"}"#).await.is_err());
    }

    /// Reject unreadable paths, non-images, and oversized files before returning image data.
    #[tokio::test]
    async fn read_image_rejects_invalid_inputs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("text.png"), "not an image").unwrap();
        let large = std::fs::File::create(dir.path().join("large.png")).unwrap();
        large.set_len(MAX_DECODED_IMAGE_BYTES as u64 + 1).unwrap();
        let policy = Policy::new(
            crate::policy::ReadMode::Workspace,
            crate::policy::WriteMode::Denied,
            [dir.path().to_owned()],
        );
        for (path, expected) in [
            ("../outside.png", "denied"),
            ("missing.png", "open"),
            ("text.png", "identify image"),
            ("large.png", "exceeds"),
        ] {
            let err = read_image(tool_args(
                &serde_json::json!({ "path": path }).to_string(),
                dir.path(),
                &policy,
                &nocancel(),
                AgentState::test_default(LlmClient::new_null()),
            ))
            .await
            .unwrap_err();
            assert!(err.to_string().contains(expected), "{path}: {err:#}");
        }
    }

    /// A workspace symlink is judged by its real target: leaving the allowed roots is denied.
    #[cfg(unix)]
    #[tokio::test]
    async fn read_tools_confine_symlink_targets() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "TOP-SECRET").unwrap();
        std::fs::write(ws.path().join("notes.txt"), "inside").unwrap();
        let link = |target: &Path, name: &str| {
            std::os::unix::fs::symlink(target, ws.path().join(name)).unwrap();
        };
        link(&outside.path().join("secret.txt"), "leak");
        link(outside.path(), "leak-dir");
        link(Path::new("notes.txt"), "alias");
        let policy = Policy::new(
            crate::policy::ReadMode::Workspace,
            crate::policy::WriteMode::Denied,
            [ws.path().to_owned()],
        );
        let args = |path: &str| {
            tool_args(
                &serde_json::json!({ "path": path }).to_string(),
                ws.path(),
                &policy,
                &nocancel(),
                AgentState::test_default(LlmClient::new_null()),
            )
        };

        for path in ["leak", "leak-dir/secret.txt"] {
            let err = read_file(args(path)).await.unwrap_err();
            assert!(err.to_string().contains("denied"), "{path}: {err:#}");
            let err = read_image(args(path)).await.unwrap_err();
            assert!(err.to_string().contains("denied"), "{path}: {err:#}");
        }
        assert_eq!(read_file(args("alias")).await.unwrap().output, "inside");
    }

    async fn read_page(path: &Path, args_tail: &str) -> anyhow::Result<ToolOutput> {
        read_file(tool_args(
            &format!(r#"{{"path":{:?}{args_tail}}}"#, path.to_str().unwrap()),
            &cwd(),
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
    }

    /// A partial read reports its line window and the offset to continue
    /// from; the final page says so instead. Multibyte lines page cleanly
    /// because line boundaries never split a character.
    #[tokio::test]
    async fn read_file_pages_with_offset_and_limit() {
        let path =
            std::env::temp_dir().join(format!("sakanacode_read_page_{}", std::process::id()));
        std::fs::write(&path, "l1\nああ\nl3\nl4\nl5\n").unwrap();

        let mid = read_page(&path, r#","offset":2,"limit":2"#).await.unwrap();
        assert_eq!(
            mid.output,
            "[read_file: lines 2-3; continue with offset 4]\nああ\nl3\n"
        );

        let last = read_page(&path, r#","offset":4,"limit":10"#).await.unwrap();
        assert_eq!(last.output, "[read_file: lines 4-5; end of file]\nl4\nl5\n");

        let past = read_page(&path, r#","offset":10"#).await.unwrap();
        assert_eq!(
            past.output,
            "[read_file: offset 10 is past end of file (5 lines)]"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// A line over the per-line cap is cut in place with its true length; the
    /// page still advances to the following lines.
    #[tokio::test]
    async fn read_file_cuts_long_lines_in_place() {
        let path =
            std::env::temp_dir().join(format!("sakanacode_read_long_{}", std::process::id()));
        std::fs::write(&path, format!("short\n{}\nafter", "x".repeat(5000))).unwrap();

        let out = read_page(&path, "").await.unwrap();
        assert!(out
            .output
            .starts_with("[read_file: lines 1-3; end of file]\nshort\n"));
        assert!(out.output.contains(&format!(
            "{}…[line truncated; 5000 bytes total]\n",
            "x".repeat(READ_FILE_MAX_LINE_BYTES)
        )));
        assert!(out.output.ends_with("\nafter"));

        let _ = std::fs::remove_file(&path);
    }

    /// Newline bytes spend the retention budget too: a newline-only file with
    /// a huge explicit limit must close the window at the cap, not buffer the
    /// whole file.
    #[tokio::test]
    async fn read_file_newline_flood_respects_capture_budget() {
        let path = std::env::temp_dir().join(format!("sakanacode_read_nl_{}", std::process::id()));
        std::fs::write(&path, "\n".repeat(2 * CAPTURE_MAX_BYTES)).unwrap();

        let out = read_page(&path, r#","limit":10000000"#).await.unwrap();
        assert!(out.output.len() <= CAPTURE_MAX_BYTES + 128);
        assert!(out.output.contains("continue with offset"));

        let _ = std::fs::remove_file(&path);
    }

    /// The retention budget closes the window early instead of buffering the
    /// whole file; the header hands the model the offset to continue from.
    #[tokio::test]
    async fn read_file_window_closes_at_capture_budget() {
        let path =
            std::env::temp_dir().join(format!("sakanacode_read_budget_{}", std::process::id()));
        // 2000 lines x 1000 bytes = ~2MB, twice the retention budget.
        let line = format!("{}\n", "y".repeat(999));
        std::fs::write(&path, line.repeat(2000)).unwrap();

        let out = read_page(&path, "").await.unwrap();
        assert!(out.output.starts_with("[read_file: lines 1-"));
        assert!(out.output.contains("continue with offset"));
        assert!(out.output.len() <= CAPTURE_MAX_BYTES + 1024);

        let _ = std::fs::remove_file(&path);
    }

    /// Invalid UTF-8 anywhere in the consumed range errors — line paging
    /// never silently skips or patches around corrupt bytes.
    #[tokio::test]
    async fn read_file_rejects_non_utf8_content() {
        let path = std::env::temp_dir().join(format!("sakanacode_read_bin_{}", std::process::id()));
        std::fs::write(&path, [b'a', b'\n', 0xff, b'\n', b'b']).unwrap();

        let err = read_page(&path, "").await.expect_err("must reject");
        assert!(format!("{err:#}").contains("not valid UTF-8"));
        // Even a window that starts past the corrupt line refuses: the skip
        // region is validated too, not guessed over.
        let err = read_page(&path, r#","offset":3"#)
            .await
            .expect_err("must reject");
        assert!(format!("{err:#}").contains("not valid UTF-8"));

        let _ = std::fs::remove_file(&path);
    }

    /// `read_file` must not trust `metadata().len()`: a procfs file is a
    /// regular file that stats as 0 bytes, and still pages by what reading
    /// actually returns.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn read_file_pages_pseudo_files_with_zero_stat_size() {
        // Present even on a procfs mounted with `subset=pid`.
        let status = Path::new("/proc/self/status");
        assert_eq!(std::fs::metadata(status).unwrap().len(), 0);
        let out = read_page(status, "").await.unwrap();
        assert!(out.output.starts_with("Name:"), "{}", out.output);
    }

    /// A write reports the byte count it sent and lands the bytes on disk.
    #[tokio::test]
    async fn write_file_reports_its_byte_count() {
        let dir = std::env::temp_dir().join(format!("sakanacode_write_{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        let out = write_file(tool_args(
            r#"{"path":"note.txt","content":"hi there"}"#,
            &dir,
            &nopolicy(),
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert_eq!(out.output, "wrote 8 bytes to note.txt");
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).unwrap(),
            "hi there"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `write_file` writes through the policy: a symlinked path is written at
    /// its target and stays a link, and a link out of the workspace is denied.
    #[cfg(unix)]
    #[tokio::test]
    async fn write_file_writes_through_symlinks() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("a.txt"), "old").unwrap();
        symlink("a.txt", ws.join("live")).unwrap();
        symlink(outside.join("new.txt"), ws.join("leak")).unwrap();
        let policy = Policy::workspace_write([ws.clone()]);
        let write = |path: &str| {
            write_file(tool_args(
                &serde_json::json!({ "path": path, "content": "fresh" }).to_string(),
                &ws,
                &policy,
                &nocancel(),
                AgentState::test_default(LlmClient::new_null()),
            ))
        };

        assert_eq!(write("live").await.unwrap().output, "wrote 5 bytes to live");
        assert!(ws.join("live").symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "fresh");

        let err = write("leak").await.unwrap_err();
        assert!(err.to_string().contains("denied"), "{err:#}");
        assert!(!outside.join("new.txt").exists());
    }

    /// Write `content` to `path_arg` then read it back, asserting the byte count.
    async fn write_then_read(cwd: &Path, path_arg: &str, content: &str) -> ToolOutput {
        let policy = nopolicy();
        let cancel = nocancel();
        let w = write_file(tool_args(
            &format!(r#"{{"path":{path_arg:?},"content":{content:?}}}"#),
            cwd,
            &policy,
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert!(w.output.contains(&format!("wrote {} bytes", content.len())));
        read_file(tool_args(
            &format!(r#"{{"path":{path_arg:?}}}"#),
            cwd,
            &policy,
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn read_and_write_file_round_trip() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("sakanacode_test_{}.txt", std::process::id()));
        let path = path.to_str().unwrap();

        let r = write_then_read(&cwd(), path, "hi there").await;
        assert_eq!(r.output, "hi there");

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn relative_paths_resolve_against_cwd() {
        let dir = std::env::temp_dir().join(format!("sakanacode_cwd_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = "note.txt";

        let r = write_then_read(&dir, name, "scoped").await;
        assert_eq!(r.output, "scoped");
        // The relative path landed inside cwd, not the process directory.
        assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "scoped");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn file_tools_confined_to_workspace() {
        let workspace = std::env::temp_dir();
        let policy = Policy::workspace_write([workspace.clone()]);

        // Reading outside the workspace (absolute path) is denied by policy.
        let err = read_file(tool_args(
            r#"{"path":"/etc/hosts"}"#,
            &workspace,
            &policy,
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap_err();
        assert!(err.to_string().contains("denied"), "got: {err}");

        // Writing inside the workspace still works.
        let name = format!("sakanacode_policy_{}.txt", std::process::id());
        let ok = write_file(tool_args(
            &format!(r#"{{"path":{name:?},"content":"hi"}}"#),
            &workspace,
            &policy,
            &nocancel(),
            AgentState::test_default(LlmClient::new_null()),
        ))
        .await
        .unwrap();
        assert!(ok.output.contains("wrote 2 bytes"));
        let _ = std::fs::remove_file(workspace.join(&name));
    }
}
