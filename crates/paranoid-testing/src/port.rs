use crate::error::{PgTestHarnessError, PgTestHarnessPhase};
use primitives_rs::encoding::binary_to_text::ByteEncoding;
use primitives_rs::random::secure_bytes::{RandomError, generate_random_byte_array};
use std::fs::{File, OpenOptions, TryLockError};
use std::hash::BuildHasher;
use std::io::{ErrorKind, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
mod creation;
mod recovery;
use creation::write_recorded_container;
pub(crate) use creation::{CreationTarget, RecordedContainer, RecordedContainers};
pub(crate) use recovery::UnheldReservation;

/// The lowest port that a process can bind without privileges.
const FIRST_UNPRIVILEGED_PORT: u16 = 1024;

use crate::contract::{
	ASSOCIATED_RESERVATION_PREFIX, LOOPBACK_HOST, RESERVATION_FILE_PREFIX, RESERVATION_FILE_SUFFIX,
	RESERVATION_UNLINKED_SUFFIX,
};
#[cfg(target_os = "linux")]
use crate::contract::{AUTOMATIC_PORT_RANGE_FILE, HOST_PORT_CLAIM_PREFIX};

fn reservation_file_name(port: u16) -> String {
	format!("{RESERVATION_FILE_PREFIX}{port}{RESERVATION_FILE_SUFFIX}")
}

/// The port of the reservation file with this name, or `None` for any other name.
fn reservation_port(name: &str) -> Option<u16> {
	let port = name
		.strip_prefix(RESERVATION_FILE_PREFIX)?
		.strip_suffix(RESERVATION_FILE_SUFFIX)?
		.parse()
		.ok()?;
	(name == reservation_file_name(port)).then_some(port)
}

/// How many random bytes end a harness identifier. They make the identifier, and with it the
/// names of the harness's containers, differ from the identifier of every other harness, also
/// of a harness in another PID namespace that has the same process ID and the same ports.
const IDENTIFIER_RANDOM_BYTES: usize = 8;

/// The two ports that a harness identifier names.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IdentifierPorts {
	pub(crate) pg_port: u16,
	pub(crate) first_pgbouncer_port: u16,
}

/// Creates the identifier of a harness: the process ID, the PostgreSQL port, the first PgBouncer
/// port, and the lowercase hexadecimal form of random bytes, joined by `-`.
pub(crate) fn create_harness_identifier(ports: IdentifierPorts) -> Result<String, RandomError> {
	let random: [u8; IDENTIFIER_RANDOM_BYTES] = generate_random_byte_array()?;
	Ok(format!(
		"{}-{}-{}-{}",
		std::process::id(),
		ports.pg_port,
		ports.first_pgbouncer_port,
		ByteEncoding::HexLower.encode(&random)
	))
}

/// A loopback TCP port that no other harness holds.
///
/// A file in the temporary directory records the reservation, so concurrent test processes sharing
/// that directory do not choose the same port and can recover containers left behind by a killed
/// owner. On Linux, the reservation also binds an abstract Unix domain socket in the host's
/// network namespace so concurrent harnesses with separate temporary directories still exclude each
/// other's loopback ports. The operating system releases both the file lock and the abstract
/// socket when the last process that holds them ends, however it ends. A process started with
/// `fork` and without `exec` holds the descriptors open too.
///
/// The reservation ends on release or on drop, which remove the file and close the host port
/// claim. The exception is [`leave_to_the_next_harness`](Self::leave_to_the_next_harness), which
/// leaves the file without its lock. A reservation file without a lock is therefore one that its
/// harness left on purpose or one of a process that has ended; see
/// [`take_unheld_reservations`](Self::take_unheld_reservations).
///
/// The reservation does not hold the TCP port itself because the server in the container must
/// bind it. On Linux the harness draws the port from outside the range that the kernel assigns
/// automatically, so a socket that names no port, such as an outgoing connection or a listener
/// on port 0, cannot take the port before the server binds it. Only a socket that names the
/// port can. On another system, and on a Linux system with no unprivileged ports outside its automatic range,
/// the harness asks the kernel for a free port, and the kernel can assign
/// that port to another socket before the server binds it.
///
/// The reservation of the PostgreSQL port also records its harness and the state of each of the
/// harness's containers ([`record_harness`](Self::record_harness) and
/// [`record_container`](Self::record_container)). The open file of the reservation is the only
/// holder of its lock.
pub(crate) struct PortReservation {
	port: u16,
	file: ReservationFile,
}

enum ReservationFile {
	Held(HeldReservationFile),
	Released,
}

/// A reservation file, its open locked handle, and on Linux the abstract Unix domain socket claim
/// that excludes other harnesses in the same network namespace even across separate temporary
/// directories. The handle appends every write to the end of the file.
struct HeldReservationFile {
	path: PathBuf,
	file: File,
	_host_claim: Option<HostPortClaim>,
}

/// Network-namespace-scoped loopback port claim.
///
/// On Linux, an abstract Unix domain socket shares the lifetime of its network namespace (the same
/// scope as `127.0.0.1:<port>`), requires no filesystem path outside the harness's reservation
/// directory, and is automatically released by the kernel if the owning process terminates.
#[cfg(target_os = "linux")]
struct HostPortClaim {
	_listener: std::os::unix::net::UnixListener,
}

#[cfg(target_os = "linux")]
impl HostPortClaim {
	fn try_acquire(port: u16) -> std::io::Result<Option<Self>> {
		use std::os::linux::net::SocketAddrExt;
		use std::os::unix::net::{SocketAddr, UnixListener};
		let name = format!("{HOST_PORT_CLAIM_PREFIX}{port}");
		let address = SocketAddr::from_abstract_name(name.as_bytes())?;
		match UnixListener::bind_addr(&address) {
			Ok(listener) => Ok(Some(Self {
				_listener: listener,
			})),
			Err(error) if error.kind() == ErrorKind::AddrInUse => Ok(None),
			Err(error) => Err(error),
		}
	}
}

#[cfg(not(target_os = "linux"))]
struct HostPortClaim;

#[cfg(not(target_os = "linux"))]
impl HostPortClaim {
	fn try_acquire(_port: u16) -> std::io::Result<Option<Self>> {
		Ok(Some(Self))
	}
}

impl HeldReservationFile {
	/// Checks that the path still names the locked file before removing it. Other harnesses
	/// must acquire the same lock before they remove the file.
	fn remove(&self) -> std::io::Result<()> {
		if !recovery::file_at_path(&self.file, &self.path)? {
			return Ok(());
		}
		match std::fs::remove_file(&self.path) {
			Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
			_ => Ok(()),
		}
	}
}

/// What a harness writes into the reservation file of its PostgreSQL port so that a later
/// harness can remove the containers that this one left.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HarnessRecord {
	/// The identifier of the harness, which is part of the name of each of its containers; see
	/// [`create_harness_identifier`].
	pub(crate) identifier: String,
	/// The runtime URL at which the harness reached the container runtime.
	pub(crate) runtime: String,
	pub(crate) containers: RecordedContainers,
}

impl HarnessRecord {
	/// Parses the PostgreSQL port component from a harness identifier or record prefix.
	pub(crate) fn parse_pg_port(identifier: &str) -> Option<u16> {
		identifier.split('-').nth(1)?.parse().ok()
	}

	/// Returns the PostgreSQL port embedded in this validated harness record's identifier.
	pub(crate) fn pg_port(&self) -> u16 {
		Self::parse_pg_port(&self.identifier)
			.expect("a validated harness record has a parsed PostgreSQL port")
	}

	/// The text of a new record. A harness writes only records with a four-part identifier.
	fn to_text(&self) -> String {
		format!("{}\n{}", self.identifier, self.runtime)
	}

	/// Reads the record of the reservation file of `port`. Any process of the machine can
	/// write a file in the temporary directory, so a record counts only when its identifier
	/// has the four-part form `<process ID>-<PostgreSQL port>-<first PgBouncer port>-<16
	/// lowercase hexadecimal digits>` and names `port` as its PostgreSQL port.
	///
	/// A record is the identifier, a line feed, the runtime address, and then one line for each
	/// event of the containers: `+<target>` (a container can exist under the target's name) or
	/// `-<target>` (none exists), where the target is 1 for PostgreSQL, 2 for the PgBouncer in
	/// transaction pooling, and 4 for the PgBouncer in statement pooling. A line of any other
	/// form makes every container possibly present.
	fn from_text(text: &str, port: u16) -> Option<Self> {
		let (identifier, tail) = text.split_once('\n')?;
		let mut lines = tail.split('\n');
		let runtime = lines.next()?.to_owned();
		let parts: Vec<&str> = identifier.split('-').collect();
		let is_number =
			|part: &&str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
		let is_random = |part: &str| {
			part.len() == 2 * IDENTIFIER_RANDOM_BYTES
				&& part
					.bytes()
					.all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
		};
		if parts.len() != 4
			|| !parts[..3].iter().all(is_number)
			|| parts[1] != port.to_string()
			|| !is_random(parts[3])
		{
			return None;
		}
		let mut containers = RecordedContainers::absent();
		for event in lines {
			containers.read_event(event);
		}
		Some(Self {
			identifier: identifier.to_owned(),
			runtime,
			containers,
		})
	}
}

/// The longest text that a harness writes into a reservation file is far below this many bytes.
const MAX_RESERVATION_TEXT_LEN: u64 = 4096;

impl PortReservation {
	pub(crate) fn reserve(attempts: u32) -> Result<Self, PgTestHarnessError> {
		Self::reserve_preferring(attempts, None)
	}

	pub(crate) fn reserve_preferring(
		attempts: u32,
		preferred_port: Option<u16>,
	) -> Result<Self, PgTestHarnessError> {
		let lock_dir = std::env::temp_dir();
		Self::reserve_preferring_in(&lock_dir, attempts, preferred_port)
	}

	fn reserve_preferring_in(
		lock_dir: &Path,
		attempts: u32,
		preferred_port: Option<u16>,
	) -> Result<Self, PgTestHarnessError> {
		let mut preferred = preferred_port;
		Self::reserve_with(lock_dir, attempts, || {
			let candidate = match preferred.take() {
				Some(port) => match try_claim_free_port(lock_dir, port)? {
					Some(claimed) => Some(claimed),
					None => allocate_loopback_port_with_claim(lock_dir)?,
				},
				None => allocate_loopback_port_with_claim(lock_dir)?,
			};
			Ok(candidate.map(|(port, claim)| (port, Some(claim))))
		})
	}

	fn reserve_with(
		lock_dir: &Path,
		attempts: u32,
		mut next_candidate: impl FnMut() -> Result<
			Option<(u16, Option<HostPortClaim>)>,
			PgTestHarnessError,
		>,
	) -> Result<Self, PgTestHarnessError> {
		for _ in 0..attempts {
			let Some((port, host_claim)) = next_candidate()? else {
				continue;
			};
			let path = lock_dir.join(reservation_file_name(port));
			match create_locked_reservation_file(lock_dir, &path) {
				Ok(Some(file)) => {
					return Ok(Self {
						port,
						file: ReservationFile::Held(HeldReservationFile {
							path,
							file,
							_host_claim: host_claim,
						}),
					});
				}
				// Another reservation has the port.
				Ok(None) => {}
				Err(error) => {
					return Err(port_reserve_error(
						"could not reserve a loopback TCP port",
						error,
					));
				}
			}
		}
		Err(PgTestHarnessError::new(
			PgTestHarnessPhase::PortReserve,
			"port reservation attempts were exhausted",
		))
	}

	pub(crate) fn port(&self) -> u16 {
		self.port
	}

	pub(crate) fn associate_with(
		&mut self,
		record: &HarnessRecord,
	) -> Result<(), PgTestHarnessError> {
		let ReservationFile::Held(held) = &mut self.file else {
			unreachable!("the reservation is held while the harness associates its ports");
		};
		write!(
			held.file,
			"{ASSOCIATED_RESERVATION_PREFIX}{}",
			record.to_text()
		)
		.and_then(|()| held.file.flush())
		.map_err(|error| port_reserve_error("could not associate the reserved ports", error))
	}

	/// Appends the state of one of the harness's containers to the record of this reservation,
	/// which must be the reservation of the harness's PostgreSQL port.
	pub(crate) fn record_container(
		&self,
		target: CreationTarget,
		recorded: RecordedContainer,
	) -> std::io::Result<()> {
		let ReservationFile::Held(held) = &self.file else {
			unreachable!("the reservation is held while the harness records its containers");
		};
		write_recorded_container(&held.file, target, recorded)
	}

	/// Writes the record of the harness that holds this reservation into the reservation file.
	pub(crate) fn record_harness(
		&mut self,
		record: &HarnessRecord,
	) -> Result<(), PgTestHarnessError> {
		let ReservationFile::Held(held) = &mut self.file else {
			unreachable!("the reservation is held while the harness writes its record");
		};
		held.file
			.write_all(record.to_text().as_bytes())
			.and_then(|()| held.file.flush())
			.map_err(|error| {
				port_reserve_error(
					"could not record the harness in its port reservation",
					error,
				)
			})
	}

	/// Ends this process's hold on the reservation and leaves the reservation file so that
	/// the next harness that starts removes the containers that the file's record names and
	/// then the file. Until then the port stays reserved.
	///
	/// On a system other than Unix, automatic recovery cannot identify a replaced reservation
	/// file. The reservation remains rather than permitting reuse of an unresolved port.
	pub(crate) fn leave_to_the_next_harness(&mut self) {
		self.file = ReservationFile::Released;
	}

	pub(crate) fn release(&mut self) -> Result<(), PgTestHarnessError> {
		let ReservationFile::Held(held) =
			std::mem::replace(&mut self.file, ReservationFile::Released)
		else {
			return Ok(());
		};
		held.remove().map_err(|error| {
			PgTestHarnessError::with_source(
				PgTestHarnessPhase::PortRelease,
				"could not release the loopback TCP port reservation",
				error,
			)
		})
	}
}

impl Drop for PortReservation {
	fn drop(&mut self) {
		let _ = self.release();
	}
}

/// Creates the reservation file at `path` and returns its locked handle, or `None` when a
/// reservation already has that path.
///
/// The file is created and locked under a name of its own and then linked to `path`, so every
/// reservation file that another process can see is already locked. A process that ends
/// between the two steps leaves the file under its own name, which reserves no port and which
/// no harness removes.
fn create_locked_reservation_file(lock_dir: &Path, path: &Path) -> std::io::Result<Option<File>> {
	let own_path = lock_dir.join(format!(
		"{RESERVATION_FILE_PREFIX}{}-{:016x}{RESERVATION_UNLINKED_SUFFIX}",
		std::process::id(),
		std::hash::RandomState::new().hash_one(path)
	));
	let mut options = OpenOptions::new();
	#[cfg(unix)]
	{
		use std::os::unix::fs::OpenOptionsExt;
		options.mode(0o600);
	}
	let file = options
		.read(true)
		.append(true)
		.create_new(true)
		.open(&own_path)?;
	let linked = file
		.try_lock()
		.map_err(|error| match error {
			TryLockError::WouldBlock => std::io::Error::from(ErrorKind::WouldBlock),
			TryLockError::Error(error) => error,
		})
		.and_then(|()| std::fs::hard_link(&own_path, path));
	let removed = std::fs::remove_file(&own_path);
	match linked {
		Ok(()) => match removed {
			Ok(()) => Ok(Some(file)),
			Err(error) => {
				// Avoid leaving an unlocked empty reservation file at `path`.
				let _ = std::fs::remove_file(path);
				Err(error)
			}
		},
		Err(error) if error.kind() == ErrorKind::AlreadyExists => removed.map(|()| None),
		Err(error) => Err(error),
	}
}

fn port_reserve_error(reason: impl Into<String>, error: std::io::Error) -> PgTestHarnessError {
	PgTestHarnessError::with_source(PgTestHarnessPhase::PortReserve, reason, error)
}

/// Checks whether `port` has no reservation file in `lock_dir`, claims it in the host network
/// namespace, and verifies that no TCP socket listens on it.
fn try_claim_free_port(
	lock_dir: &Path,
	port: u16,
) -> Result<Option<(u16, HostPortClaim)>, PgTestHarnessError> {
	if lock_dir.join(reservation_file_name(port)).exists() {
		return Ok(None);
	}
	let Some(claim) = HostPortClaim::try_acquire(port).map_err(|error| {
		port_reserve_error(
			"could not claim a loopback TCP port in the host network namespace",
			error,
		)
	})?
	else {
		return Ok(None);
	};
	if !is_loopback_port_free(port).map_err(|error| {
		port_reserve_error("could not test whether a loopback TCP port is free", error)
	})? {
		return Ok(None);
	}
	Ok(Some((port, claim)))
}

/// Draws a loopback TCP port that no socket listens on, has no existing reservation file in
/// `lock_dir`, and is claimed in the host network namespace at the moment of the draw.
fn allocate_loopback_port_with_claim(
	lock_dir: &Path,
) -> Result<Option<(u16, HostPortClaim)>, PgTestHarnessError> {
	match read_automatic_port_range()?.and_then(AutomaticPortRange::other_ports) {
		Some(other_ports) => {
			// Each newly initialized `RandomState` has keys that differ between threads and
			// between calls, so harnesses of one process start their searches at different ports.
			let start = std::hash::RandomState::new().hash_one(std::process::id());
			other_ports
				.find_map_from(start, |port| try_claim_free_port(lock_dir, port))?
				.map(Some)
				.ok_or_else(|| {
					PgTestHarnessError::new(
						PgTestHarnessPhase::PortReserve,
						"every loopback TCP port outside the kernel's automatic range is in use",
					)
				})
		}
		None => {
			let port = allocate_loopback_port_from_the_kernel()?;
			let claim = HostPortClaim::try_acquire(port).map_err(|error| {
				port_reserve_error(
					"could not claim a loopback TCP port in the host network namespace",
					error,
				)
			})?;
			Ok(claim.map(|claim| (port, claim)))
		}
	}
}

/// Finds a currently unclaimed and unbound unprivileged loopback TCP port outside the kernel's
/// automatic port range when Linux provides one, releasing its probe immediately.
pub(crate) fn find_free_unprivileged_port() -> Result<u16, PgTestHarnessError> {
	let lock_dir = std::env::temp_dir();
	allocate_loopback_port_with_claim(&lock_dir)?
		.map(|(port, _claim)| port)
		.ok_or_else(|| {
			PgTestHarnessError::new(
				PgTestHarnessPhase::PortReserve,
				"could not find an unclaimed loopback TCP port",
			)
		})
}

/// Asks the kernel for a free loopback TCP port. The kernel can assign the same port to another
/// socket as soon as this function returns.
fn allocate_loopback_port_from_the_kernel() -> Result<u16, PgTestHarnessError> {
	let allocate = || -> std::io::Result<u16> {
		Ok(TcpListener::bind((LOOPBACK_HOST, 0))?.local_addr()?.port())
	};
	allocate().map_err(|error| port_reserve_error("could not allocate a loopback TCP port", error))
}

fn is_loopback_port_free(port: u16) -> std::io::Result<bool> {
	match TcpListener::bind((LOOPBACK_HOST, port)) {
		Ok(_) => Ok(true),
		Err(error) if error.kind() == ErrorKind::AddrInUse => Ok(false),
		Err(error) => Err(error),
	}
}

/// The range of ports that the kernel assigns automatically, or `None` on a system where the
/// harness has no means to read it.
#[cfg(target_os = "linux")]
fn read_automatic_port_range() -> Result<Option<AutomaticPortRange>, PgTestHarnessError> {
	let text = std::fs::read_to_string(AUTOMATIC_PORT_RANGE_FILE).map_err(|error| {
		port_reserve_error(
			format!(
				"could not read the kernel's automatic port range from {AUTOMATIC_PORT_RANGE_FILE}"
			),
			error,
		)
	})?;
	AutomaticPortRange::parse(&text).map(Some).ok_or_else(|| {
		PgTestHarnessError::new(
			PgTestHarnessPhase::PortReserve,
			format!(
				"{AUTOMATIC_PORT_RANGE_FILE} does not hold two port numbers in ascending order"
			),
		)
	})
}

/// The range of ports that the kernel assigns automatically, or `None` on a system where the
/// harness has no means to read it.
#[cfg(not(target_os = "linux"))]
fn read_automatic_port_range() -> Result<Option<AutomaticPortRange>, PgTestHarnessError> {
	Ok(None)
}

/// The ports that the kernel assigns to a socket that names no port, from `first` to `last`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AutomaticPortRange {
	first: u16,
	last: u16,
}

impl AutomaticPortRange {
	/// Parses two port numbers in ascending order, separated by whitespace, which is the form
	/// of `/proc/sys/net/ipv4/ip_local_port_range`.
	#[cfg_attr(not(target_os = "linux"), expect(dead_code))]
	fn parse(text: &str) -> Option<Self> {
		let mut numbers = text.split_whitespace().map(str::parse::<u16>);
		let (Some(Ok(first)), Some(Ok(last)), None) =
			(numbers.next(), numbers.next(), numbers.next())
		else {
			return None;
		};
		(first <= last).then_some(Self { first, last })
	}

	/// The unprivileged ports that the kernel never assigns automatically: every unprivileged port
	/// above `last` and every unprivileged port below `first`, or `None` when the automatic range
	/// covers the entire unprivileged port space.
	fn other_ports(self) -> Option<OtherPorts> {
		let upper = (self.last < u16::MAX).then(|| {
			(
				self.last.saturating_add(1).max(FIRST_UNPRIVILEGED_PORT),
				u16::MAX,
			)
		});
		let lower = (self.first > FIRST_UNPRIVILEGED_PORT)
			.then(|| (FIRST_UNPRIVILEGED_PORT, self.first - 1));
		if upper.is_none() && lower.is_none() {
			None
		} else {
			Some(OtherPorts { upper, lower })
		}
	}
}

/// Unprivileged ports outside the kernel's automatic range, represented as up to two disjoint
/// inclusive intervals: ports above the automatic range (`upper`) and ports below it (`lower`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct OtherPorts {
	upper: Option<(u16, u16)>,
	lower: Option<(u16, u16)>,
}

impl OtherPorts {
	fn interval_len(interval: Option<(u16, u16)>) -> u64 {
		interval.map_or(0, |(first, last)| u64::from(last - first) + 1)
	}

	fn port_at(self, index: u64) -> u16 {
		let upper_len = Self::interval_len(self.upper);
		if let Some((first, _)) = self.upper
			&& index < upper_len
		{
			return first
				+ u16::try_from(index).expect("an index below the upper port count fits u16");
		}
		let (first, _) = self
			.lower
			.expect("index outside upper interval must fall in lower interval");
		first
			+ u16::try_from(index - upper_len)
				.expect("an index below the lower port count fits u16")
	}

	/// The first value that `try_port` returns as `Some`, testing each port once across both
	/// unprivileged intervals, starting from the offset selected by `start` and wrapping around.
	/// `None` when no port matches.
	fn find_map_from<T, E>(
		self,
		start: u64,
		mut try_port: impl FnMut(u16) -> Result<Option<T>, E>,
	) -> Result<Option<T>, E> {
		let count = Self::interval_len(self.upper) + Self::interval_len(self.lower);
		for offset in 0..count {
			let index = (start % count + offset) % count;
			let port = self.port_at(index);
			if let Some(found) = try_port(port)? {
				return Ok(Some(found));
			}
		}
		Ok(None)
	}
}
