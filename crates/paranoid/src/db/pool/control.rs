//! Poll on the caller's task while it is on the pool's runtime. A different
//! runtime, or abandonment at any pending boundary, transfers the same pinned
//! exchange to the pool runtime. A panic during polling discards its socket.
use crate::db::DriverError;
use std::{
	future::Future,
	panic::{AssertUnwindSafe, catch_unwind},
	pin::Pin,
	task::{Context, Poll},
};
use tokio::{runtime::Handle, task::JoinHandle};

enum Execution<F: Future> {
	Local(Pin<Box<F>>),
	Transferred(JoinHandle<F::Output>),
	Finished,
}

struct Control<F: Future + Send + 'static>
where
	F::Output: Send,
{
	runtime: Handle,
	execution: Execution<F>,
}

impl<F: Future + Send + 'static> Future for Control<F>
where
	F::Output: Send,
{
	type Output = Result<F::Output, DriverError>;
	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let control = self.get_mut();
		// Take ownership before polling. If the poll panics, Drop must never
		// poll the poisoned exchange a second time.
		let execution = std::mem::replace(&mut control.execution, Execution::Finished);
		let mut task = match execution {
			Execution::Local(mut exchange) => {
				if Handle::try_current().is_ok_and(|current| current.id() == control.runtime.id()) {
					return match catch_unwind(AssertUnwindSafe(|| exchange.as_mut().poll(cx))) {
						Ok(Poll::Pending) => {
							control.execution = Execution::Local(exchange);
							Poll::Pending
						}
						Ok(Poll::Ready(result)) => Poll::Ready(Ok(result)),
						Err(_) => Poll::Ready(Err(DriverError::WorkerStopped)),
					};
				}
				control.runtime.spawn(exchange)
			}
			Execution::Transferred(task) => task,
			Execution::Finished => panic!("repolled finished PostgreSQL control"),
		};
		match Pin::new(&mut task).poll(cx) {
			Poll::Pending => {
				control.execution = Execution::Transferred(task);
				Poll::Pending
			}
			Poll::Ready(result) => Poll::Ready(result.map_err(|_| DriverError::WorkerStopped)),
		}
	}
}

impl<F: Future + Send + 'static> Drop for Control<F>
where
	F::Output: Send,
{
	fn drop(&mut self) {
		if let Execution::Local(exchange) =
			std::mem::replace(&mut self.execution, Execution::Finished)
		{
			self.runtime.spawn(exchange);
		}
	}
}

pub(super) fn finish<F: Future + Send + 'static>(
	runtime: &Handle,
	exchange: F,
) -> impl Future<Output = Result<F::Output, DriverError>> + use<F>
where
	F::Output: Send,
{
	Control {
		runtime: runtime.clone(),
		execution: Execution::Local(Box::pin(exchange)),
	}
}
