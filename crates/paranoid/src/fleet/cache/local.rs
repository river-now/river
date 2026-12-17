//! The map identifies the only local lease contender for each active key.
//! Closing its channel seals the current waiters before their next snapshot.
//! A later caller must observe the database independently.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{OnceCell, watch};

use super::{LeaseKey, RawCachedEntry};
use crate::fleet::supervisor::ClaimLossSignal;

#[derive(Clone)]
enum FillState {
	Acquiring,
	Computing(ClaimLossSignal),
}

// Only a sealed cohort can initialize this cell. If the caller driving
// the read leaves or fails, another waiter can start a fresh observation.
type Observation = Arc<OnceCell<Option<Arc<RawCachedEntry>>>>;

struct Attempt {
	state: watch::Sender<FillState>,
	observation: Observation,
}

#[derive(Default)]
pub(crate) struct LocalFills(Mutex<HashMap<LeaseKey, Attempt>>);

pub(super) struct FillOwner<'a> {
	fills: &'a LocalFills,
	key: &'a LeaseKey,
	observation: Observation,
}

pub(super) enum Turn<'a> {
	Lead(FillOwner<'a>),
	Observe(Observation),
}

impl LocalFills {
	pub(crate) fn waiter_count(&self) -> usize {
		self.0
			.lock()
			.expect("cache fill map poisoned")
			.values()
			.map(|attempt| attempt.state.receiver_count())
			.sum()
	}

	// Removing the only sender wakes everyone and prevents future callers
	// from joining this observation, including after local claim expiry.
	fn close(&self, key: &LeaseKey, observation: &Observation) {
		let mut fills = self.0.lock().expect("cache fill map poisoned");
		if fills
			.get(key)
			.is_some_and(|attempt| Arc::ptr_eq(&attempt.observation, observation))
		{
			fills.remove(key);
		}
	}

	pub(super) async fn lead_or_wait<'a>(&'a self, key: &'a LeaseKey) -> Turn<'a> {
		let (mut receiver, observation) = {
			let mut fills = self.0.lock().expect("cache fill map poisoned");
			if let Some(attempt) = fills.get(key)
				&& !matches!(&*attempt.state.borrow(),FillState::Computing(signal) if signal.is_lost())
			{
				(attempt.state.subscribe(), Arc::clone(&attempt.observation))
			} else {
				let (state, _) = watch::channel(FillState::Acquiring);
				let observation = Arc::new(OnceCell::new());
				fills.insert(
					key.clone(),
					Attempt {
						state,
						observation: Arc::clone(&observation),
					},
				);
				return Turn::Lead(FillOwner {
					fills: self,
					key,
					observation,
				});
			}
		};
		loop {
			let state = receiver.borrow_and_update().clone();
			match state {
				FillState::Acquiring => {
					if receiver.changed().await.is_err() {
						break;
					}
				}
				FillState::Computing(signal) => {
					tokio::select! {
						_=receiver.changed()=>(),
						()=signal.wait_until_lost()=>(),
					}
					break;
				}
			}
		}
		self.close(key, &observation);
		Turn::Observe(observation)
	}
}

impl FillOwner<'_> {
	pub(super) fn computing(&self, signal: ClaimLossSignal) {
		let fills = self.fills.0.lock().expect("cache fill map poisoned");
		if let Some(attempt) = fills.get(self.key)
			&& Arc::ptr_eq(&attempt.observation, &self.observation)
		{
			attempt.state.send_replace(FillState::Computing(signal));
		}
	}
}

impl Drop for FillOwner<'_> {
	fn drop(&mut self) {
		self.fills.close(self.key, &self.observation);
	}
}
