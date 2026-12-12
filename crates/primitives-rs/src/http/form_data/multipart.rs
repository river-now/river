use std::error::Error;
use std::io;
use std::path::PathBuf;

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use tempfile::{NamedTempFile, TempPath};
use tokio::io::AsyncWriteExt;

use super::content_type::FormEncoding;
use super::framing::MultipartReader;
use super::{
	FormContentType, FormData, FormEntry, FormLimit, FormLimitExceeded, FormLimits, FormValue,
	check_limit,
};

pub(super) type BoxError = Box<dyn Error + Send + Sync>;

/// Limits and upload storage for decoding one request body.
#[derive(Clone, Debug)]
pub struct FormDecodeConfig {
	/// Bounds for encoded input, part count, text values, and files.
	pub limits: FormLimits,
	/// Directory for temporary uploads. `None` uses the OS temporary directory.
	/// Submitted filenames never determine filesystem paths.
	pub upload_dir: Option<PathBuf>,
}

/// One uploaded file with automatic temporary-file cleanup.
///
/// The decoder closes the temporary file after it writes the contents, so an
/// uploaded file holds no open file descriptor. Open `temp_path` to read the
/// contents. Dropping this value deletes its file. Moving it transfers
/// ownership, and `temp_path.persist(path)` retains the file by renaming it.
/// Deserialization transfers the file from [`FormData::into_deserialized`]. An
/// empty browser file input can submit an empty filename and a zero-byte file.
/// Both are preserved.
#[derive(Debug)]
pub struct UploadedFile {
	/// The submitted filename. Treat it as untrusted display metadata, not a path.
	pub file_name: String,
	/// The parsed part content type, when present and well-formed. This does not
	/// verify the uploaded contents.
	pub content_type: Option<String>,
	/// The original number of bytes in the submitted file contents.
	pub received_size: usize,
	/// The path of the closed temporary file. Dropping it deletes the file.
	pub temp_path: TempPath,
}

#[cfg(feature = "tsgen")]
impl crate::tsgen::TsGen for UploadedFile {
	fn type_ref() -> crate::tsgen::TypeRef {
		crate::tsgen::TypeRef::Blob
	}
}

/// Why decoding a form body failed.
///
/// Parser errors contain no submitted names or values. Body and storage errors
/// retain their original causes for callers that need to classify failures.
#[derive(Debug)]
pub enum FormDecodeError {
	/// Multipart syntax is invalid, or a part has no field name.
	MalformedMultipart,
	/// An explicit input, part-count, text, or file limit was exceeded.
	LimitExceeded(FormLimitExceeded),
	/// Reading the input stream failed.
	BodyRead(BoxError),
	/// Creating or writing an upload's temporary file failed.
	Storage(io::Error),
}
impl std::fmt::Display for FormDecodeError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::MalformedMultipart => f.write_str("malformed multipart form body"),
			Self::LimitExceeded(error) => error.fmt(f),
			Self::BodyRead(_) => f.write_str("could not read the form body"),
			Self::Storage(_) => f.write_str("could not store an uploaded file"),
		}
	}
}
impl Error for FormDecodeError {
	fn source(&self) -> Option<&(dyn Error + 'static)> {
		match self {
			Self::LimitExceeded(error) => Some(error),
			Self::BodyRead(error) => Some(&**error),
			Self::Storage(error) => Some(error),
			Self::MalformedMultipart => None,
		}
	}
}
impl From<FormLimitExceeded> for FormDecodeError {
	fn from(error: FormLimitExceeded) -> Self {
		Self::LimitExceeded(error)
	}
}

/// Decodes URL-encoded or multipart form data from a byte stream on Tokio.
///
/// File parts stream to temporary files. Text values remain in memory. A part
/// is a file when its Content-Disposition has a `filename` or `filename*`
/// parameter, with the parameter name compared without regard to ASCII case,
/// even when the parameter's value is not valid UTF-8; other parts are text. A
/// file's name is its `filename` value. Invalid UTF-8 in that value becomes
/// U+FFFD, and a part with only a `filename*` parameter has an empty file name
/// because RFC 7578 forbids `filename*` in form data. Separate parts can have
/// empty or repeated field names. The decoder preserves their submission order.
/// Each part requires one Content-Disposition header with the `form-data`
/// disposition type, one `name` parameter, at most one `filename` parameter,
/// and at most one `filename*` parameter. Each part permits at most one
/// Content-Type header and at most 32 headers in total.
///
/// Multipart text uses its `charset` parameter as an Encoding Standard label
/// and UTF-8 when the parameter is absent. An unknown label makes the body
/// invalid. Decoding does not interpret a byte order mark, and invalid
/// sequences become U+FFFD.
///
/// Each file part creates one temporary file, which the decoder closes after
/// writing its contents. Only `limits.max_parts` and `limits.max_size` bound the
/// number of temporary files. Without `max_parts`, a file part with an empty
/// name, an empty filename, and empty contents takes fewer than 50 bytes of
/// input under a one-byte boundary, so a 1 MiB `max_size` permits more than
/// 20,000 temporary files in one form.
///
/// The complete stream is counted, including a multipart epilogue after the
/// closing boundary. The decoder stops at the first error. Dropping its future
/// cancels reading and drops any uploads. File creation already running on
/// Tokio's blocking pool finishes independently and drops its result.
///
/// The decoder limits parser read-ahead to chunks of 16 KiB, limits each
/// part's header section to 16 KiB and 32 header fields, and limits boundary
/// delimiter transport padding to 16 KiB, independent of `limits.max_size`.
/// File and text limits apply to part contents. Input chunks themselves are
/// allocated by the caller. Request deadlines belong to the host.
pub async fn decode_form_data<S, E>(
	content_type: FormContentType,
	body: S,
	config: FormDecodeConfig,
) -> Result<FormData, FormDecodeError>
where
	S: Stream<Item = Result<Bytes, E>> + Send,
	E: Into<BoxError>,
{
	match content_type.0 {
		FormEncoding::UrlEncoded => {
			let mut stream = std::pin::pin!(body);
			let mut bytes = BytesMut::new();
			while let Some(chunk) = stream.next().await {
				tokio::task::consume_budget().await;
				let chunk = chunk.map_err(|error| FormDecodeError::BodyRead(error.into()))?;
				check_limit(
					bytes.len().saturating_add(chunk.len()),
					Some(config.limits.max_size),
					FormLimit::InputSize,
				)?;
				bytes.extend_from_slice(&chunk);
			}
			Ok(FormData::parse_url_encoded(&bytes, config.limits)?)
		}
		FormEncoding::Multipart { boundary } => {
			let reader = MultipartReader::new(body, &boundary, config.limits.max_size);
			read_multipart(reader, &config).await
		}
	}
}

async fn read_multipart<S, E>(
	mut reader: MultipartReader<S>,
	config: &FormDecodeConfig,
) -> Result<FormData, FormDecodeError>
where
	S: Stream<Item = Result<Bytes, E>> + Send,
	E: Into<BoxError>,
{
	let mut entries = Vec::new();
	while let Some(headers) = reader.next_headers().await? {
		check_limit(
			entries.len() + 1,
			config.limits.max_parts,
			FormLimit::PartCount,
		)?;
		let part_content_type = headers
			.content_type
			.as_ref()
			.map(parse_part_content_type)
			.transpose()?;
		let PartDisposition { name, file_name } =
			parse_disposition(headers.disposition.as_bytes())?;
		let value = if let Some(file_name) = file_name {
			let content_type = part_content_type.map(|media_type| media_type.to_string());
			let (temp_path, received_size) = store_file(&mut reader, config).await?;
			FormValue::File(UploadedFile {
				file_name,
				content_type,
				received_size,
				temp_path,
			})
		} else {
			let encoding = match part_content_type.as_ref() {
				Some(media_type) => {
					let mut charsets = media_type
						.params()
						.iter()
						.filter(|param| param.name() == crate::contract::FORM_PART_CHARSET_PARAM);
					match (charsets.next(), charsets.next()) {
						(Some(charset), None) => {
							encoding_rs::Encoding::for_label(charset.value().as_bytes())
								.ok_or(FormDecodeError::MalformedMultipart)?
						}
						(Some(_), Some(_)) => return Err(FormDecodeError::MalformedMultipart),
						(None, _) => encoding_rs::UTF_8,
					}
				}
				None => encoding_rs::UTF_8,
			};
			let mut decoder = encoding.new_decoder_without_bom_handling();
			let mut text = String::new();
			let mut scratch = String::with_capacity(1024);
			let mut raw_bytes = 0usize;
			while let Some(chunk) = reader.next_chunk().await? {
				raw_bytes = raw_bytes.saturating_add(chunk.len());
				check_limit(raw_bytes, config.limits.max_text_size, FormLimit::TextSize)?;
				decode_text_chunk(
					&mut decoder,
					&chunk,
					false,
					&mut scratch,
					&mut text,
					config.limits.max_text_size,
				)?;
			}
			decode_text_chunk(
				&mut decoder,
				&[],
				true,
				&mut scratch,
				&mut text,
				config.limits.max_text_size,
			)?;
			FormValue::Text(text)
		};
		entries.push(FormEntry { name, value });
	}
	Ok(FormData { entries })
}

fn parse_part_content_type(
	value: &http::HeaderValue,
) -> Result<crate::http::media_types::MediaType, FormDecodeError> {
	let text = value
		.to_str()
		.map_err(|_| FormDecodeError::MalformedMultipart)?;
	crate::http::media_types::MediaType::parse(text)
		.map_err(|_| FormDecodeError::MalformedMultipart)
}

fn decode_text_chunk(
	decoder: &mut encoding_rs::Decoder,
	input: &[u8],
	last: bool,
	scratch: &mut String,
	output: &mut String,
	max_text_size: Option<usize>,
) -> Result<(), FormDecodeError> {
	let mut offset = 0;
	loop {
		scratch.clear();
		let (result, read, _) = decoder.decode_to_string(&input[offset..], scratch, last);
		offset += read;
		check_limit(
			output.len().saturating_add(scratch.len()),
			max_text_size,
			FormLimit::TextSize,
		)?;
		output.push_str(scratch);
		if matches!(result, encoding_rs::CoderResult::InputEmpty) {
			return Ok(());
		}
	}
}

struct PartDisposition {
	name: String,
	file_name: Option<String>,
}

fn parse_disposition(disposition: &[u8]) -> Result<PartDisposition, FormDecodeError> {
	let (disposition_type, mut rest) = match memchr::memchr(b';', disposition) {
		Some(separator) => (&disposition[..separator], &disposition[separator..]),
		None => (disposition, &[][..]),
	};
	if !trim_ows_bytes(disposition_type)
		.eq_ignore_ascii_case(crate::contract::FORM_DISPOSITION_TYPE_FORM_DATA)
	{
		return Err(FormDecodeError::MalformedMultipart);
	}
	let mut name = None;
	let mut file_name = None;
	let mut extended_file_name = false;
	while let Some(after_separator) = rest.strip_prefix(b";") {
		let segment = trim_leading_ows_bytes(after_separator);
		if segment.is_empty() || segment.starts_with(b";") {
			rest = segment;
			continue;
		}
		let Some(eq_or_semi) = memchr::memchr2(b'=', b';', segment) else {
			return Err(FormDecodeError::MalformedMultipart);
		};
		if segment[eq_or_semi] != b'=' {
			return Err(FormDecodeError::MalformedMultipart);
		}
		let parameter = &segment[..eq_or_semi];
		if parameter.is_empty() || !parameter.iter().copied().all(is_http_token_byte) {
			return Err(FormDecodeError::MalformedMultipart);
		}
		let value_start = &segment[eq_or_semi + 1..];
		let value = if let [b'"', quoted @ ..] = value_start {
			let mut chars = quoted.iter().enumerate();
			let end = loop {
				match chars.next() {
					Some((end, b'"')) => break end,
					Some((_, b'\\')) => {
						chars.next();
					}
					Some(_) => {}
					None => return Err(FormDecodeError::MalformedMultipart),
				}
			};
			let trailing = trim_leading_ows_bytes(&quoted[end + 1..]);
			if !trailing.is_empty() && !trailing.starts_with(b";") {
				return Err(FormDecodeError::MalformedMultipart);
			}
			rest = trailing;
			DispositionValue::Quoted(&quoted[..end])
		} else {
			let end = memchr::memchr(b';', value_start).unwrap_or(value_start.len());
			let raw_value = trim_trailing_ows_bytes(&value_start[..end]);
			if raw_value.is_empty()
				|| raw_value
					.iter()
					.any(|byte| matches!(byte, b' ' | b'\t' | b'"' | b'\\' | 0x00..=0x1f | 0x7f))
			{
				return Err(FormDecodeError::MalformedMultipart);
			}
			rest = &value_start[end..];
			DispositionValue::Unquoted(raw_value)
		};

		if parameter.eq_ignore_ascii_case(crate::contract::FORM_DISPOSITION_PARAM_NAME) {
			if name.is_some() {
				return Err(FormDecodeError::MalformedMultipart);
			}
			name = Some(value.field_name()?);
		} else if parameter.eq_ignore_ascii_case(crate::contract::FORM_DISPOSITION_PARAM_FILENAME) {
			if file_name.is_some() {
				return Err(FormDecodeError::MalformedMultipart);
			}
			file_name = Some(value.file_name());
		} else if parameter
			.eq_ignore_ascii_case(crate::contract::FORM_DISPOSITION_PARAM_FILENAME_EXT)
		{
			if extended_file_name {
				return Err(FormDecodeError::MalformedMultipart);
			}
			extended_file_name = true;
		}
	}
	Ok(PartDisposition {
		name: name.ok_or(FormDecodeError::MalformedMultipart)?,
		file_name: file_name.or_else(|| extended_file_name.then(String::new)),
	})
}

enum DispositionValue<'a> {
	Quoted(&'a [u8]),
	Unquoted(&'a [u8]),
}

impl DispositionValue<'_> {
	fn field_name(self) -> Result<String, FormDecodeError> {
		match self {
			Self::Quoted(bytes) => String::from_utf8(unescape_quoted_quotes(bytes))
				.map_err(|_| FormDecodeError::MalformedMultipart),
			Self::Unquoted(bytes) => std::str::from_utf8(bytes)
				.map(str::to_owned)
				.map_err(|_| FormDecodeError::MalformedMultipart),
		}
	}

	fn file_name(self) -> String {
		match self {
			Self::Unquoted(bytes) => String::from_utf8_lossy(bytes).into_owned(),
			Self::Quoted(bytes) => {
				// RFC 7578 and WHATWG HTML preserve literal backslashes (such as Windows
				// path separators) while unescaping `\"` uniformly across case and order.
				String::from_utf8_lossy(&unescape_quoted_quotes(bytes)).into_owned()
			}
		}
	}
}

fn unescape_quoted_quotes(bytes: &[u8]) -> Vec<u8> {
	let mut unescaped = Vec::with_capacity(bytes.len());
	let mut index = 0;
	while index < bytes.len() {
		if bytes[index] == b'\\' && bytes.get(index + 1) == Some(&b'"') {
			unescaped.push(b'"');
			index += 2;
		} else {
			unescaped.push(bytes[index]);
			index += 1;
		}
	}
	unescaped
}

use crate::http::syntax::{
	is_http_token_byte, trim_leading_ows_bytes, trim_ows_bytes, trim_trailing_ows_bytes,
};

async fn store_file<S, E>(
	reader: &mut MultipartReader<S>,
	config: &FormDecodeConfig,
) -> Result<(TempPath, usize), FormDecodeError>
where
	S: Stream<Item = Result<Bytes, E>>,
	E: Into<BoxError>,
{
	let dir = config.upload_dir.clone();
	let (handle, temp_path) = tokio::task::spawn_blocking(move || {
		let temp_file = match dir {
			Some(dir) => NamedTempFile::new_in(dir)?,
			None => NamedTempFile::new()?,
		};
		Ok::<_, io::Error>(temp_file.into_parts())
	})
	.await
	.map_err(io::Error::other)
	.and_then(|created| created)
	.map_err(FormDecodeError::Storage)?;
	let mut handle = tokio::fs::File::from_std(handle);
	let mut size = 0usize;
	while let Some(chunk) = reader.next_chunk().await? {
		size = size.saturating_add(chunk.len());
		check_limit(size, config.limits.max_file_size, FormLimit::FileSize)?;
		handle
			.write_all(&chunk)
			.await
			.map_err(FormDecodeError::Storage)?;
	}
	handle.flush().await.map_err(FormDecodeError::Storage)?;
	// Closing the file here keeps a form's open descriptors independent of its
	// number of file parts.
	drop(handle.into_std().await);
	Ok((temp_path, size))
}
