//! Replaces `uploads.rs` in a build without the server.

/// No client can upload files.
#[derive(Clone)]
pub struct Uploads;

impl Uploads {
    pub fn new() -> Self {
        Self
    }

    pub fn contains(&self, _path: &str) -> bool {
        false
    }
}
