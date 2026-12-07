use std::{
    collections::TryReserveError,
    io::{self, ErrorKind},
};

use serde::{Deserialize, Serialize};

use super::{DapCodec, DecodeState, Frame};

/// Bytes received from the client, which the decoder reads from the front.
///
/// Reading a byte only moves a cursor. The unread bytes move only when the buffer needs room:
/// to the front when that makes enough room, else once into a larger buffer.
#[derive(Default)]
pub(crate) struct InputBuffer {
    bytes: Vec<u8>,
    /// The number of bytes at the start of `bytes` that were read.
    read: usize,
}

impl InputBuffer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The bytes that were not read yet.
    pub(crate) fn unread(&self) -> &[u8] {
        &self.bytes[self.read..]
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.unread().is_empty()
    }

    pub(crate) fn extend_from_slice(&mut self, data: &[u8]) -> Result<(), TryReserveError> {
        self.try_reserve(data.len())?;
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    /// Makes room for `additional` more bytes after the unread bytes.
    fn try_reserve(&mut self, additional: usize) -> Result<(), TryReserveError> {
        let capacity = self.bytes.capacity();
        if capacity - self.bytes.len() >= additional {
            return Ok(());
        }

        let unread = self.bytes.len() - self.read;
        if capacity - unread >= additional {
            self.bytes.drain(..self.read);
        } else {
            // Copy the unread bytes once, instead of moving them and then growing the buffer.
            let mut bytes = Vec::new();
            bytes.try_reserve(unread.saturating_add(additional).max(2 * capacity))?;
            bytes.extend_from_slice(self.unread());
            self.bytes = bytes;
        }
        self.read = 0;
        Ok(())
    }

    /// Marks the first `count` unread bytes as read.
    fn consume(&mut self, count: usize) {
        self.read += count;
        if self.read == self.bytes.len() {
            self.bytes.clear();
            self.read = 0;
        }
    }
}

#[cfg(test)]
impl From<&[u8]> for InputBuffer {
    fn from(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            read: 0,
        }
    }
}

/// A header line, without its content.
enum HeaderLine {
    /// The empty line that ends the header.
    End,
    ContentLength(usize),
    Other,
}

impl<T: Serialize + for<'a> Deserialize<'a> + PartialEq> DapCodec<T> {
    /// Reads one complete frame from the front of `src`, if `src` holds one.
    ///
    /// Also reads the header lines before it, and a line that fails to parse.
    pub(crate) fn decode(&mut self, src: &mut InputBuffer) -> Result<Option<Frame<T>>, io::Error> {
        let length = loop {
            let length = match self.state {
                DecodeState::Header { length } => length,
                DecodeState::Content { length } => break length,
            };
            // We have not received the full header yet, so scan for more header entries.
            let Some(line) = next_line(src.unread()) else {
                let unread = src.unread().len();
                if unread < MAX_HEADER_LINE_LENGTH {
                    // The line may still be on its way.
                    return Ok(None);
                }
                src.consume(unread);
                self.state = DecodeState::Header { length: None };
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("A header line is longer than {MAX_HEADER_LINE_LENGTH} bytes"),
                ));
            };
            let line_length = line.len();
            let header_line = parse_header_line(line);
            src.consume(line_length);

            match header_line? {
                HeaderLine::End => {
                    if let Some(length) = length {
                        // The header is done parsing. Content start next line.
                        self.state = DecodeState::Content { length };
                    }
                    // We unfortunately got a header end without ever receiving a length.
                    // Continue scanning through lines, flushing lines until a valid header is
                    // encountered.
                }
                HeaderLine::ContentLength(length) => {
                    // Allocate the content now, so that a length we cannot hold fails here
                    // instead of in a later allocation.
                    src.try_reserve(length).map_err(|error| {
                        io::Error::new(
                            ErrorKind::OutOfMemory,
                            format!("Cannot hold a message of {length} bytes: {error}"),
                        )
                    })?;
                    // We received a content length header, we keep looking for other headers.
                    self.state = DecodeState::Header {
                        length: Some(length),
                    };
                }
                HeaderLine::Other => {}
            }
        };

        // We have received the full header, so now look for the content.
        let Some(content) = src.unread().get(..length) else {
            // Not enough content was received yet. Wait for more bytes.
            return Ok(None);
        };
        let content = serde_json::from_slice::<T>(content);
        src.consume(length);

        // We need to clean up the decoder state for the next frame.
        self.state = DecodeState::Header { length: None };

        Ok(Some(Frame { content: content? }))
    }
}

/// The longest header line, with its line end, that the decoder accepts.
const MAX_HEADER_LINE_LENGTH: usize = 4096;

/// Returns the first complete line of `bytes`, with its line end, if it is not longer than
/// [`MAX_HEADER_LINE_LENGTH`].
fn next_line(bytes: &[u8]) -> Option<&[u8]> {
    let end = bytes
        .iter()
        .take(MAX_HEADER_LINE_LENGTH)
        .position(|&byte| byte == b'\n')?;
    Some(&bytes[..=end])
}

/// Parses a header line that ends in `\n` or `\r\n`.
fn parse_header_line(line: &[u8]) -> Result<HeaderLine, io::Error> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line =
        str::from_utf8(line).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;

    Ok(if line.is_empty() {
        HeaderLine::End
    } else if let Some(length) = get_content_len(line) {
        HeaderLine::ContentLength(length)
    } else {
        tracing::warn!("Unknown header payload: {line}");
        HeaderLine::Other
    })
}

/// Parses the Content-Length header.
///
/// Discards excess characters at the start of the header to recover faster (without flushing many
/// lines) from previous malformed packets.
pub(crate) fn get_content_len(header: &str) -> Option<usize> {
    let mut parts = header.trim_end().split_ascii_whitespace();

    let name = parts.next()?;

    if name.ends_with("Content-Length:") {
        parts.next()?.parse::<usize>().ok()
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::ErrorKind;

    use pretty_assertions::assert_eq;
    use serde_json::Value;
    use serde_json::json;

    use crate::cmd::dap_server::debug_adapter::codec::decoder::Frame;

    use super::get_content_len;
    use super::{DapCodec, InputBuffer, MAX_HEADER_LINE_LENGTH};

    #[test]
    fn good_single_empty_frame() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();

        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes())
            .unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(payload.as_bytes()).unwrap();

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.unread().len(), 0)
    }

    #[test]
    fn frame_with_lf_line_ends() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::from(&b"Content-Length: 2\n\n{}\n"[..]);

        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap().unwrap(), Frame { content: json!({}) });

        // The remaining lone line end must not panic.
        assert!(decoder.decode(&mut buf).unwrap().is_none());
    }

    #[test]
    fn good_split_frame() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes())
            .unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();

        // The frame is not ready yet.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap(), None);

        buf.extend_from_slice(payload.as_bytes()).unwrap();

        // The frame should be ready now.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.unread().len(), 0)
    }

    #[test]
    fn good_split_frame_2() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes())
            .unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(&payload.as_bytes()[..payload.len() / 2])
            .unwrap();
        // The frame is not ready yet.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap(), None);

        buf.extend_from_slice(&payload.as_bytes()[payload.len() / 2..])
            .unwrap();

        // The frame should be ready now.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.unread().len(), 0)
    }

    #[test]
    fn bad_frame_wrong_length() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len() + 10).as_bytes())
            .unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(payload.as_bytes()).unwrap();

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
        assert_eq!(buf.unread().len(), 56)
    }

    #[test]
    fn bad_frame_invalid_json() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        let payload = "{\"test:}";
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes())
            .unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(payload.as_bytes()).unwrap();

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap_err().kind(), ErrorKind::UnexpectedEof);
        assert_eq!(buf.unread().len(), 0)
    }

    #[test]
    fn bad_frame_no_utf8() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        let payload = "";
        buf.extend_from_slice(&[5, 189, 250, 130, 4, b'\r', b'\n'])
            .unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(payload.as_bytes()).unwrap();

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(buf.unread().len(), 2);

        // Flush the remainder of the bytes.
        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
        assert_eq!(buf.unread().len(), 0);
    }

    #[test]
    fn bad_frame_no_length() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(payload.as_bytes()).unwrap();

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
        // The payload's last line has no line end yet, so it stays.
        assert_eq!(buf.unread(), b"}")
    }

    #[test]
    fn recover_from_bad_frame() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        // Send frame without length and expect second frame to arrive correctly.
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(payload.as_bytes()).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes())
            .unwrap();
        buf.extend_from_slice("\r\n".as_bytes()).unwrap();
        buf.extend_from_slice(payload.as_bytes()).unwrap();

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.unread().len(), 0);

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
    }

    /// A launch request in remote server mode carries the program binary as base64.
    #[test]
    fn large_frame() {
        let mut decoder = DapCodec::<Value>::new();
        let content = json!({ "data": "A".repeat(32 * 1024 * 1024) });
        let payload = content.to_string();
        let mut buf =
            InputBuffer::from(format!("Content-Length: {}\r\n\r\n", payload.len()).as_bytes());
        buf.extend_from_slice(payload.as_bytes()).unwrap();

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.unread().len(), 0)
    }

    #[test]
    fn input_buffer_reads_without_moving_bytes() {
        let mut buf = InputBuffer::new();
        buf.extend_from_slice(b"abcd").unwrap();
        buf.consume(1);
        buf.extend_from_slice(b"e").unwrap();

        // The capacity was enough, so the read byte stays in place.
        assert_eq!(buf.read, 1);
        assert_eq!(buf.unread(), b"bcde");
    }

    #[test]
    fn input_buffer_compacts_instead_of_growing() {
        let mut buf = InputBuffer::new();
        buf.extend_from_slice(b"abcd").unwrap();
        buf.consume(3);
        let capacity = buf.bytes.capacity();
        buf.extend_from_slice(&vec![b'x'; capacity - 1]).unwrap();

        assert_eq!(buf.read, 0);
        assert_eq!(buf.bytes.capacity(), capacity);
        assert_eq!(buf.unread()[..2], *b"dx");
    }

    /// Small frames that a client sends back to back, read in chunks that end inside a frame.
    #[test]
    fn input_buffer_stays_small_for_small_frames() {
        let payload = json!({ "data": "A".repeat(200) }).to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{payload}", payload.len());
        let stream = frame.repeat(10_000);

        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::new();
        for chunk in stream.as_bytes().chunks(8192) {
            buf.extend_from_slice(chunk).unwrap();
            while decoder.decode(&mut buf).unwrap().is_some() {}
        }

        assert!(buf.is_empty());
        assert!(buf.bytes.capacity() <= 2 * 8192, "{}", buf.bytes.capacity());
    }

    /// The content arrives after its `Content-Length` header made room for it.
    #[test]
    fn input_buffer_holds_the_content_without_moving_it() {
        let payload = json!({ "data": "A".repeat(100_000) }).to_string();
        let mut decoder = DapCodec::<Value>::new();
        let mut buf =
            InputBuffer::from(format!("Content-Length: {}\r\n\r\n", payload.len()).as_bytes());
        assert!(decoder.decode(&mut buf).unwrap().is_none());
        let (capacity, start) = (buf.bytes.capacity(), buf.bytes.as_ptr());

        let mut chunks = payload.as_bytes().chunks(8192).peekable();
        while let Some(chunk) = chunks.next() {
            buf.extend_from_slice(chunk).unwrap();
            if chunks.peek().is_some() {
                assert!(decoder.decode(&mut buf).unwrap().is_none());
                assert_eq!(
                    (buf.bytes.capacity(), buf.bytes.as_ptr()),
                    (capacity, start)
                );
            }
        }
        assert!(decoder.decode(&mut buf).unwrap().is_some());
    }

    #[test]
    fn input_buffer_clears_when_all_is_read() {
        let mut buf = InputBuffer::from(&b"abcd"[..]);
        buf.consume(4);

        assert_eq!(buf.read, 0);
        assert!(buf.bytes.is_empty());
    }

    #[test]
    fn header_line_at_the_limit() {
        let mut decoder = DapCodec::<Value>::new();
        let mut line = "x".repeat(MAX_HEADER_LINE_LENGTH - 2);
        line.push_str("\r\n");
        let mut buf = InputBuffer::from(line.as_bytes());

        assert_eq!(decoder.decode(&mut buf).unwrap(), None);
        assert!(buf.is_empty());
    }

    #[test]
    fn header_line_over_the_limit() {
        let mut decoder = DapCodec::<Value>::new();
        let mut line = "x".repeat(MAX_HEADER_LINE_LENGTH - 1);
        line.push_str("\r\n");
        let mut buf = InputBuffer::from(line.as_bytes());

        let error = decoder.decode(&mut buf).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(buf.is_empty());
    }

    #[test]
    fn header_line_without_line_end() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = InputBuffer::from("x".repeat(MAX_HEADER_LINE_LENGTH - 1).as_bytes());

        // The line end may still arrive.
        assert_eq!(decoder.decode(&mut buf).unwrap(), None);
        assert_eq!(buf.unread().len(), MAX_HEADER_LINE_LENGTH - 1);

        buf.extend_from_slice(b"x").unwrap();
        let error = decoder.decode(&mut buf).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(buf.is_empty());
    }

    #[test]
    fn parse_valid_length_header() {
        let header = "Content-Length: 234\r\n";

        assert_eq!(234, get_content_len(header).unwrap());
    }

    #[test]
    fn parse_valid_length_header_with_prepended_data() {
        let header = "asdasdContent-Length: 234\r\n";

        assert_eq!(234, get_content_len(header).unwrap());
    }

    #[test]
    fn parse_invalid_length_header_with_prepended_data() {
        let header = "asdasd Content-Length: 234\r\n";

        assert!(get_content_len(header).is_none());
    }

    #[test]
    fn parse_valid_length_header_with_prepended_data_2() {
        let header = "asdasd: Content-Length: 234\r\n";

        assert!(get_content_len(header).is_none());
    }

    #[test]
    fn parse_invalid_length_header() {
        let header = "Content: 234\r\n";

        assert!(get_content_len(header).is_none());
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use serde_json::{Value, json};

    use super::{DapCodec, InputBuffer, MAX_HEADER_LINE_LENGTH};

    /// The pieces of `decoding_does_not_panic`'s input.
    const DECODER_TOKENS: &[&[u8]] = &[
        b"Content-Length: 2",
        b"\r\n",
        b"\n",
        b"\r",
        b"{}",
        b"x",
        b"\xff",
        &[b'x'; MAX_HEADER_LINE_LENGTH],
    ];

    proptest! {
        /// How the transport splits the byte stream must not change the decoded frames.
        #[test]
        fn frames_do_not_depend_on_how_the_stream_is_split(
            values in prop::collection::vec(any::<u32>(), 1..4),
            chunk_sizes in prop::collection::vec(1usize..9, 1..40),
        ) {
            let frames = values.iter().map(|value| json!({ "value": value })).collect::<Vec<_>>();
            let mut stream = Vec::new();
            for frame in &frames {
                let payload = frame.to_string();
                stream.extend_from_slice(format!("Content-Length: {}\r\n\r\n", payload.len()).as_bytes());
                stream.extend_from_slice(payload.as_bytes());
            }

            let mut decoder = DapCodec::<Value>::new();
            let mut buf = InputBuffer::new();
            let mut decoded = Vec::new();
            let mut rest = &stream[..];
            for size in chunk_sizes.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (chunk, tail) = rest.split_at((*size).min(rest.len()));
                rest = tail;
                buf.extend_from_slice(chunk).unwrap();
                while let Some(frame) = decoder.decode(&mut buf).unwrap() {
                    decoded.push(frame.content);
                }
            }

            prop_assert_eq!(decoded, frames);
        }

        /// A header line can end in `\n` as well as in `\r\n`.
        #[test]
        fn header_line_ends_do_not_change_the_frames(
            frames in prop::collection::vec((any::<u32>(), any::<bool>(), any::<bool>()), 1..4),
        ) {
            let line_end = |crlf: bool| if crlf { "\r\n" } else { "\n" };
            let expected = frames.iter().map(|(value, ..)| json!({ "value": value })).collect::<Vec<_>>();
            let mut stream = Vec::new();
            for (frame, (_, length_crlf, end_crlf)) in expected.iter().zip(&frames) {
                let payload = frame.to_string();
                let header = format!(
                    "Content-Length: {}{}{}",
                    payload.len(),
                    line_end(*length_crlf),
                    line_end(*end_crlf),
                );
                stream.extend_from_slice(header.as_bytes());
                stream.extend_from_slice(payload.as_bytes());
            }

            let mut decoder = DapCodec::<Value>::new();
            let mut buf = InputBuffer::from(&stream[..]);
            let mut decoded = Vec::new();
            while let Some(frame) = decoder.decode(&mut buf).unwrap() {
                decoded.push(frame.content);
            }

            prop_assert_eq!(decoded, expected);
        }

        /// Headers with small lengths, broken line ends, invalid UTF-8 and overlong lines do not
        /// panic the decoder. It may return an error, and each call after one still reads bytes.
        #[test]
        fn decoding_does_not_panic(
            tokens in prop::collection::vec(prop::sample::select(DECODER_TOKENS), 0..16),
        ) {
            let mut decoder = DapCodec::<Value>::new();
            let mut buf = InputBuffer::from(&tokens.concat()[..]);
            while !matches!(decoder.decode(&mut buf), Ok(None)) {}
        }

        /// A length that no buffer can hold returns an error instead of a panic.
        #[test]
        fn a_length_too_large_to_hold_is_an_error(length in (isize::MAX as usize + 1)..=usize::MAX) {
            let mut decoder = DapCodec::<Value>::new();
            let mut buf = InputBuffer::from(format!("Content-Length: {length}\r\n\r\n{{}}").as_bytes());

            let error = decoder.decode(&mut buf).unwrap_err();
            prop_assert_eq!(error.kind(), std::io::ErrorKind::OutOfMemory);
        }
    }
}
