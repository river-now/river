//! Streaming multipart delimiters and part headers.

use bytes::{Buf, Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use http::HeaderValue;
use memchr::memmem;
use std::pin::Pin;

use super::multipart::{BoxError, FormDecodeError};
use super::{FormLimit, FormLimitExceeded};

/// Maximum byte length of one part's header section, including its terminating `\r\n\r\n`.
pub(super) const MAX_PART_HEADER_BYTES: usize = 16 * 1024;
/// Maximum number of header fields in one multipart part.
pub(super) const MAX_PART_HEADERS: usize = 32;
/// Maximum byte length of optional whitespace padding on one boundary delimiter line.
pub(super) const MAX_DELIMITER_PADDING_BYTES: usize = 16 * 1024;

pub(super) struct PartHeaders {
	pub(super) disposition: HeaderValue,
	pub(super) content_type: Option<HeaderValue>,
}

enum Phase {
	Preamble,
	Headers,
	Content,
	Epilogue,
}

pub(super) struct MultipartReader<S> {
	stream: futures_util::stream::Fuse<Pin<Box<S>>>,
	pending: Bytes,
	buffer: BytesMut,
	delimiter: Vec<u8>,
	phase: Phase,
	remaining: usize,
	max_size: usize,
}

impl<S, E> MultipartReader<S>
where
	S: Stream<Item = Result<Bytes, E>>,
	E: Into<BoxError>,
{
	pub(super) fn new(stream: S, boundary: &str, max_size: usize) -> Self {
		Self {
			stream: Box::pin(stream).fuse(),
			pending: Bytes::new(),
			// The first delimiter may start at byte zero or after a preamble line.
			buffer: BytesMut::from(&b"\r\n"[..]),
			delimiter: format!("\r\n--{boundary}").into_bytes(),
			phase: Phase::Preamble,
			remaining: max_size,
			max_size,
		}
	}

	async fn read_more(&mut self) -> Result<bool, FormDecodeError> {
		loop {
			tokio::task::consume_budget().await;
			if !self.pending.is_empty() {
				break;
			}
			let Some(chunk) = self.stream.next().await else {
				return Ok(false);
			};
			self.pending = chunk.map_err(|e| FormDecodeError::BodyRead(e.into()))?;
			self.remaining =
				self.remaining
					.checked_sub(self.pending.len())
					.ok_or(FormLimitExceeded {
						resource: FormLimit::InputSize,
						max: self.max_size,
					})?;
		}
		let len = self.pending.len().min(16 * 1024);
		self.buffer.extend_from_slice(&self.pending.split_to(len));
		Ok(true)
	}

	pub(super) async fn next_headers(&mut self) -> Result<Option<PartHeaders>, FormDecodeError> {
		if matches!(self.phase, Phase::Preamble) {
			while self.next_chunk().await?.is_some() {}
		}
		match self.phase {
			Phase::Epilogue => {
				self.buffer.clear();
				while self.read_more().await? {
					self.buffer.clear();
				}
				return Ok(None);
			}
			Phase::Headers => {}
			Phase::Content | Phase::Preamble => unreachable!("read the preceding part first"),
		}

		while self.buffer.len() < 2 {
			if !self.read_more().await? {
				return Err(FormDecodeError::MalformedMultipart);
			}
		}
		if self.buffer.starts_with(b"\r\n") {
			return Err(FormDecodeError::MalformedMultipart);
		}

		let mut offset = 0;
		loop {
			if let Some(i) = memmem::find(&self.buffer[offset..], b"\r\n\r\n") {
				let end = offset + i + 4;
				if end > MAX_PART_HEADER_BYTES {
					return Err(FormDecodeError::MalformedMultipart);
				}
				let headers = parse_headers(&self.buffer[..end])?;
				self.buffer.advance(end);
				self.phase = Phase::Content;
				return Ok(Some(headers));
			}
			if self.buffer.len() >= MAX_PART_HEADER_BYTES {
				return Err(FormDecodeError::MalformedMultipart);
			}
			offset = self.buffer.len().saturating_sub(3);
			if !self.read_more().await? {
				return Err(FormDecodeError::MalformedMultipart);
			}
		}
	}

	pub(super) async fn next_chunk(&mut self) -> Result<Option<Bytes>, FormDecodeError> {
		debug_assert!(matches!(self.phase, Phase::Content | Phase::Preamble));
		loop {
			let available = match memmem::find(&self.buffer, &self.delimiter) {
				Some(0) => {
					if let Some((len, next)) = self.delimiter_line().await? {
						self.buffer.advance(len);
						self.phase = next;
						return Ok(None);
					}
					self.delimiter.len()
				}
				Some(i) => i,
				None => self.buffer.len().saturating_sub(self.delimiter.len() - 1),
			};
			if available > 0 {
				return Ok(Some(self.buffer.split_to(available).freeze()));
			}
			if !self.read_more().await? {
				return Err(FormDecodeError::MalformedMultipart);
			}
		}
	}

	// A delimiter line may end in spaces and tabs. A closing delimiter can
	// also end at EOF. Other suffixes are part of the payload.
	async fn delimiter_line(&mut self) -> Result<Option<(usize, Phase)>, FormDecodeError> {
		let mut pos = self.delimiter.len();
		while self.buffer.len() < pos + 2 {
			if !self.read_more().await? {
				return Ok(None);
			}
		}
		let closing = self.buffer[pos..].starts_with(b"--");
		if closing {
			pos += 2;
		}
		let padding_start = pos;
		loop {
			while matches!(self.buffer.get(pos), Some(b' ' | b'\t')) {
				pos += 1;
				if pos - padding_start > MAX_DELIMITER_PADDING_BYTES {
					return Err(FormDecodeError::MalformedMultipart);
				}
			}
			match self.buffer.get(pos..) {
				Some([b'\r', b'\n', ..]) => {
					return Ok(Some((
						pos + 2,
						if closing {
							Phase::Epilogue
						} else {
							Phase::Headers
						},
					)));
				}
				Some([] | [b'\r']) => {
					if !self.read_more().await? {
						return Ok(
							(closing && pos == self.buffer.len()).then_some((pos, Phase::Epilogue))
						);
					}
				}
				_ => return Ok(None),
			}
		}
	}
}

fn parse_headers(bytes: &[u8]) -> Result<PartHeaders, FormDecodeError> {
	let mut slots = [httparse::EMPTY_HEADER; MAX_PART_HEADERS];
	let httparse::Status::Complete((consumed, lines)) = httparse::parse_headers(bytes, &mut slots)
		.map_err(|_| FormDecodeError::MalformedMultipart)?
	else {
		return Err(FormDecodeError::MalformedMultipart);
	};
	if consumed != bytes.len() {
		return Err(FormDecodeError::MalformedMultipart);
	}
	let mut disposition = None;
	let mut content_type = None;
	for line in lines {
		let slot = if line
			.name
			.eq_ignore_ascii_case(http::header::CONTENT_DISPOSITION.as_str())
		{
			&mut disposition
		} else if line
			.name
			.eq_ignore_ascii_case(http::header::CONTENT_TYPE.as_str())
		{
			&mut content_type
		} else {
			continue;
		};
		if slot.is_some() {
			return Err(FormDecodeError::MalformedMultipart);
		}
		*slot = Some(
			HeaderValue::from_bytes(line.value).map_err(|_| FormDecodeError::MalformedMultipart)?,
		);
	}
	Ok(PartHeaders {
		disposition: disposition.ok_or(FormDecodeError::MalformedMultipart)?,
		content_type,
	})
}
