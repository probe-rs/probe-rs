use std::io::BufRead;

use serde::{Deserialize, Serialize};
use tokio_util::{bytes::BytesMut, codec::Decoder};

use super::{DapCodec, Frame};

impl<T: Serialize + for<'a> Deserialize<'a> + PartialEq> Decoder for DapCodec<T> {
    type Item = Frame<T>;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        // We have not received the full header yet, so scan for more header entries.
        if !self.header_received {
            while let Some(line) = read_line(src) {
                let line = line.inspect_err(|_| {
                    // If we fail to parse the line, we need to remove the faulty line from the buffer before erroring.
                    let _ = src.split_to((&src[..]).skip_until(b'\n').unwrap_or(0));
                })?;

                if line.is_empty() {
                    if self.length.is_some() {
                        // The header is done parsing. Content start next line.
                        self.header_received = true;
                        // We can immediately go to parsing the content.
                        break;
                    }
                    // We unfortunately got a header end without ever receiving a length.
                    // Continue scanning through lines, flushing lines until a valid header is
                    // encountered.
                } else if let Some(length) = get_content_len(&line) {
                    // We received a content length header, we keep looking for other headers.
                    self.length = Some(length);
                    // FIXME: This reservation does not account for possible additional headers.
                    src.reserve(length + b"\r\n".len());
                } else {
                    tracing::warn!("Unknown header payload: {line}");
                }
            }
        }

        if self.header_received {
            let Some(length) = self.length else {
                // We did not get a header length but we received the header end so we cannot continue.
                // FIXME: How to flush?
                return Ok(None);
            };

            // We have received the full header, so now look for the content.
            if src.len() < length {
                // Not enough content was received yet. Wait for more bytes.
                return Ok(None);
            }

            // We need to clean up the decoder state for the next frame.
            self.header_received = false;
            self.length = None;

            // Finally parse and return the frame.
            return Ok(Some(Frame {
                content: serde_json::from_slice::<T>(&src.split_to(length))?,
            }));
        }

        Ok(None)
    }
}

/// Removes a complete line from the start of `bytes` and returns it without its line end.
fn read_line(bytes: &mut BytesMut) -> Option<Result<String, std::io::Error>> {
    let mut buf = String::new();
    match (&bytes[..]).read_line(&mut buf) {
        Ok(0) => None,
        Ok(n) => {
            if buf.ends_with('\n') {
                // The line end may be a lone `\n`, so remove what was read.
                let _ = bytes.split_to(n);
                buf.pop();
                if buf.ends_with('\r') {
                    buf.pop();
                }
            } else {
                // EOF terminated lines do not count as complete yet.
                return None;
            }
            Some(Ok(buf))
        }
        Err(e) => Some(Err(e)),
    }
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
    use tokio_util::{bytes::BytesMut, codec::Decoder};

    use crate::cmd::dap_server::debug_adapter::codec::decoder::Frame;

    use super::DapCodec;
    use super::get_content_len;

    #[test]
    fn good_single_empty_frame() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();

        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes());
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(payload.as_bytes());

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.len(), 0)
    }

    #[test]
    fn frame_with_lf_line_ends() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::from("Content-Length: 2\n\n{}\n");

        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap().unwrap(), Frame { content: json!({}) });

        // The remaining lone line end must not panic.
        assert!(decoder.decode(&mut buf).unwrap().is_none());
    }

    #[test]
    fn good_split_frame() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes());
        buf.extend_from_slice("\r\n".as_bytes());

        // The frame is not ready yet.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap(), None);

        buf.extend_from_slice(payload.as_bytes());

        // The frame should be ready now.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.len(), 0)
    }

    #[test]
    fn good_split_frame_2() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes());
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(&payload.as_bytes()[..payload.len() / 2]);
        // The frame is not ready yet.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap(), None);

        buf.extend_from_slice(&payload.as_bytes()[payload.len() / 2..]);

        // The frame should be ready now.
        let result = decoder.decode(&mut buf);
        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.len(), 0)
    }

    #[test]
    fn bad_frame_wrong_length() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len() + 10).as_bytes());
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(payload.as_bytes());

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
        assert_eq!(buf.len(), 56)
    }

    #[test]
    fn bad_frame_invalid_json() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();
        let payload = "{\"test:}";
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes());
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(payload.as_bytes());

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap_err().kind(), ErrorKind::UnexpectedEof);
        assert_eq!(buf.len(), 0)
    }

    #[test]
    fn bad_frame_no_utf8() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();
        let payload = "";
        buf.extend_from_slice(&[5, 189, 250, 130, 4, b'\r', b'\n']);
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(payload.as_bytes());

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(buf.len(), 2);

        // Flush the remainder of the bytes.
        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn bad_frame_no_length() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(payload.as_bytes());

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
        // The payload's last line has no line end yet, so it stays.
        assert_eq!(&buf[..], b"}")
    }

    #[test]
    fn recover_from_bad_frame() {
        let mut decoder = DapCodec::<Value>::new();
        let mut buf = BytesMut::new();
        let content = json!({"seq": 3, "type": "request", "command": "test"});
        let payload = serde_json::to_string_pretty(&content).unwrap();
        // Send frame without length and expect second frame to arrive correctly.
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(payload.as_bytes());
        buf.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes());
        buf.extend_from_slice("\r\n".as_bytes());
        buf.extend_from_slice(payload.as_bytes());

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap().unwrap(), Frame { content });
        assert_eq!(buf.len(), 0);

        let result = decoder.decode(&mut buf);

        assert_eq!(result.unwrap(), None);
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
    use tokio_util::{bytes::BytesMut, codec::Decoder};

    use super::DapCodec;

    /// The pieces of `decoding_does_not_panic`'s input.
    const DECODER_TOKENS: &[&[u8]] = &[
        b"Content-Length: 2",
        b"\r\n",
        b"\n",
        b"\r",
        b"{}",
        b"x",
        b"\xff",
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
            let mut buf = BytesMut::new();
            let mut decoded = Vec::new();
            let mut rest = &stream[..];
            for size in chunk_sizes.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (chunk, tail) = rest.split_at((*size).min(rest.len()));
                rest = tail;
                buf.extend_from_slice(chunk);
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
            let mut buf = BytesMut::from(&stream[..]);
            let mut decoded = Vec::new();
            while let Some(frame) = decoder.decode(&mut buf).unwrap() {
                decoded.push(frame.content);
            }

            prop_assert_eq!(decoded, expected);
        }

        /// Headers with small lengths, broken line ends and invalid UTF-8 do not panic the
        /// decoder. It may return an error, and it keeps decoding after one, as the server does.
        #[test]
        fn decoding_does_not_panic(
            tokens in prop::collection::vec(prop::sample::select(DECODER_TOKENS), 0..16),
        ) {
            let mut decoder = DapCodec::<Value>::new();
            let mut buf = BytesMut::from(&tokens.concat()[..]);
            while !matches!(decoder.decode(&mut buf), Ok(None)) {}
        }
    }
}
