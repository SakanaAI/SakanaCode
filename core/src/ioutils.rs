//! I/O helpers shared by file and process-output code.

use std::fs::OpenOptions;
use std::io::{self, BufRead, Read as _, Write as _};
use std::path::Path;

use anyhow::Context as _;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::sync::CancellationToken;

/// Atomically replace the file at `path` with `contents`.
///
/// Missing parent directories are created. The new contents go to a temporary
/// sibling and are renamed over `path`, so a reader sees either the old file
/// or the new one, never a partial write. The file and its containing directory
/// are synchronized before returning where directory synchronization is
/// supported.
///
/// # Errors
///
/// When the parent directory cannot be created, the temporary file cannot be
/// written or synchronized, the rename fails, or the containing directory
/// cannot be synchronized. If directory synchronization fails, the new file
/// may already have replaced the old one.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomic_with(path, contents, false)
}

/// Atomically replace `path` with a file only its owner can read on Unix.
///
/// This is [`write_atomic`] with mode `0600` for the replacement. The
/// destination's old permissions are not preserved; a new file replaces it.
///
/// # Errors
///
/// The same cases as [`write_atomic`].
pub fn write_atomic_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomic_with(path, contents, true)
}

fn write_atomic_with(path: &Path, contents: &[u8], private: bool) -> io::Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path names no file"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    // A random nonce keeps concurrent writers apart. `create_new` then refuses
    // a name another process planted instead of writing through it.
    let nonce: u64 = rand::random();
    let temporary =
        path.with_file_name(format!(".{}.{nonce:016x}.tmp", file_name.to_string_lossy()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        // Windows cannot rename a file that is still open.
        drop(file);
        std::fs::rename(&temporary, path)?;
        crate::pathutils::flush_dir(parent)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Process output captured up to a byte cap.
pub struct CappedCapture {
    kept: Vec<u8>,
    total: u64,
}

impl CappedCapture {
    /// Render the captured text with a truncation note.
    ///
    /// `name` labels the stream in the note, such as `stdout` or `stderr`.
    pub fn render(&self, name: &str) -> String {
        let text = String::from_utf8_lossy(&self.kept);
        let dropped = self.total - self.kept.len() as u64;
        if dropped == 0 {
            text.into_owned()
        } else {
            format!(
                "{text}\n[{name} capture capped: kept first {} of {} bytes, {dropped} bytes dropped]\n",
                self.kept.len(),
                self.total,
            )
        }
    }
}

/// Receives a process's output as it is read, before the cap. Each stream
/// hands over whole characters only, so two streams can share one sink.
pub type OutputSink<'a> = &'a (dyn Fn(&str) + Send + Sync);

/// Read `stream` to EOF, keeping at most `cap` bytes and showing `sink` all
/// of it.
///
/// The whole stream is consumed so a child cannot block on a full pipe; bytes
/// beyond `cap` are counted but not retained.
///
/// # Errors
///
/// When reading the stream fails.
pub async fn read_capped<R>(
    stream: Option<R>,
    cap: usize,
    sink: OutputSink<'_>,
) -> io::Result<CappedCapture>
where
    R: AsyncRead + Unpin,
{
    let mut capture = CappedCapture {
        kept: Vec::new(),
        total: 0,
    };
    let Some(mut stream) = stream else {
        return Ok(capture);
    };
    let mut chunk = vec![0u8; 8192];
    // The bytes of a character whose end has not been read yet.
    let mut held = Vec::new();
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        held.extend_from_slice(&chunk[..n]);
        let whole = held.len() - unfinished_tail(&held);
        sink(&String::from_utf8_lossy(&held[..whole]));
        held.drain(..whole);
        capture.total += n as u64;
        let room = cap.saturating_sub(capture.kept.len());
        if room > 0 {
            capture.kept.extend_from_slice(&chunk[..n.min(room)]);
        }
    }
    if !held.is_empty() {
        sink(&String::from_utf8_lossy(&held));
    }
    Ok(capture)
}

/// How many bytes at the end of `bytes` start a character and do not finish it.
fn unfinished_tail(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let needs = match bytes[bytes.len() - back] {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            // A continuation byte: its lead is further back.
            0x80..=0xBF => continue,
            _ => return 0,
        };
        return if needs > back { back } else { 0 };
    }
    0
}

/// Read one line, failing if it exceeds `max_bytes`.
///
/// Returns the number of bytes read, including the delimiter. Returns `0` at
/// EOF. At most `max_bytes + 1` bytes of the line are retained, so an overlong
/// line is rejected without buffering the whole of it. When that prefix does
/// not already end the line, the rest is discarded through the next newline
/// or EOF so the reader stays aligned, still without retaining those bytes.
/// The line is appended to `line` on success and `line` is left unchanged on
/// error.
///
/// # Errors
///
/// When reading fails, the line is not valid UTF-8, or the line exceeds
/// `max_bytes`.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    line: &mut String,
    max_bytes: usize,
) -> Result<usize, String> {
    let mut bytes = Vec::new();
    // One byte past the limit: an ending exactly at `max_bytes` is accepted,
    // and one more byte proves the line is too long without retaining the rest.
    let read = reader
        .by_ref()
        .take(max_bytes.saturating_add(1) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|e| format!("read failed: {e}"))?;
    if read > max_bytes {
        // A writer blocked on a full pipe cannot finish until the rest of an
        // unfinished line is consumed. A prefix that already ends with `\n`
        // is a complete line; discarding further would drop the next one.
        if !bytes.ends_with(b"\n") {
            reader
                .skip_until(b'\n')
                .map_err(|e| format!("read failed: {e}"))?;
        }
        return Err(format!("response line exceeds {max_bytes} bytes"));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "read failed: stream did not contain valid UTF-8".to_owned())?;
    line.push_str(text);
    Ok(read)
}

/// Collect both process outputs and the exit code under a deadline.
///
/// Reading continues to EOF for each stream. `cap` bounds each retained
/// capture; `None` keeps every byte. `sink` is shown both streams as they
/// arrive. On cancellation or timeout, the caller must drop the process to
/// stop it.
///
/// # Errors
///
/// When reading or waiting fails, the command is cancelled, or the timeout
/// expires.
#[allow(unused, reason = "currently only the Windows build uses it")]
pub async fn collect_process_outputs<O, E, W>(
    stdout: Option<O>,
    stderr: Option<E>,
    cap: Option<usize>,
    wait: W,
    cancel: &CancellationToken,
    timeout: std::time::Duration,
    sink: OutputSink<'_>,
) -> anyhow::Result<(CappedCapture, CappedCapture, i32)>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
    W: std::future::Future<Output = std::io::Result<i32>>,
{
    let cap = cap.unwrap_or(usize::MAX);
    let run = async {
        let stdout = read_capped(stdout, cap, sink);
        let stderr = read_capped(stderr, cap, sink);
        let (stdout, stderr, code) = tokio::join!(stdout, stderr, wait);
        anyhow::Ok((
            stdout.context("read stdout")?,
            stderr.context("read stderr")?,
            code.context("wait for process")?,
        ))
    };
    tokio::select! {
        _ = cancel.cancelled() => anyhow::bail!("cancelled"),
        res = tokio::time::timeout(timeout, run) => match res {
            Ok(r) => r,
            Err(_) => anyhow::bail!("command timed out after {}s", timeout.as_secs()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_creates_parents_and_replaces_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("file.json");
        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "the temporary file is gone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_private_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        write_atomic_private(&path, b"secret").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn read_capped_keeps_the_prefix_and_counts_dropped_bytes() {
        let capture = read_capped(Some(&b"abcdef"[..]), 3, &|_| {}).await.unwrap();

        assert_eq!(
            capture.render("stdout"),
            "abc\n[stdout capture capped: kept first 3 of 6 bytes, 3 bytes dropped]\n"
        );
    }

    /// A character split across two reads reaches the sink whole, and an
    /// invalid byte before it does not cost it.
    #[tokio::test]
    async fn read_capped_shows_the_sink_whole_characters() {
        let (mut tx, rx) = tokio::io::duplex(8);
        let seen = std::sync::Mutex::new(String::new());
        let sink = |text: &str| seen.lock().unwrap().push_str(text);
        let write = async {
            use tokio::io::AsyncWriteExt as _;
            let bytes = b"a\xff\xe6\x97\xa5";
            tx.write_all(&bytes[..3]).await.unwrap();
            tx.flush().await.unwrap();
            tokio::task::yield_now().await;
            tx.write_all(&bytes[3..]).await.unwrap();
            drop(tx);
        };
        let (capture, ()) = tokio::join!(read_capped(Some(rx), 1024, &sink), write);
        assert_eq!(capture.unwrap().total, 5);
        assert_eq!(seen.into_inner().unwrap(), "a\u{fffd}日");
    }

    #[test]
    fn read_bounded_line_enforces_the_limit() {
        let mut line = String::new();
        let mut reader = std::io::Cursor::new(b"abc\nrest");
        assert_eq!(read_bounded_line(&mut reader, &mut line, 4).unwrap(), 4);
        assert_eq!(line, "abc\n");
        assert_eq!(
            reader.position(),
            4,
            "a complete line stops at its delimiter"
        );

        let mut line = String::from("kept");
        let mut reader = std::io::Cursor::new(b"abcdef");
        let error = read_bounded_line(&mut reader, &mut line, 3).unwrap_err();
        assert!(error.contains("exceeds 3 bytes"), "{error}");
        assert_eq!(line, "kept", "the line is left unchanged on error");
        assert_eq!(
            reader.position(),
            6,
            "an unfinished overlong line is discarded through EOF"
        );
    }

    /// An overlong line is rejected without retaining more than one byte past
    /// the limit. The rest is discarded so a later read starts at EOF.
    #[test]
    fn read_bounded_line_stops_reading_at_the_limit() {
        let mut line = String::new();
        let mut reader = std::io::Cursor::new(vec![b'a'; 1024 * 1024]);
        let error = read_bounded_line(&mut reader, &mut line, 16).unwrap_err();
        assert!(error.contains("exceeds 16 bytes"), "{error}");
        assert!(line.is_empty());
        assert_eq!(
            reader.position(),
            1024 * 1024,
            "discards the rest of the unfinished line without storing it"
        );
    }

    #[test]
    fn read_bounded_line_accepts_a_line_ending_at_the_limit() {
        let mut line = String::new();
        let mut reader = std::io::Cursor::new(b"abcd");
        assert_eq!(read_bounded_line(&mut reader, &mut line, 4).unwrap(), 4);
        assert_eq!(line, "abcd");

        let mut line = String::from("kept");
        let mut reader = std::io::Cursor::new(b"abcde\nnext\n");
        let error = read_bounded_line(&mut reader, &mut line, 4).unwrap_err();
        assert!(error.contains("exceeds 4 bytes"), "{error}");
        assert_eq!(line, "kept");
        let mut next = String::new();
        assert_eq!(read_bounded_line(&mut reader, &mut next, 16).unwrap(), 5);
        assert_eq!(next, "next\n");
    }

    #[test]
    fn read_bounded_line_handles_utf8_across_refills_and_rejects_invalid_bytes() {
        let mut line = String::new();
        let mut reader =
            std::io::BufReader::with_capacity(1, std::io::Cursor::new("日本\n".as_bytes()));
        assert_eq!(read_bounded_line(&mut reader, &mut line, 7).unwrap(), 7);
        assert_eq!(line, "日本\n");

        let mut line = String::from("kept");
        let mut reader = std::io::Cursor::new(b"a\xff\nnext\n");
        let error = read_bounded_line(&mut reader, &mut line, 16).unwrap_err();
        assert!(error.contains("valid UTF-8"), "{error}");
        assert_eq!(line, "kept", "the line is left unchanged on error");
        let mut next = String::new();
        assert_eq!(read_bounded_line(&mut reader, &mut next, 16).unwrap(), 5);
        assert_eq!(
            next, "next\n",
            "a complete invalid line leaves the next one"
        );
    }

    /// The newline sitting one byte past the limit still ends the line, so the
    /// following line stays available.
    #[test]
    fn read_bounded_line_keeps_the_next_line_when_the_limit_is_the_newline() {
        let mut line = String::from("kept");
        let mut reader = std::io::Cursor::new(b"abcd\nnext\n");
        let error = read_bounded_line(&mut reader, &mut line, 4).unwrap_err();
        assert!(error.contains("exceeds 4 bytes"), "{error}");
        assert_eq!(line, "kept");
        let mut next = String::new();
        assert_eq!(read_bounded_line(&mut reader, &mut next, 16).unwrap(), 5);
        assert_eq!(next, "next\n");
    }

    /// An unfinished overlong line is discarded through its newline so the
    /// following line can be read.
    #[test]
    fn read_bounded_line_discards_the_rest_of_an_unfinished_overlong_line() {
        let mut line = String::from("kept");
        let mut reader = std::io::Cursor::new(b"abcdef\nnext\n");
        let error = read_bounded_line(&mut reader, &mut line, 4).unwrap_err();
        assert!(error.contains("exceeds 4 bytes"), "{error}");
        assert_eq!(line, "kept");
        let mut next = String::new();
        assert_eq!(read_bounded_line(&mut reader, &mut next, 16).unwrap(), 5);
        assert_eq!(next, "next\n");
    }

    #[test]
    fn read_bounded_line_rejects_invalid_utf8_without_a_trailing_newline() {
        let mut line = String::from("kept");
        let mut reader = std::io::Cursor::new(b"a\xff");
        let error = read_bounded_line(&mut reader, &mut line, 16).unwrap_err();
        assert!(error.contains("valid UTF-8"), "{error}");
        assert_eq!(line, "kept");
        assert_eq!(reader.position(), 2);
        let mut next = String::new();
        assert_eq!(read_bounded_line(&mut reader, &mut next, 16).unwrap(), 0);
    }

    #[test]
    fn read_bounded_line_discards_an_overlong_invalid_utf8_line() {
        let mut line = String::from("kept");
        let mut reader = std::io::Cursor::new(b"ab\xffcdef\nnext\n");
        let error = read_bounded_line(&mut reader, &mut line, 4).unwrap_err();
        assert!(error.contains("exceeds 4 bytes"), "{error}");
        assert_eq!(line, "kept");
        let mut next = String::new();
        assert_eq!(read_bounded_line(&mut reader, &mut next, 16).unwrap(), 5);
        assert_eq!(next, "next\n");
    }

    #[tokio::test]
    async fn collect_process_outputs_returns_both_captures_and_the_code() {
        let wait = async { Ok::<i32, std::io::Error>(7) };
        let cancel = CancellationToken::new();

        let (stdout, stderr, code) = collect_process_outputs(
            Some(&b"out"[..]),
            Some(&b"err"[..]),
            None,
            wait,
            &cancel,
            std::time::Duration::from_secs(1),
            &|_| {},
        )
        .await
        .unwrap();

        assert_eq!(stdout.render("stdout"), "out");
        assert_eq!(stderr.render("stderr"), "err");
        assert_eq!(code, 7);
    }

    #[tokio::test]
    async fn collect_process_outputs_applies_the_cap() {
        let wait = async { Ok::<i32, std::io::Error>(0) };
        let cancel = CancellationToken::new();

        let (stdout, stderr, _) = collect_process_outputs(
            Some(&b"out"[..]),
            Some(&b"err"[..]),
            Some(2),
            wait,
            &cancel,
            std::time::Duration::from_secs(1),
            &|_| {},
        )
        .await
        .unwrap();

        assert_eq!(
            stdout.render("stdout"),
            "ou\n[stdout capture capped: kept first 2 of 3 bytes, 1 bytes dropped]\n"
        );
        assert_eq!(
            stderr.render("stderr"),
            "er\n[stderr capture capped: kept first 2 of 3 bytes, 1 bytes dropped]\n"
        );
    }
}
