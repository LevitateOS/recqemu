//! The serial console of a guest: lines in, text out, with a transcript.

use anyhow::{bail, Context, Result};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How many transcript lines an error shows.
pub(crate) const CONTEXT_LINES: usize = 30;
/// Maximum transcript bytes retained in memory.
const MAX_TRANSCRIPT_BYTES: usize = 2 * 1024 * 1024;

/// Console controller for a guest's serial port.
pub struct Console {
    writer: Box<dyn Write + Send>,
    /// Pieces of output, each with whether it ends its line.
    rx: Receiver<(String, bool)>,
    /// The start of a line whose end has not arrived (see `recv_whole_line`).
    pub(super) unfinished: String,
    /// Recent lines received, bounded by [`MAX_TRANSCRIPT_BYTES`], for diagnostics.
    transcript: VecDeque<String>,
    transcript_bytes: usize,
    /// Why reading the serial port stopped, when it was an error, not EOF.
    read_error: Arc<Mutex<Option<String>>>,
    /// The done marker of a command that ran out of time (see `exec`).
    pub(super) pending_done: Option<String>,
}

impl Console {
    /// Connect to a serial port exposed as a unix socket (a libvirt domain's
    /// `SerialTarget::Socket`), waiting up to `timeout` for it to appear.
    pub fn connect(socket: &Path, timeout: Duration) -> Result<Self> {
        let started = Instant::now();
        let stream = loop {
            match UnixStream::connect(socket) {
                Ok(stream) => break stream,
                Err(err) if started.elapsed() >= timeout => {
                    return Err(err).with_context(|| format!("connecting to the serial socket '{}'", socket.display()));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        let reader = stream.try_clone().context("duplicating the serial socket")?;
        Ok(Self::from_streams(reader, stream))
    }

    /// Drive a serial port given its output and input streams.
    pub fn from_streams(output: impl Read + Send + 'static, input: impl Write + Send + 'static) -> Self {
        let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<u8>>();
        let read_error = Arc::new(Mutex::new(None));
        let reader_error = Arc::clone(&read_error);
        std::thread::spawn(move || {
            let mut output = output;
            let mut buf = [0u8; 4096];
            loop {
                match output.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if chunk_tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        *reader_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err.to_string());
                        break;
                    }
                }
            }
        });
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || assemble_lines(chunk_rx, tx));
        Self {
            writer: Box::new(input),
            rx,
            unfinished: String::new(),
            transcript: VecDeque::new(),
            transcript_bytes: 0,
            read_error,
            pending_done: None,
        }
    }

    /// The next line within `timeout` (`None` on timeout); every line goes
    /// into the transcript. A line whose output paused comes in pieces, so
    /// that a prompt, which has no newline, is seen. Fails when QEMU's output
    /// closed.
    pub fn recv_line(&mut self, timeout: Duration) -> Result<Option<String>> {
        Ok(self.recv_piece(timeout)?.map(|(piece, _)| piece))
    }

    /// The next line once its newline has arrived, its pieces joined; `None`
    /// when the next piece does not arrive within `timeout` or does not end
    /// the line (what arrived stays in `unfinished`).
    pub(super) fn recv_whole_line(&mut self, timeout: Duration) -> Result<Option<String>> {
        let Some((piece, ends_line)) = self.recv_piece(timeout)? else {
            return Ok(None);
        };
        self.unfinished.push_str(&piece);
        Ok(ends_line.then(|| std::mem::take(&mut self.unfinished)))
    }

    fn recv_piece(&mut self, timeout: Duration) -> Result<Option<(String, bool)>> {
        match self.rx.recv_timeout(timeout) {
            Ok((piece, ends_line)) => {
                self.transcript_bytes = self.transcript_bytes.saturating_add(piece.len());
                self.transcript.push_back(piece.clone());
                while self.transcript_bytes > MAX_TRANSCRIPT_BYTES && self.transcript.len() > CONTEXT_LINES {
                    if let Some(old) = self.transcript.pop_front() {
                        self.transcript_bytes = self.transcript_bytes.saturating_sub(old.len());
                    }
                }
                Ok(Some((piece, ends_line)))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                match self.read_error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                    Some(err) => bail!("reading the guest's serial port failed: {err}\n\nLast output:\n{}", self.tail()),
                    None => bail!(
                        "the guest's serial output closed (the VM stopped?)\n\nLast output:\n{}",
                        self.tail()
                    ),
                }
            }
        }
    }

    /// Type `text` into the guest.
    pub fn send(&mut self, text: &str) -> Result<()> {
        self.writer.write_all(text.as_bytes())?;
        self.writer.flush()?;
        Ok(())
    }

    /// The last [`CONTEXT_LINES`] lines received.
    pub(crate) fn tail(&self) -> String {
        let start = self.transcript.len().saturating_sub(CONTEXT_LINES);
        self.transcript
            .iter()
            .skip(start)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// How long a line without its newline waits before it is delivered anyway:
/// prompts (`login: `, `Password: `) end without one.
const PARTIAL_LINE_DELAY: Duration = Duration::from_millis(100);

/// Turn raw output into lines; a trailing partial line is delivered once the
/// output has been quiet for [`PARTIAL_LINE_DELAY`].
fn assemble_lines(chunks: Receiver<Vec<u8>>, lines: Sender<(String, bool)>) {
    let mut pending: Vec<u8> = Vec::new();
    // Bytes at the start of `pending` known to hold no newline.
    let mut searched = 0usize;
    loop {
        let closed = match chunks.recv_timeout(PARTIAL_LINE_DELAY) {
            Ok(chunk) => {
                pending.extend_from_slice(&chunk);
                false
            }
            Err(RecvTimeoutError::Timeout) => {
                if pending.is_empty() {
                    continue;
                }
                true
            }
            Err(RecvTimeoutError::Disconnected) => {
                if !pending.is_empty() {
                    let _ = lines.send((line_text(&pending), false));
                }
                return;
            }
        };
        // A long line arriving in small pieces must not be searched from its start each time.
        while let Some(offset) = pending[searched..].iter().position(|b| *b == b'\n') {
            let end = searched + offset;
            let line: Vec<u8> = pending.drain(..=end).collect();
            searched = 0;
            if lines.send((line_text(&line[..end]), true)).is_err() {
                return;
            }
        }
        searched = pending.len();
        if closed && !pending.is_empty() {
            if lines.send((line_text(&pending), false)).is_err() {
                return;
            }
            pending.clear();
            searched = 0;
        }
    }
}

fn line_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end_matches('\r').to_string()
}
