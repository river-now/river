//! Reads that distinguish complete input from input that exceeds a byte limit.
//!
//! The limit applies to the final destination length, including existing bytes.
//! At the limit, a one-byte read distinguishes EOF from overflow. An overflow
//! consumes that extra byte without appending it. Earlier bytes remain available
//! in the destination after any failure.
//!
//! ```
//! use primitives_rs::io::bounded_reads::{read_to_end, ReadOptions};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut source = &b"hello"[..];
//! let mut bytes = Vec::new();
//! read_to_end(&mut source, &mut bytes, ReadOptions { max_size: 5 })?;
//! assert_eq!(bytes, b"hello");
//! # Ok(())
//! # }
//! ```

use std::{fmt, io};

/// Limits for a read into an application-owned byte buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadOptions {
	/// Maximum final destination length, in bytes. Zero permits only empty input.
	pub max_size: usize,
}

/// A bounded read failed. Previously appended bytes remain in the destination.
#[derive(Debug)]
pub enum ReadError {
	/// The destination or remaining input exceeds the configured byte limit.
	LimitExceeded {
		/// The configured maximum destination length.
		max: usize,
	},
	/// The destination could not reserve memory before the next read.
	AllocationFailed,
	/// The reader failed for a reason other than interruption.
	Io(io::Error),
}
impl fmt::Display for ReadError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::LimitExceeded { max } => write!(f, "input exceeds {max} bytes"),
			Self::AllocationFailed => f.write_str("read buffer allocation failed"),
			Self::Io(error) => error.fmt(f),
		}
	}
}
impl std::error::Error for ReadError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			_ => None,
		}
	}
}

const READ_CHUNK_SIZE: usize = 8192;

/// Appends input through EOF and returns the number of appended bytes.
///
/// Interrupted reads are retried. At the limit this operation still reads one
/// byte, so an exact-limit input must reach EOF before this operation succeeds.
/// An initially oversized destination fails without reading or changing it.
pub fn read_to_end<R: io::Read + ?Sized>(
	reader: &mut R,
	output: &mut Vec<u8>,
	options: ReadOptions,
) -> Result<usize, ReadError> {
	let initial_size = output.len();
	let mut chunk = [0; READ_CHUNK_SIZE];
	loop {
		let step = prepare_read(output, options)?;
		let read_len = step.read_len();
		let count = match reader.read(&mut chunk[..read_len]) {
			Ok(0) => return Ok(output.len() - initial_size),
			Ok(count) => count,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
			Err(error) => return Err(ReadError::Io(error)),
		};
		apply_read(output, &chunk, read_len, count, step, options)?;
	}
}

/// Appends Tokio asynchronous input with the same semantics as [`read_to_end`].
///
/// Cancelling the future retains bytes already appended to the destination.
/// Even immediately ready reads and repeated interruptions yield periodically.
/// The function creates no tasks or timeouts; callers control its lifetime.
#[cfg(feature = "io-async")]
pub async fn read_to_end_async<R: tokio::io::AsyncRead + Unpin + ?Sized>(
	reader: &mut R,
	output: &mut Vec<u8>,
	options: ReadOptions,
) -> Result<usize, ReadError> {
	use std::{future::poll_fn, pin::Pin, task::Poll};
	use tokio::io::ReadBuf;
	let initial_size = output.len();
	let remaining = options
		.max_size
		.checked_sub(initial_size)
		.ok_or(ReadError::LimitExceeded {
			max: options.max_size,
		})?;
	let chunk_len = remaining.clamp(1, READ_CHUNK_SIZE);
	let mut chunk = Vec::new();
	chunk
		.try_reserve_exact(chunk_len)
		.map_err(|_| ReadError::AllocationFailed)?;
	chunk.resize(chunk_len, 0);
	// Bound each poll even for readers that do not cooperate with Tokio's
	// scheduler. A full poll copies at most 256 KiB.
	const READS_PER_POLL: usize = 32;
	poll_fn(|cx| {
		for _ in 0..READS_PER_POLL {
			let step = prepare_read(output, options)?;
			let read_len = step.read_len();
			let mut buffer = ReadBuf::new(&mut chunk[..read_len]);
			match std::task::ready!(Pin::new(&mut *reader).poll_read(cx, &mut buffer)) {
				Ok(()) if buffer.filled().is_empty() => {
					return Poll::Ready(Ok(output.len() - initial_size));
				}
				Ok(()) => apply_read(
					output,
					buffer.filled(),
					read_len,
					buffer.filled().len(),
					step,
					options,
				)?,
				Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
				Err(error) => return Poll::Ready(Err(ReadError::Io(error))),
			}
		}
		cx.waker().wake_by_ref();
		Poll::Pending
	})
	.await
}

#[derive(Clone, Copy)]
enum ReadStep {
	Fill(usize),
	ProbeOverflow,
}

impl ReadStep {
	fn read_len(self) -> usize {
		match self {
			Self::Fill(available) => available,
			Self::ProbeOverflow => 1,
		}
	}
}

fn prepare_read(output: &mut Vec<u8>, options: ReadOptions) -> Result<ReadStep, ReadError> {
	let remaining = options
		.max_size
		.checked_sub(output.len())
		.ok_or(ReadError::LimitExceeded {
			max: options.max_size,
		})?;
	if remaining == 0 {
		return Ok(ReadStep::ProbeOverflow);
	}
	let available = remaining.min(READ_CHUNK_SIZE);
	if output.capacity() - output.len() < available {
		let doubled = output
			.capacity()
			.saturating_mul(2)
			.max(output.len() + available)
			.min(options.max_size);
		if output.try_reserve_exact(doubled - output.len()).is_err() {
			output
				.try_reserve_exact(available)
				.map_err(|_| ReadError::AllocationFailed)?;
		}
	}
	Ok(ReadStep::Fill(available))
}

fn apply_read(
	output: &mut Vec<u8>,
	chunk: &[u8],
	read_len: usize,
	count: usize,
	step: ReadStep,
	options: ReadOptions,
) -> Result<(), ReadError> {
	if count > read_len {
		return Err(ReadError::Io(io::Error::new(
			io::ErrorKind::InvalidData,
			"reader returned more bytes than the provided buffer length",
		)));
	}
	match step {
		ReadStep::ProbeOverflow => Err(ReadError::LimitExceeded {
			max: options.max_size,
		}),
		ReadStep::Fill(_) => {
			output.extend_from_slice(&chunk[..count]);
			Ok(())
		}
	}
}
