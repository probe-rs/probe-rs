use std::marker::PhantomData;

use serde::{Deserialize, Serialize};

use super::dap::dap_types::{Event, Request, Response};

pub mod decoder;
pub mod encoder;

pub(crate) struct DapCodec<T: Serialize + for<'a> Deserialize<'a>> {
    state: DecodeState,
    _pd: PhantomData<T>,
}

/// The part of a frame that the decoder reads next.
enum DecodeState {
    /// Header lines, with the `Content-Length` read so far.
    Header { length: Option<usize> },
    /// The content, after the header.
    Content { length: usize },
}

impl<T: Serialize + for<'a> Deserialize<'a> + PartialEq> DapCodec<T> {
    pub(crate) fn new() -> Self {
        Self {
            state: DecodeState::Header { length: None },
            _pd: PhantomData,
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Frame<T: PartialEq> {
    pub content: T,
}

impl<T: PartialEq> Frame<T> {
    pub(crate) fn new(content: T) -> Self {
        Self { content }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Message {
    Request(Request),
    Response(Response),
    Event(Event),
}

impl Message {
    pub(crate) fn kind(&self) -> MessageKind {
        match self {
            Message::Request(_) => MessageKind::Request,
            Message::Response(_) => MessageKind::Response,
            Message::Event(_) => MessageKind::Event,
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum MessageKind {
    Request,
    Response,
    Event,
}

impl From<Event> for Message {
    fn from(value: Event) -> Self {
        Self::Event(value)
    }
}

impl From<Response> for Message {
    fn from(value: Response) -> Self {
        Self::Response(value)
    }
}

impl From<Request> for Message {
    fn from(value: Request) -> Self {
        Self::Request(value)
    }
}
