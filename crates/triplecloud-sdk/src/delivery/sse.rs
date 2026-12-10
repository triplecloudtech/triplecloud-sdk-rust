//! Splitting a Server-Sent Events stream into frames, read as the SSE format tells a client to.

use std::borrow::Cow;

/// One frame of an event stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SseFrame {
    pub(super) id: Option<String>,
    pub(super) event: Option<String>,
    pub(super) data: String,
    /// Whether the frame holds only comments, which a service sends as a heartbeat.
    pub(super) is_comment: bool,
}

impl SseFrame {
    /// The frame of `block`, its lines without the blank line that ends it. A field other than
    /// `id`, `event` and `data` (`retry` included) is skipped.
    fn parse(block: &str) -> Self {
        let mut frame = Self {
            is_comment: true,
            ..Self::default()
        };
        for line in block.lines() {
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "id" => frame.id = Some(value.to_owned()),
                "event" => frame.event = Some(value.to_owned()),
                "data" => {
                    if !frame.data.is_empty() {
                        frame.data.push('\n');
                    }
                    frame.data.push_str(value);
                }
                _ => continue,
            }
            frame.is_comment = false;
        }
        frame
    }
}

/// Splits the bytes of an event stream into frames, whatever chunks they arrive in. Lines may end
/// with CRLF, LF or CR; bytes that are not UTF-8 decode to U+FFFD.
#[derive(Debug, Default)]
pub(super) struct SseFrameDecoder {
    /// Bytes past the last complete frame, kept as bytes so a character split across two chunks
    /// is decoded whole.
    buffer: Vec<u8>,
    /// How many leading bytes of `buffer` were searched for a frame end without finding one.
    searched_len: usize,
    /// Whether the last byte pushed was a CR, which already ended a line: an LF right after it
    /// ends no second line.
    is_last_byte_cr: bool,
}

impl SseFrameDecoder {
    /// The frames that `chunk` completes, in order; the bytes of a frame still open wait for the
    /// next chunk.
    pub(super) fn push(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.push_with_lf_line_ends(chunk);
        let mut frames = Vec::new();
        loop {
            // A frame end may straddle the last searched byte and the first new one.
            let from = self.searched_len.saturating_sub(1);
            let Some(offset) = self.buffer[from..]
                .windows(2)
                .position(|pair| pair == b"\n\n")
            else {
                self.searched_len = self.buffer.len();
                return frames;
            };
            let block: Vec<u8> = self.buffer.drain(..from + offset + 2).collect();
            self.searched_len = 0;
            let block: Cow<'_, str> = String::from_utf8_lossy(&block);
            frames.push(SseFrame::parse(block.trim_end_matches('\n')));
        }
    }

    /// Append `chunk` with every CRLF and every lone CR as an LF.
    fn push_with_lf_line_ends(&mut self, chunk: &[u8]) {
        self.buffer.reserve(chunk.len());
        for &byte in chunk {
            let is_after_cr = self.is_last_byte_cr;
            self.is_last_byte_cr = byte == b'\r';
            match byte {
                b'\r' => self.buffer.push(b'\n'),
                b'\n' if is_after_cr => {}
                other => self.buffer.push(other),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_split_across_chunks_with_crlf_is_decoded_whole() {
        let mut decoder = SseFrameDecoder::default();

        assert!(decoder.push(b"id: 7\r\nevent: kill\r").is_empty());
        let frames = decoder.push(b"\ndata: a\r\ndata: b\r\n\r\n: ping\n\n");

        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].id.as_deref(), Some("7"));
        assert_eq!(frames[0].event.as_deref(), Some("kill"));
        assert_eq!(frames[0].data, "a\nb");
        assert!(!frames[0].is_comment);
        assert!(frames[1].is_comment);
    }

    #[test]
    fn unknown_fields_are_skipped() {
        let mut decoder = SseFrameDecoder::default();

        let frames = decoder.push(b"retry: 10\nevent: resync\n\n");

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event.as_deref(), Some("resync"));
    }
}
