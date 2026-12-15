//! Bounded, draining capture for subprocess tools. Keep reading after the cap
//! so a chatty child cannot fill its pipe and stall indefinitely.

use tokio::io::{AsyncRead, AsyncReadExt};

/// Bytes kept from the start and from the end of each stream in one window of
/// output: what one yield or poll delivers, or what a stopped command left.
#[cfg(not(windows))]
const HEAD_BYTES: usize = 4096;
#[cfg(not(windows))]
const TAIL_BYTES: usize = 4096;

#[derive(Default)]
pub(super) struct CappedCapture {
    kept: Vec<u8>,
    #[cfg(not(windows))]
    tail: std::collections::VecDeque<u8>,
    #[cfg(not(windows))]
    yielded: bool,
    total: u64,
}

impl CappedCapture {
    fn push(&mut self, bytes: &[u8], cap: usize) {
        self.total += bytes.len() as u64;
        let room = cap.saturating_sub(self.kept.len());
        self.kept.extend_from_slice(&bytes[..bytes.len().min(room)]);

        #[cfg(not(windows))]
        {
            let bytes = &bytes[bytes.len().saturating_sub(TAIL_BYTES)..];
            let excess = (self.tail.len() + bytes.len()).saturating_sub(TAIL_BYTES);
            self.tail.drain(..excess);
            self.tail.extend(bytes);
        }
    }

    /// Take the output since the last window: its head and tail, with the
    /// bytes between them counted. From then on only each window's head and
    /// tail are kept.
    #[cfg(not(windows))]
    pub(super) fn take_window(&mut self, name: &str, finished: bool) -> String {
        let mut head = self.kept[..self.kept.len().min(HEAD_BYTES)].to_vec();
        let unseen = self.total - head.len() as u64;
        let tail_len = (self.tail.len() as u64).min(unseen) as usize;
        let mut tail: Vec<u8> = self
            .tail
            .range(self.tail.len() - tail_len..)
            .copied()
            .collect();
        let gap = unseen > tail_len as u64;
        if gap {
            // Cut only whole code points where bytes are left out.
            head.truncate(complete_len(&head));
            let cut = tail.iter().take(3).take_while(|&&b| b & 0xc0 == 0x80);
            tail.drain(..cut.count());
        } else {
            head.append(&mut tail);
        }
        // A read can split a UTF-8 code point across two polls: hold it back.
        let last = if gap { &mut tail } else { &mut head };
        let held = if finished {
            Vec::new()
        } else {
            last.split_off(complete_len(last))
        };
        let omitted = self.total - (head.len() + tail.len() + held.len()) as u64;
        // The held bytes open the next window.
        self.total = held.len() as u64;
        self.tail = held.iter().copied().collect();
        self.kept = held;
        self.yielded = true;
        if head.is_empty() {
            return String::new();
        }
        let head = String::from_utf8_lossy(&head);
        if gap {
            let tail = String::from_utf8_lossy(&tail);
            format!("\n[{name}, bytes omitted: {omitted}]\n{head}\n…[truncated]…\n{tail}")
        } else {
            format!("\n[{name}]\n{head}")
        }
    }

    #[cfg(not(windows))]
    pub(super) fn finish(&mut self, name: &str) -> String {
        if self.yielded {
            self.take_window(name, true)
        } else {
            self.render(name)
        }
    }

    pub(super) fn render(&self, name: &str) -> String {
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

#[cfg(windows)]
pub(super) async fn read_capped<R: AsyncRead + Unpin>(
    stream: Option<R>,
    cap: usize,
) -> std::io::Result<CappedCapture> {
    let mut capture = CappedCapture::default();
    read_chunks(stream, |bytes| capture.push(bytes, cap)).await?;
    Ok(capture)
}

#[cfg(not(windows))]
pub(super) async fn read_into<R>(
    stream: Option<R>,
    capture: &std::sync::Mutex<CappedCapture>,
    cap: usize,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
{
    read_chunks(stream, |bytes| {
        let mut capture = capture.lock().unwrap();
        let cap = if capture.yielded { HEAD_BYTES } else { cap };
        capture.push(bytes, cap);
    })
    .await
}

/// The length of `bytes` without a code point cut off at its end.
#[cfg(not(windows))]
fn complete_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|b| b & 0xc0 != 0x80)
        .filter(|&start| {
            std::str::from_utf8(&bytes[start..]).is_err_and(|e| e.error_len().is_none())
        })
        .unwrap_or(bytes.len())
}

async fn read_chunks<R, F>(stream: Option<R>, mut push: F) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    F: FnMut(&[u8]),
{
    let Some(mut stream) = stream else {
        return Ok(());
    };
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        push(&chunk[..n]);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn polls_consume_new_bytes_and_preserve_split_utf8() {
        let output = std::sync::Mutex::new(CappedCapture::default());
        let poll = || output.lock().unwrap().take_window("stdout", false);
        read_into(Some(&b"first\xe2\x82"[..]), &output, 100)
            .await
            .unwrap();
        assert_eq!(poll(), "\n[stdout]\nfirst");
        assert_eq!(poll(), "");
        read_into(Some(&b"\xac"[..]), &output, 100).await.unwrap();
        assert_eq!(poll(), "\n[stdout]\n€");
        // Both ends of the omitted middle fall inside a code point.
        let (x, z) = ("x".repeat(HEAD_BYTES - 6), "z".repeat(TAIL_BYTES - 2));
        let bytes = format!("ERROR{x}€{}€{z}", "y".repeat(100));
        read_into(Some(bytes.as_bytes()), &output, 100)
            .await
            .unwrap();
        assert_eq!(
            poll(),
            format!("\n[stdout, bytes omitted: 106]\nERROR{x}\n…[truncated]…\n{z}")
        );
        assert!(output.lock().unwrap().kept.is_empty());
        assert_eq!(poll(), "");
    }
}
