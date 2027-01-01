//! I/O helpers shared by file and process-output code.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, BufRead, Write as _};
use std::path::Path;

use anyhow::Context as _;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::sync::CancellationToken;

/// The byte of a file that [`try_lock_advisory`] locks on Windows.
///
/// Every version must lock the same byte, or two of them could hold one file.
#[cfg(windows)]
const FAR_LOCK_OFFSET: u64 = u64::MAX - 1;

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

/// Try to take an exclusive advisory lock on `file`, without waiting.
///
/// Only other callers of this function are kept out: the file stays readable
/// and writable through any handle. The lock ends when `file` is closed. On
/// Windows, `file` must be open for reading or for non-append writing.
///
/// # Errors
///
/// [`TryLockError::WouldBlock`] when another handle, in this or another
/// process, holds the lock; [`TryLockError::Error`] when the file cannot be
/// locked.
pub fn try_lock_advisory(file: &File) -> Result<(), TryLockError> {
    #[cfg(not(windows))]
    return file.try_lock();
    #[cfg(windows)]
    return try_lock_far_byte(file);
}

/// Lock the one byte at [`FAR_LOCK_OFFSET`].
#[cfg(windows)]
fn try_lock_far_byte(file: &File) -> Result<(), TryLockError> {
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // Windows refuses other handles any read or write of a locked range, so
    // `File::try_lock`, which locks the whole file, would hide the contents.
    // Windows allows a lock past the end of the file, where no data is.
    let mut overlapped = OVERLAPPED::default();
    overlapped.Anonymous.Anonymous.Offset = FAR_LOCK_OFFSET as u32;
    overlapped.Anonymous.Anonymous.OffsetHigh = (FAR_LOCK_OFFSET >> 32) as u32;
    // SAFETY: the handle is open while `file` is borrowed, and `overlapped`
    // outlives the call, which does not wait.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Err(TryLockError::WouldBlock)
    } else {
        Err(TryLockError::Error(error))
    }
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
/// EOF. The line is appended to `line` by [`BufRead::read_line`].
///
/// # Errors
///
/// When reading fails or the line exceeds `max_bytes`.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    line: &mut String,
    max_bytes: usize,
) -> Result<usize, String> {
    let mut total = 0usize;
    loop {
        let read = reader
            .read_line(line)
            .map_err(|e| format!("read failed: {e}"))?;
        if read == 0 {
            return Ok(total);
        }
        total += read;
        if total > max_bytes {
            return Err(format!("response line exceeds {max_bytes} bytes"));
        }
        if line.ends_with('\n') {
            return Ok(total);
        }
    }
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

    #[test]
    fn an_advisory_lock_keeps_out_lockers_but_not_readers_or_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let open = || {
            OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&path)
                .unwrap()
        };
        let mut held = open();
        try_lock_advisory(&held).unwrap();
        let mut other = open();
        assert!(matches!(
            try_lock_advisory(&other),
            Err(TryLockError::WouldBlock)
        ));

        held.write_all(b"one\n").unwrap();
        other.write_all(b"two\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one\ntwo\n");
        let copy = dir.path().join("copy");
        std::fs::copy(&path, &copy).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"one\ntwo\n");

        drop(held);
        try_lock_advisory(&other).unwrap();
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
        let mut reader = std::io::Cursor::new(b"abc\n");
        assert_eq!(read_bounded_line(&mut reader, &mut line, 4).unwrap(), 4);
        assert_eq!(line, "abc\n");

        let mut line = String::new();
        let mut reader = std::io::Cursor::new(b"abcdef");
        let error = read_bounded_line(&mut reader, &mut line, 3).unwrap_err();
        assert!(error.contains("exceeds 3 bytes"), "{error}");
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
