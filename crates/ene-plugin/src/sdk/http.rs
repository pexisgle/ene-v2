//! Read a host-brokered HTTP response without buffering the entire stream.
use crate::{Failure, HttpChunk, HttpRequest, http_close, http_open, http_read};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::de::DeserializeOwned;
use std::io::{self, Cursor, Read};

/// Reads through the broker and closes an unfinished HTTP response when dropped.
pub struct HttpReader {
    status: u16,
    handle: Option<String>,
    buffer: Cursor<Vec<u8>>,
}

impl std::fmt::Debug for HttpReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpReader")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl HttpReader {
    /// Send the request. Inspect the status or call `ensure_success` before reading.
    pub fn open(mut request: HttpRequest) -> Result<Self, Failure> {
        request.stream = true;
        let chunk = http_open(request)?;
        let mut reader = Self {
            status: chunk.status,
            handle: (!chunk.done).then(|| chunk.handle.clone()),
            buffer: Cursor::new(Vec::new()),
        };
        reader.install(chunk)?;
        Ok(reader)
    }

    /// HTTP status of this response.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Require a successful HTTP status without including a private body or URL.
    pub fn ensure_success(&self) -> Result<(), Failure> {
        match self.status {
            200..=299 => Ok(()),
            _ => Err(Failure::new("http_status_error")),
        }
    }

    fn install(&mut self, chunk: HttpChunk) -> Result<(), Failure> {
        if chunk.status != self.status || self.handle.as_ref().is_some_and(|h| h != &chunk.handle) {
            return Err(Failure::new("invalid_http_chunk"));
        }
        if chunk.done {
            self.handle = None;
        }
        self.buffer = Cursor::new(
            STANDARD
                .decode(chunk.data_base64)
                .map_err(|_| Failure::new("invalid_http_chunk"))?,
        );
        Ok(())
    }
}

impl Read for HttpReader {
    fn read(&mut self, destination: &mut [u8]) -> io::Result<usize> {
        if destination.is_empty() {
            return Ok(0);
        }
        loop {
            let count = self.buffer.read(destination)?;
            if count != 0 {
                return Ok(count);
            }
            let Some(handle) = &self.handle else {
                return Ok(0);
            };
            let chunk = http_read(handle.clone()).map_err(io::Error::other)?;
            self.install(chunk).map_err(io::Error::other)?;
        }
    }
}

impl Drop for HttpReader {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _closed = http_close(handle);
        }
    }
}

/// Decode a successful JSON response. The broker enforces the configured body budget.
pub fn http_json<T: DeserializeOwned>(request: HttpRequest) -> Result<T, Failure> {
    let reader = HttpReader::open(request)?;
    reader.ensure_success()?;
    serde_json::from_reader(io::BufReader::new(reader))
        .map_err(|_| Failure::new("invalid_json_response"))
}
