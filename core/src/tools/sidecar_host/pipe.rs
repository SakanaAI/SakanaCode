//! The helper as a stdio child: newline-delimited JSON-RPC (MCP's stdio
//! framing) over pipes this process holds. A child needs no reaping: it reads
//! from a stdin pipe that closes when this process exits, and stops at EOF.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

use super::{resolve_binary, Replies, SidecarSpec};
use crate::constants::sidecar::MAX_RESPONSE_BYTES;
use crate::process_tree::ProcessTree;

pub(super) struct Pipe {
    /// The helper and everything it started, killed when this drops.
    tree: ProcessTree,
    child: Child,
    stdin: ChildStdin,
}

pub(super) fn spawn(spec: &SidecarSpec, replies: Replies) -> Result<Pipe, String> {
    let path = resolve_binary(&spec.binary)?;
    let mut cmd = Command::new(&path);
    cmd.args(&spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // stderr flows into the app's own log stream.
        .stderr(Stdio::inherit());
    // Its own process group, so the tree reaches what the helper starts.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start sidecar {}: {e}", path.display()))?;
    let tree = ProcessTree::of_std(&child);
    let stdin = child.stdin.take().ok_or("sidecar stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("sidecar stdout unavailable")?;

    // One reader per child, handing stdout lines to waiting calls. Ends at EOF.
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match read_bounded_line(&mut lines, &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    log::warn!("sidecar stdout: {e}");
                    break;
                }
            }
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                replies.route(trimmed);
            }
        }
        replies.close("the sidecar exited");
    });

    Ok(Pipe { tree, child, stdin })
}

impl Pipe {
    pub(super) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) fn send(&mut self, line: &str) -> Result<(), String> {
        if line.contains('\n') {
            return Err("message must be a single line".to_owned());
        }
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.write_all(b"\n"))
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("write to sidecar failed: {e}"))
    }

    pub(super) fn close(mut self) {
        // Closing stdin is the polite shutdown; kill covers a child that
        // ignores EOF, and the tree whatever it started.
        drop(self.stdin);
        drop(self.tree);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `read_line` with a byte ceiling.
fn read_bounded_line(reader: &mut impl BufRead, line: &mut String) -> Result<usize, String> {
    let mut total = 0usize;
    loop {
        let read = reader
            .read_line(line)
            .map_err(|e| format!("read failed: {e}"))?;
        if read == 0 {
            return Ok(total);
        }
        total += read;
        if total > MAX_RESPONSE_BYTES {
            return Err(format!("response line exceeds {MAX_RESPONSE_BYTES} bytes"));
        }
        if line.ends_with('\n') {
            return Ok(total);
        }
    }
}
