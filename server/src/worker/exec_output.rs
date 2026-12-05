//! Redacted recent output of a background execution.
//!
//! A background command runs until it is stopped, so its output can neither
//! be kept whole nor redacted once at the end, the way a foreground result is.
//! Each stream instead passes through a [`StreamRedactor`] as it is read and
//! only redacted text enters a bounded tail. A snapshot and the final result
//! both read that tail, so nothing that leaves the worker was ever unredacted.
//!
//! The redactor works one complete line at a time, which makes its output
//! depend only on the bytes of the stream, never on how they were split into
//! reads:
//!
//! - owner secret values become their placeholders first, on the raw bytes,
//!   holding back a trailing run that may begin a value;
//! - each line is redacted together with up to [`CONTEXT_BYTES`] of the lines
//!   before it, so a credential spread over lines (`Bearer` and its token, a
//!   private key) is still recognized, and only the new line's part is kept;
//! - a PEM private key hides every line until its END line, even when its
//!   BEGIN line has left the context;
//! - a JSON record split over lines is held until it closes and redacted
//!   whole, because the plain-text rules do not look for a field's value on
//!   the next line; a record longer than [`PENDING_BYTES`] is omitted;
//! - a line longer than [`PENDING_BYTES`] without a line break is omitted;
//!   it still opens a private key block or a JSON record the way a
//!   published line would, so what follows is hidden as above.

use std::sync::Mutex;

use desk_agent_protocol::edge_exec::SecretValues;
use desk_agent_protocol::exec_lifecycle::ExecOutputTail;
use desk_diagnose_core::redaction::{
    JsonRecord, JsonRecordSkip, PrivateKeyLine, Redacted, Redactor, RegexRedactor, json_record,
    private_key_line,
};
use desk_diagnose_core::wait_tools::line_tail;

/// Redacted bytes kept per stream.
pub(crate) const TAIL_BYTES: usize = 64 * 1024;
/// Raw bytes of earlier lines a new line is redacted with.
pub(crate) const CONTEXT_BYTES: usize = 16 * 1024;
/// How far the context may grow past [`CONTEXT_BYTES`] before it is cut back,
/// so the context's own redaction is not recomputed for every line.
const CONTEXT_SLACK: usize = 4 * 1024;
/// Longest unfinished line or open JSON record held before it is omitted.
pub(crate) const PENDING_BYTES: usize = 16 * 1024;
/// Last bytes of an omitted line kept to classify it against the PEM rule.
const OMITTED_LINE_WINDOW: usize = 1024;

pub(crate) const OMITTED_LONG_LINE: &str = "[output omitted: line longer than 16 KiB]\n";
pub(crate) const OMITTED_LONG_RECORD: &str = "[output omitted: JSON record longer than 16 KiB]\n";
pub(crate) const OMITTED_OPEN_RECORD: &str = "[output omitted: unterminated JSON record]\n";
const WITHHELD: &str = "[output withheld: redaction failed]\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputStream {
    Stdout,
    Stderr,
}

/// The two redacted streams of one background execution, shared between the
/// task reading its pipes and whoever asks for a snapshot.
pub(crate) struct ExecOutputBuffer {
    secrets: SecretValues,
    streams: Mutex<[StreamOutput; 2]>,
}

impl ExecOutputBuffer {
    pub(crate) fn new(secrets: SecretValues) -> Self {
        Self {
            secrets,
            streams: Mutex::new([StreamOutput::default(), StreamOutput::default()]),
        }
    }

    /// Take raw bytes the command wrote to `stream`.
    pub(crate) fn push(&self, stream: OutputStream, bytes: &[u8]) {
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        streams[stream as usize].push(bytes, &self.secrets);
    }

    /// Reading `stream` ended: at its EOF (`eof`), or cut short by a read
    /// error or the drain deadline.
    pub(crate) fn finish(&self, stream: OutputStream, eof: bool) {
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        streams[stream as usize].end(&self.secrets, eof);
    }

    /// At most the last `max_bytes` of each redacted stream, beginning a
    /// line, with the raw totals.
    pub(crate) fn tail(&self, max_bytes: usize) -> ExecOutputTail {
        let streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let [stdout, stderr] = &*streams;
        let (stdout_text, stdout_truncated) = stdout.tail.last(max_bytes);
        let (stderr_text, stderr_truncated) = stderr.tail.last(max_bytes);
        ExecOutputTail {
            stdout: stdout_text,
            stderr: stderr_text,
            stdout_total_bytes: stdout.total,
            stderr_total_bytes: stderr.total,
            stdout_truncated,
            stderr_truncated,
        }
    }

    /// Secrets redacted over the whole run, across both streams.
    pub(crate) fn redaction_hits(&self) -> u64 {
        let streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        streams.iter().map(|stream| stream.redactor.hits).sum()
    }
}

#[derive(Default)]
struct StreamOutput {
    /// Raw bytes that may begin an owner secret value.
    held: Vec<u8>,
    redactor: StreamRedactor,
    tail: Tail,
    total: u64,
}

impl StreamOutput {
    fn push(&mut self, bytes: &[u8], secrets: &SecretValues) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let restored =
            crate::worker::exec_secrets::restore_streaming(&mut self.held, bytes, secrets, false);
        self.redactor.feed(&restored, &mut self.tail);
    }

    /// At EOF the held bytes are what the command wrote and are released.
    /// Reading that stopped before EOF may hold the first part of a value
    /// whose rest was never read, so they are dropped, as an incomplete
    /// capture drops them.
    fn end(&mut self, secrets: &SecretValues, eof: bool) {
        if eof {
            let restored =
                crate::worker::exec_secrets::restore_streaming(&mut self.held, &[], secrets, true);
            self.redactor.feed(&restored, &mut self.tail);
        } else {
            self.held.clear();
        }
        self.redactor.finish(&mut self.tail);
    }
}

/// The end of a redacted stream.
#[derive(Default)]
struct Tail {
    text: String,
    /// Earlier text was dropped to stay within [`TAIL_BYTES`].
    dropped: bool,
}

/// Both the kept text and every cut of it begin a line (see
/// [`line_tail`]).
impl Tail {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
        let (kept, dropped) = line_tail(&self.text, TAIL_BYTES);
        if dropped {
            let cut = self.text.len() - kept.len();
            self.text.drain(..cut);
            self.dropped = true;
        }
    }

    fn last(&self, max_bytes: usize) -> (String, bool) {
        let (kept, cut) = line_tail(&self.text, max_bytes);
        (kept.to_owned(), self.dropped || cut)
    }
}

/// Line-at-a-time redaction of one stream (see the module documentation).
#[derive(Default)]
pub(crate) struct StreamRedactor {
    /// The current line, not yet ended.
    partial: Vec<u8>,
    /// Inside a line already omitted for its length, until its line break,
    /// with its last [`OMITTED_LINE_WINDOW`] bytes.
    overlong: Option<Vec<u8>>,
    /// An open JSON record, waiting for its closing line.
    pending: Option<String>,
    /// Inside an omitted JSON record, until it closes.
    skip: Option<JsonRecordSkip>,
    /// Inside a PEM private key block.
    private_key: bool,
    /// Whole raw lines before the next one, and their redaction.
    context: String,
    context_redacted: Redacted,
    /// Secrets redacted so far.
    pub(crate) hits: u64,
}

impl StreamRedactor {
    fn feed(&mut self, mut bytes: &[u8], out: &mut Tail) {
        while !bytes.is_empty() {
            if let Some(skip) = self.skip.as_mut() {
                match skip.feed(bytes) {
                    Some(end) => {
                        self.skip = None;
                        bytes = &bytes[end..];
                        continue;
                    }
                    None => return,
                }
            }
            if let Some(window) = self.overlong.as_mut() {
                let end = bytes.iter().position(|byte| *byte == b'\n');
                push_window(window, &bytes[..end.unwrap_or(bytes.len())]);
                let Some(at) = end else { return };
                let window = self.overlong.take().unwrap_or_default();
                self.omitted_line(&window);
                bytes = &bytes[at + 1..];
                continue;
            }
            match bytes.iter().position(|byte| *byte == b'\n') {
                Some(at) => {
                    self.partial.extend_from_slice(&bytes[..at]);
                    let overlong = self.overlong_partial();
                    self.partial.push(b'\n');
                    bytes = &bytes[at + 1..];
                    if overlong {
                        self.omit_partial(true, out);
                        continue;
                    }
                    let line = std::mem::take(&mut self.partial);
                    self.line(&String::from_utf8_lossy(&line), out);
                }
                None => {
                    self.partial.extend_from_slice(bytes);
                    bytes = &[];
                    if self.overlong_partial() {
                        self.omit_partial(false, out);
                    }
                }
            }
        }
    }

    /// Whether the current line, without its line break, or the open record
    /// it continues has grown past [`PENDING_BYTES`]. The same line is judged
    /// the same way whether its end arrived with it or in a later read.
    fn overlong_partial(&self) -> bool {
        let pending = self.pending.as_ref().map_or(0, String::len);
        pending + self.partial.len() > PENDING_BYTES
    }

    /// Omit the current line, or the open record it continues; `ended` says
    /// the line's break is already in it.
    fn omit_partial(&mut self, ended: bool, out: &mut Tail) {
        let partial = std::mem::take(&mut self.partial);
        match self.pending.take() {
            Some(record) => {
                let mut record = record.into_bytes();
                record.extend_from_slice(&partial);
                self.skip_record(&record, out);
            }
            // A line that opens a record is omitted to the record's end, as
            // a record that outgrows the limit later is.
            None if json_record(&String::from_utf8_lossy(&partial)) == JsonRecord::Incomplete => {
                self.private_key = false;
                self.skip_record(&partial, out);
            }
            None => {
                out.push(OMITTED_LONG_LINE);
                if ended {
                    self.omitted_line(&partial);
                } else {
                    let mut window = Vec::new();
                    push_window(&mut window, &partial);
                    self.overlong = Some(window);
                }
            }
        }
    }

    /// An omitted line still opens or closes a private key block the way a
    /// published line would, so the key's body after it stays hidden.
    fn omitted_line(&mut self, line: &[u8]) {
        self.private_key = match private_key_line(&String::from_utf8_lossy(line)) {
            PrivateKeyLine::Begin => true,
            PrivateKeyLine::Body => self.private_key,
            PrivateKeyLine::End | PrivateKeyLine::Other => false,
        };
    }

    /// Omit a record from its first byte on, and read on after its end.
    fn skip_record(&mut self, record: &[u8], out: &mut Tail) {
        out.push(OMITTED_LONG_RECORD);
        let mut skip = JsonRecordSkip::default();
        match skip.feed(record) {
            Some(end) => self.feed(&record[end..], out),
            None => self.skip = Some(skip),
        }
    }

    fn line(&mut self, line: &str, out: &mut Tail) {
        if let Some(mut record) = self.pending.take() {
            record.push_str(line);
            match json_record(&record) {
                JsonRecord::Complete(_) => self.publish_record(&record, out),
                JsonRecord::Incomplete if record.len() > PENDING_BYTES => {
                    self.skip_record(record.as_bytes(), out)
                }
                JsonRecord::Incomplete => self.pending = Some(record),
                JsonRecord::Invalid => self.plain(&record, true, out),
            }
            return;
        }
        if self.private_key {
            match private_key_line(line) {
                PrivateKeyLine::Body | PrivateKeyLine::Begin => {
                    self.plain(line, false, out);
                    return;
                }
                PrivateKeyLine::End => {
                    self.private_key = false;
                    self.plain(line, false, out);
                    out.push(if line.ends_with('\n') { "\n" } else { "" });
                    return;
                }
                PrivateKeyLine::Other => self.private_key = false,
            }
        }
        if matches!(line.trim_start().as_bytes().first(), Some(b'{' | b'[')) {
            match json_record(line) {
                JsonRecord::Complete(_) => return self.publish_record(line, out),
                JsonRecord::Incomplete => {
                    self.pending = Some(line.to_owned());
                    return;
                }
                JsonRecord::Invalid => {}
            }
        }
        self.plain(line, true, out);
        if private_key_line(line) == PrivateKeyLine::Begin {
            self.private_key = true;
        }
    }

    /// A closed JSON record, redacted on its own so the JSON reading applies.
    fn publish_record(&mut self, record: &str, out: &mut Tail) {
        match RegexRedactor::new().redact(record) {
            Ok(redacted) => {
                self.hits += redacted.kinds.len() as u64;
                out.push(&redacted.text);
            }
            Err(_) => out.push(WITHHELD),
        }
    }

    /// Redact `text` after the context and keep only its own part; `publish`
    /// is off for lines inside a private key, which only extend the context.
    fn plain(&mut self, text: &str, publish: bool, out: &mut Tail) {
        let combined = format!("{}{text}", self.context);
        let redacted = match RegexRedactor::new().redact(&combined) {
            Ok(redacted) => redacted,
            Err(_) => {
                if publish {
                    out.push(WITHHELD);
                }
                return;
            }
        };
        if publish {
            let before = &self.context_redacted.text;
            // The context redacts the same way unless a credential runs from
            // it into the new text; then publish from where they part, so the
            // placeholder for that credential is not lost.
            let start = if redacted.text.starts_with(before.as_str()) {
                before.len()
            } else {
                common_prefix(&redacted.text, before)
            };
            out.push(&redacted.text[start..]);
            self.hits += redacted
                .kinds
                .len()
                .saturating_sub(self.context_redacted.kinds.len()) as u64;
        }
        self.context = combined;
        self.context_redacted = redacted;
        if self.context.len() > CONTEXT_BYTES + CONTEXT_SLACK {
            self.trim_context();
        }
    }

    /// Keep the whole lines that fit in [`CONTEXT_BYTES`].
    fn trim_context(&mut self) {
        let min_start = self.context.len() - CONTEXT_BYTES;
        let start = self.context.as_bytes()[min_start - 1..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(self.context.len(), |at| min_start + at);
        self.context.drain(..start);
        self.context_redacted = RegexRedactor::new()
            .redact(&self.context)
            .unwrap_or_default();
    }

    /// End of the stream: the last line counts without its line break, and a
    /// record that never closed is omitted.
    fn finish(&mut self, out: &mut Tail) {
        if self.skip.take().is_none() && self.overlong.take().is_none() {
            let partial = std::mem::take(&mut self.partial);
            if !partial.is_empty() {
                self.line(&String::from_utf8_lossy(&partial), out);
            }
        }
        self.partial.clear();
        if self.pending.take().is_some() {
            out.push(OMITTED_OPEN_RECORD);
        }
    }
}

/// Append `bytes` to `window`, keeping its last [`OMITTED_LINE_WINDOW`] bytes.
fn push_window(window: &mut Vec<u8>, bytes: &[u8]) {
    window.extend_from_slice(&bytes[bytes.len().saturating_sub(OMITTED_LINE_WINDOW)..]);
    let excess = window.len().saturating_sub(OMITTED_LINE_WINDOW);
    window.drain(..excess);
}

/// The longest common prefix of `a` and `b`, at a character boundary.
fn common_prefix(a: &str, b: &str) -> usize {
    let mut at = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// One kind per `<redacted:kind>` placeholder in `text`: the labels of what a
/// tail shows, bounded by the tail itself rather than by the run.
pub(crate) fn placeholder_kinds(text: &str) -> Vec<String> {
    const OPEN: &str = "<redacted:";
    let mut kinds = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(OPEN) {
        rest = &rest[at + OPEN.len()..];
        let len = rest
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            .count();
        if len > 0 && rest.as_bytes().get(len) == Some(&b'>') {
            kinds.push(rest[..len].to_owned());
        }
    }
    kinds
}

#[cfg(test)]
#[path = "exec_output_tests.rs"]
mod tests;
