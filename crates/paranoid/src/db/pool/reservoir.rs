use crate::db::{
	PoolConfig,
	wire::{ConnectOptions, Connection, DriverError},
};
use std::{
	fmt,
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::{
	runtime::Handle,
	sync::{Notify, OwnedSemaphorePermit, Semaphore},
	time::{Instant, timeout},
};

struct Idle {
	connection: Connection,
	since: Instant,
}

struct Limits {
	min: usize,
	timeout: Duration,
	idle_timeout: Option<Duration>,
	max_lifetime: Option<Duration>,
}

impl Limits {
	fn retirement(&self, idle: &Idle) -> Option<Instant> {
		self.idle_timeout
			.and_then(|limit| idle.since.checked_add(limit))
			.into_iter()
			.chain(
				self.max_lifetime
					.and_then(|limit| idle.connection.created.checked_add(limit)),
			)
			.min()
	}
}

enum Lifecycle {
	Open(Vec<Idle>),
	Closed,
}

struct State {
	lifecycle: Lifecycle,
	checked_out: usize,
}

struct Shared {
	runtime: Handle,
	options: ConnectOptions,
	limits: Limits,
	state: Mutex<State>,
	capacity: Arc<Semaphore>,
	changed: Arc<Notify>,
	closed: Notify,
	drained: Notify,
}

impl Drop for Shared {
	fn drop(&mut self) {
		self.changed.notify_one();
	}
}

#[derive(Clone)]
pub(super) struct Reservoir(Arc<Shared>);

impl fmt::Debug for Reservoir {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Reservoir")
			.field("closed", &self.0.capacity.is_closed())
			.finish_non_exhaustive()
	}
}

impl Reservoir {
	pub(super) async fn open(
		config: &PoolConfig,
		options: ConnectOptions,
	) -> Result<Self, DriverError> {
		let shared = Arc::new(Shared {
			runtime: Handle::try_current()
				.map_err(|error| DriverError::Configuration(Box::new(error)))?,
			options,
			limits: Limits {
				min: config.min_connections as usize,
				timeout: config.acquire_timeout,
				idle_timeout: config.idle_timeout,
				max_lifetime: config.max_lifetime,
			},
			state: Mutex::new(State {
				lifecycle: Lifecycle::Open(Vec::new()),
				checked_out: 0,
			}),
			capacity: Arc::new(Semaphore::new(config.max_connections as usize)),
			changed: Arc::new(Notify::new()),
			closed: Notify::new(),
			drained: Notify::new(),
		});
		let pool = Self(shared);
		// Establish the endpoint and authenticate even when the configured floor is zero.
		for _ in 0..pool.0.limits.min.max(1) {
			pool.open_new().await?;
		}
		if config.min_connections != 0
			|| config.idle_timeout.is_some()
			|| config.max_lifetime.is_some()
		{
			let weak = Arc::downgrade(&pool.0);
			let changed = pool.0.changed.clone();
			pool.runtime().spawn(async move {
				loop {
					let Some(shared) = weak.upgrade() else {
						return;
					};
					let pool = Self(shared);
					let (replenish, retirement) = {
						let mut state = pool.0.state.lock().expect("pool state");
						let checked_out = state.checked_out;
						let Lifecycle::Open(idle) = &mut state.lifecycle else {
							return;
						};
						let now = Instant::now();
						idle.retain(|entry| {
							pool.0
								.limits
								.retirement(entry)
								.is_none_or(|expiry| expiry > now)
						});
						(
							idle.len() + checked_out < pool.0.limits.min,
							idle.iter()
								.filter_map(|entry| pool.0.limits.retirement(entry))
								.min(),
						)
					};
					if replenish {
						match pool.open_new().await {
							Ok(()) => {}
							Err(DriverError::PoolClosed) => return,
							Err(_) => {
								drop(pool);
								tokio::time::sleep(Duration::from_secs(1)).await;
							}
						}
						continue;
					}
					drop(pool);
					if let Some(expiry) = retirement {
						let _ = tokio::time::timeout_at(expiry, changed.notified()).await;
					} else {
						changed.notified().await;
					}
				}
			});
		}
		Ok(pool)
	}

	pub(super) fn runtime(&self) -> &Handle {
		&self.0.runtime
	}

	async fn open_new(&self) -> Result<(), DriverError> {
		let mut lease = self.acquire_inner(false).await?;
		lease.return_to_pool();
		Ok(())
	}

	// Register the deadline and every new socket with the pool's reactor.
	// Enter only during a poll, never across an await. The caller retains
	// the future, so cancellation or timeout drops the socket immediately.
	async fn acquire_inner(&self, reuse: bool) -> Result<Lease, DriverError> {
		let acquisition = async {
			timeout(self.0.limits.timeout, self.checkout(reuse))
				.await
				.map_err(|_| DriverError::PoolTimedOut)?
		};
		tokio::pin!(acquisition);
		std::future::poll_fn(|cx| {
			let _owner = self.runtime().enter();
			acquisition.as_mut().poll(cx)
		})
		.await
	}

	async fn checkout(&self, reuse: bool) -> Result<Lease, DriverError> {
		let permit = self
			.0
			.capacity
			.clone()
			.acquire_owned()
			.await
			.map_err(|_| DriverError::PoolClosed)?;
		let connection = {
			let mut state = self.0.state.lock().expect("pool state");
			let checked_out = state.checked_out;
			let Lifecycle::Open(idle) = &mut state.lifecycle else {
				return Err(DriverError::PoolClosed);
			};
			let mut connection = None;
			// Always consume an idle slot before replacing it. In particular a maintenance
			// wakeup racing a borrower returning its connection cannot exceed capacity.
			if reuse || idle.len() + checked_out >= self.0.limits.min.max(1) {
				while let Some(mut entry) = idle.pop() {
					if self
						.0
						.limits
						.retirement(&entry)
						.is_none_or(|expiry| expiry > Instant::now())
						&& entry.connection.idle()
					{
						connection = Some(entry.connection);
						break;
					}
				}
			}
			state.checked_out += 1;
			connection
		};
		let mut lease = Lease {
			pool: self.clone(),
			_permit: permit,
			connection,
		};
		if lease.connection.is_none() {
			// Register before checking the state. Closing the pool cancels
			// undelivered sockets, including background replenishment, while
			// active borrowers retain their leases until transaction end.
			let closed = self.0.closed.notified();
			if self.0.capacity.is_closed() {
				return Err(DriverError::PoolClosed);
			}
			lease.connection = Some(tokio::select! {
				_ = closed => return Err(DriverError::PoolClosed),
				result = self.0.options.connect() => result?,
			});
		}
		if self.0.capacity.is_closed() {
			return Err(DriverError::PoolClosed);
		}
		Ok(lease)
	}

	pub(super) async fn acquire(&self) -> Result<Lease, DriverError> {
		self.acquire_inner(true).await
	}

	pub(super) async fn close(&self) {
		self.0.capacity.close();
		self.0.closed.notify_waiters();
		loop {
			let drained = self.0.drained.notified();
			{
				let mut state = self.0.state.lock().expect("pool state");
				state.lifecycle = Lifecycle::Closed;
				self.0.changed.notify_one();
				if state.checked_out == 0 {
					return;
				}
			}
			drained.await;
		}
	}
}

// No implicit pool return. An abandoned lease closes its socket synchronously,
// even outside a running executor. An exchange temporarily owns the connection.
pub(super) struct Lease {
	pool: Reservoir,
	_permit: OwnedSemaphorePermit,
	pub(super) connection: Option<Connection>,
}

impl Lease {
	pub(super) fn runtime(&self) -> &Handle {
		self.pool.runtime()
	}

	pub(super) fn connection_mut(&mut self) -> &mut Connection {
		self.connection
			.as_mut()
			.expect("lease holds a confirmed connection")
	}

	pub(super) fn return_to_pool(&mut self) {
		if let Some(mut connection) = self.connection.take()
			&& connection.idle()
		{
			let _owner = self.runtime().enter();
			let mut state = self.pool.0.state.lock().expect("pool state");
			if let Lifecycle::Open(idle) = &mut state.lifecycle {
				idle.push(Idle {
					connection,
					since: Instant::now(),
				});
			}
		}
	}
}

impl Drop for Lease {
	fn drop(&mut self) {
		drop(self.connection.take());
		let mut state = self.pool.0.state.lock().expect("pool state");
		state.checked_out -= 1;
		self.pool.0.changed.notify_one();
		if state.checked_out == 0 {
			self.pool.0.drained.notify_waiters();
		}
	}
}
