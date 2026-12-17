//! Request testing is confined to a separately named, explicitly trusted test executable.
use super::{CLI_BATCH_ARG, CLI_TEST_BINARY_ARG, print_json, usage, with_shutdown_signals};
use crate::{
	BuildError,
	contract::{
		MAX_TEST_BATCH_BYTES, MAX_TEST_REPORT_BYTES, TEST_BATCH_FILE, TEST_REPORT_FILE,
		TEST_SERVICE_ARG, TEST_SERVICE_FORMAT_VERSION,
	},
};
use primitives_rs::fs::{
	Dir, Durability, Permissions, RelativePath, UnixMode, WriteMode, WriteOptions,
};
use primitives_rs::io::bounded_reads::{ReadOptions, read_to_end};
use std::{
	ffi::{OsStr, OsString},
	path::Path,
	time::Duration,
};
use vorma_contract::testing::{CapturedBody, RequestOutcome, TestBatch, TestReport};

fn read_file(path: &Path, max_size: usize) -> Result<Vec<u8>, BuildError> {
	let mut file = std::fs::File::open(path).map_err(|error| BuildError::io(path, error))?;
	let mut bytes = Vec::new();
	read_to_end(&mut file, &mut bytes, ReadOptions { max_size })
		.map_err(|error| BuildError::RequestTest(error.to_string()))?;
	Ok(bytes)
}

fn parse_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, BuildError> {
	serde_json::from_slice(bytes).map_err(|error| {
		BuildError::RequestTest(format!(
			"invalid JSON document at line {}, column {}",
			error.line(),
			error.column()
		))
	})
}

fn read_report(path: &Path) -> Result<TestReport, BuildError> {
	let report: TestReport = parse_json(&read_file(path, MAX_TEST_REPORT_BYTES)?)?;
	if report.format_version != TEST_SERVICE_FORMAT_VERSION || report.outcomes.is_empty() {
		return Err(BuildError::RequestTest(
			"incompatible or empty report".into(),
		));
	}
	Ok(report)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Comparison {
	format_version: u32,
	differing_requests: Vec<usize>,
}

pub(super) fn compare(args: Vec<OsString>) -> Result<(), BuildError> {
	let [left, right] = args.as_slice() else {
		return Err(BuildError::InvalidConfig(usage()));
	};
	let left = read_report(Path::new(left))?;
	let right = read_report(Path::new(right))?;
	print_json(&Comparison {
		format_version: TEST_SERVICE_FORMAT_VERSION,
		differing_requests: left.differing_requests(&right),
	})
}

fn unconfirmed(reason: impl std::fmt::Display) -> BuildError {
	BuildError::RequestTest(format!(
		"{reason}. Request effects may have occurred. No requests were replayed"
	))
}

fn private_request(bytes: &[u8]) -> Result<tempfile::TempDir, BuildError> {
	let builder = &mut tempfile::Builder::new();
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		builder.permissions(std::fs::Permissions::from_mode(UnixMode::OWNER_ALL.bits()));
	}
	let unavailable = |error: std::io::Error| {
		BuildError::RequestTest(format!(
			"could not prepare private batch: {error}. No requests dispatched"
		))
	};
	let private = builder.tempdir().map_err(unavailable)?;
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let permissions = private
			.path()
			.metadata()
			.map_err(unavailable)?
			.permissions();
		if permissions.mode() & 0o777 != UnixMode::OWNER_ALL.bits() {
			return Err(unavailable(std::io::Error::other(
				"owner-only directory permissions unavailable",
			)));
		}
	}
	let dir = Dir::open(private.path()).map_err(unavailable)?;
	dir.write_file_atomically(
		&RelativePath::new(TEST_BATCH_FILE).expect("batch file name"),
		bytes,
		WriteOptions {
			permissions: Permissions::Unix(UnixMode::OWNER_READ_WRITE),
			mode: WriteMode::CreateNew,
			durability: Durability::None,
		},
	)
	.map_err(|error| unavailable(std::io::Error::other(error)))?;
	Ok(private)
}

pub(super) async fn request(args: Vec<OsString>) -> Result<(), BuildError> {
	let [first, a, second, b] = args.as_slice() else {
		return Err(BuildError::InvalidConfig(usage()));
	};
	let (test_binary, input) = match (first.to_str(), second.to_str()) {
		(Some(CLI_TEST_BINARY_ARG), Some(CLI_BATCH_ARG)) => (a, b),
		(Some(CLI_BATCH_ARG), Some(CLI_TEST_BINARY_ARG)) => (b, a),
		_ => return Err(BuildError::InvalidConfig(usage())),
	};
	let test_binary = Path::new(test_binary);
	let input = Path::new(input);
	let bytes = read_file(input, MAX_TEST_BATCH_BYTES)?;
	let batch: TestBatch = parse_json(&bytes)?;
	if batch.format_version != TEST_SERVICE_FORMAT_VERSION || batch.requests.is_empty() {
		return Err(BuildError::RequestTest(
			"incompatible or empty batch. No requests dispatched".into(),
		));
	}
	// Forward the exact validated snapshot. Re-encoding omitted defaults could
	// otherwise push a valid input past the test service's byte limit.
	let private = private_request(&bytes)?;
	drop(bytes);
	let request = private.path().join(TEST_BATCH_FILE);
	let report = private.path().join(TEST_REPORT_FILE);
	let timeout = Duration::from_millis(batch.process_timeout_millis.get().into());
	eprintln!(
		"Executing trusted test service. Real handlers can have external effects, and requested output can contain secrets."
	);
	with_shutdown_signals(|cancel| async move {
		let args = [
			OsStr::new(TEST_SERVICE_ARG),
			request.as_os_str(),
			report.as_os_str(),
		];
		let operation = crate::process::run_private_operation(test_binary, &args, &cancel);
		tokio::pin!(operation);
		tokio::select! {
			outcome=&mut operation=>outcome.map_err(unconfirmed)?,
			_=tokio::time::sleep(timeout)=>{
				cancel.cancel();
				if let Err(error)=operation.await && !matches!(error,BuildError::Interrupted){
					return Err(unconfirmed(error))
				}
				return Err(unconfirmed("test process timed out"))
			}
		};
		let result = read_report(&report).map_err(unconfirmed)?;
		if result.outcomes.len() != batch.requests.len() {
			return Err(unconfirmed("wrong number of test outcomes"));
		}
		for (outcome, request) in result.outcomes.iter().zip(&batch.requests) {
			if let RequestOutcome::Response { headers, body, .. } = outcome
				&& (headers.keys().any(|name| {
					!request
						.capture
						.header_names
						.iter()
						.any(|allowed| allowed.eq_ignore_ascii_case(name))
				}) || (!request.capture.include_body && !matches!(body, CapturedBody::Omitted)))
			{
				return Err(unconfirmed(
					"test service returned unrequested application data",
				));
			}
		}
		print_json(&result).map_err(unconfirmed)?;
		if !result.outcomes.iter().all(RequestOutcome::finished) {
			if result
				.outcomes
				.iter()
				.all(|outcome| matches!(outcome, RequestOutcome::NotDispatched { .. }))
			{
				return Err(BuildError::RequestTest(
					"no requests dispatched. See the structured report".into(),
				));
			}
			return Err(unconfirmed(
				"test batch incomplete. See the structured report",
			));
		}
		Ok(())
	})
	.await
}
