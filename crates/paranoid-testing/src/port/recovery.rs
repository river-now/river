//! Recovery of earlier harnesses' port reservations.

use super::{
	CreationTarget, HarnessRecord, HeldReservationFile, MAX_RESERVATION_TEXT_LEN, PortReservation,
	RecordedContainer, ReservationFile, reservation_file_name, reservation_port,
	write_recorded_container,
};
use crate::error::{PgTestHarnessError, PgTestHarnessPhase};
use std::fs::{File, Metadata, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read};
use std::path::Path;

/// A reservation file that no process holds locked: its harness left it, or its process ended.
///
/// The value holds the file's lock, so no other harness handles the same reservation at the
/// same time.
pub(crate) struct UnheldReservation {
	held: HeldReservationFile,
	record: ReservationRecord,
}

enum ReservationRecord {
	Empty,
	Harness(HarnessRecord),
	Associated(HarnessRecord),
	Unknown,
}

impl UnheldReservation {
	/// The record of the harness that held the reservation, when the reservation is the one
	/// of a PostgreSQL port.
	pub(crate) fn harness_record(&self) -> Option<&HarnessRecord> {
		match &self.record {
			ReservationRecord::Harness(record) => Some(record),
			_ => None,
		}
	}

	fn can_remove_without_harness(&self) -> Result<bool, PgTestHarnessError> {
		let associated = match &self.record {
			ReservationRecord::Unknown => return Ok(false),
			ReservationRecord::Empty | ReservationRecord::Harness(_) => return Ok(true),
			ReservationRecord::Associated(record) => record,
		};
		let port = associated.pg_port();
		let path = self.held.path.with_file_name(reservation_file_name(port));
		let read = || -> std::io::Result<bool> {
			let owner = self.held.file.metadata()?;
			let file = match open_candidate(&path, &owner, OpenOptions::new().read(true))? {
				Candidate::Missing => return Ok(true),
				Candidate::Ineligible => return Ok(false),
				Candidate::Open(file) => file,
			};
			let mut text = String::new();
			file.take(MAX_RESERVATION_TEXT_LEN)
				.read_to_string(&mut text)?;
			Ok(HarnessRecord::from_text(&text, port).is_some_and(|record| {
				record.identifier != associated.identifier || record.runtime != associated.runtime
			}))
		};
		read().map_err(|error| {
			file_error(
				"inspect the associated PostgreSQL reservation",
				&path,
				error,
			)
		})
	}

	pub(crate) fn is_associated(&self) -> bool {
		matches!(self.record, ReservationRecord::Associated(_))
	}

	/// Records that no container of `target` exists, after a removal by name that found it or
	/// found no container with its name.
	pub(crate) fn record_absent(
		&mut self,
		target: CreationTarget,
	) -> Result<(), PgTestHarnessError> {
		write_recorded_container(&self.held.file, target, RecordedContainer::Absent)
			.map_err(|error| file_error("record container removal in", &self.held.path, error))?;
		if let ReservationRecord::Harness(record) = &mut self.record {
			record.containers.set(target, RecordedContainer::Absent);
		}
		Ok(())
	}

	/// Removes the reservation file so that the port can be reserved again.
	pub(crate) fn remove_if_unreferenced(self) -> Result<(), PgTestHarnessError> {
		if self.can_remove_without_harness()? {
			self.remove()?;
		}
		Ok(())
	}

	pub(crate) fn remove(self) -> Result<(), PgTestHarnessError> {
		let path = &self.held.path;
		self.held.remove().map_err(|error| {
			PgTestHarnessError::with_source(
				PgTestHarnessPhase::PortRelease,
				format!("could not remove leftover reservation {}", path.display()),
				error,
			)
		})
	}
}

fn file_error(action: &str, path: &Path, error: io::Error) -> PgTestHarnessError {
	PgTestHarnessError::with_source(
		PgTestHarnessPhase::Environment,
		format!("could not {action} {}", path.display()),
		error,
	)
}

enum Candidate {
	Missing,
	Ineligible,
	Open(File),
}

fn open_candidate(
	path: &Path,
	owner: &Metadata,
	options: &mut OpenOptions,
) -> io::Result<Candidate> {
	let named = match std::fs::symlink_metadata(path) {
		Ok(meta) => meta,
		Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Candidate::Missing),
		Err(error) => return Err(error),
	};
	if !same_owner_regular(&named, owner) {
		return Ok(Candidate::Ineligible);
	}
	#[cfg(unix)]
	{
		use rustix::fs::OFlags;
		use std::os::unix::fs::OpenOptionsExt;
		options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
	}
	match options.open(path) {
		Ok(file) => {
			let opened = file.metadata()?;
			if same_file(&opened, &named) && same_owner_regular(&opened, owner) {
				Ok(Candidate::Open(file))
			} else {
				Ok(Candidate::Ineligible)
			}
		}
		Err(error) if error.kind() == ErrorKind::NotFound => Ok(Candidate::Missing),
		Err(_) if !metadata_at_path(&named, path)? => Ok(Candidate::Ineligible),
		Err(error) => Err(error),
	}
}

#[cfg(unix)]
fn same_file(open: &Metadata, named: &Metadata) -> bool {
	use std::os::unix::fs::MetadataExt;
	open.dev() == named.dev() && open.ino() == named.ino()
}

#[cfg(not(unix))]
fn same_file(_open: &Metadata, _named: &Metadata) -> bool {
	true
}

#[cfg(unix)]
fn same_owner_regular(candidate: &Metadata, owner: &Metadata) -> bool {
	use std::os::unix::fs::MetadataExt;
	candidate.is_file() && candidate.uid() == owner.uid() && candidate.nlink() == 1
}

#[cfg(not(unix))]
fn same_owner_regular(_candidate: &Metadata, _owner: &Metadata) -> bool {
	false
}

fn metadata_at_path(open: &Metadata, path: &Path) -> io::Result<bool> {
	match std::fs::symlink_metadata(path) {
		Ok(named) => Ok(same_file(open, &named)),
		Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
		Err(error) => Err(error),
	}
}

pub(super) fn file_at_path(file: &File, path: &Path) -> io::Result<bool> {
	metadata_at_path(&file.metadata()?, path)
}

#[derive(Default)]
pub(crate) struct RecoveryScan {
	pub(crate) reservations: Vec<UnheldReservation>,
	pub(crate) failures: Vec<PgTestHarnessError>,
}

impl PortReservation {
	/// Collects eligible reservations and any errors that prevented the scan from completing.
	pub(crate) fn take_unheld_reservations(&self) -> RecoveryScan {
		let ReservationFile::Held(own) = &self.file else {
			unreachable!("recovery scans while the new harness holds its PostgreSQL reservation");
		};
		let dir = own
			.path
			.parent()
			.expect("reservations have a parent directory");
		let mut scan = RecoveryScan::default();
		if cfg!(unix)
			&& let Err(error) = scan.collect(dir, &own.file)
		{
			scan.failures
				.push(file_error("scan the reservation directory", dir, error));
		}
		scan
	}
}

impl RecoveryScan {
	fn collect(&mut self, dir: &Path, own: &File) -> io::Result<()> {
		let owner = own.metadata()?;
		for entry in std::fs::read_dir(dir)? {
			let entry = match entry {
				Ok(entry) => entry,
				Err(error) => {
					self.failures.push(file_error(
						"read a reservation directory entry in",
						dir,
						error,
					));
					continue;
				}
			};
			let Some(port) = entry.file_name().to_str().and_then(reservation_port) else {
				continue;
			};
			let path = entry.path();
			match take_unheld_reservation(&owner, &path, port) {
				Ok(Some(reservation)) => self.reservations.push(reservation),
				Ok(None) => (),
				Err(error) => self.failures.push(error),
			}
		}
		Ok(())
	}
}

fn take_unheld_reservation(
	owner: &Metadata,
	path: &Path,
	port: u16,
) -> Result<Option<UnheldReservation>, PgTestHarnessError> {
	let Candidate::Open(file) =
		open_candidate(path, owner, OpenOptions::new().read(true).append(true))
			.map_err(|error| file_error("open leftover reservation", path, error))?
	else {
		return Ok(None);
	};
	match file.try_lock() {
		Ok(()) => (),
		Err(TryLockError::WouldBlock) => return Ok(None),
		Err(TryLockError::Error(error)) => {
			return Err(file_error("lock leftover reservation", path, error));
		}
	}
	if !file_at_path(&file, path)
		.map_err(|error| file_error("check the identity of leftover reservation", path, error))?
	{
		return Ok(None);
	}
	if file
		.metadata()
		.map_err(|error| file_error("inspect leftover reservation", path, error))?
		.len()
		> MAX_RESERVATION_TEXT_LEN
	{
		return Ok(None);
	}
	let mut text = String::new();
	(&file)
		.take(MAX_RESERVATION_TEXT_LEN)
		.read_to_string(&mut text)
		.map_err(|error| file_error("read leftover reservation", path, error))?;
	let harness = HarnessRecord::from_text(&text, port);
	let associated = text
		.strip_prefix(crate::contract::ASSOCIATED_RESERVATION_PREFIX)
		.and_then(|record| {
			let pg_port = HarnessRecord::parse_pg_port(record)?;
			HarnessRecord::from_text(record, pg_port)
		});
	let record = match (harness, associated) {
		(Some(record), _) => ReservationRecord::Harness(record),
		(None, Some(record)) => ReservationRecord::Associated(record),
		(None, None) if text.is_empty() => ReservationRecord::Empty,
		(None, None) => ReservationRecord::Unknown,
	};
	Ok(Some(UnheldReservation {
		held: HeldReservationFile {
			path: path.to_owned(),
			file,
			_host_claim: None,
		},
		record,
	}))
}
