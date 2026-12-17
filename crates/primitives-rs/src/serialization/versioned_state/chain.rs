//! A typed conversion describes one adjacent pair, independently of the wire codec.

use super::StateSchemaError;

/// How two adjacent versions of a value relate.
///
/// Upgrades consume the older value so owned fields can move. The reverse
/// direction borrows the current value. When provided, it must preserve all
/// information according to the application's semantic equality relation.
/// Conversions must be pure. A state upgrade constructs a complete value.
/// To support edits from an older client, evolve a separate update type in
/// which omitted fields explicitly mean "leave unchanged", then apply that
/// update to the current state under the application's concurrency policy.
pub enum StateStep<Older, Newer, E> {
	/// Earlier representations remain readable. None can be written through
	/// this step, even if an earlier representation still has an encoder.
	Upgrade {
		/// Interpret the preceding version in the new model.
		upgrade_fn: fn(Older) -> Result<Newer, E>,
	},
	/// Older writers can be selected explicitly. A projection can still fail
	/// for a particular value. No other writer is tried.
	Reversible {
		/// Interpret the preceding version in the new model.
		upgrade_fn: fn(Older) -> Result<Newer, E>,
		/// Reject values that the older representation cannot express.
		downgrade_fn: fn(&Newer) -> Result<Older, E>,
		/// Compare the supplied value and the one recovered by upgrading the
		/// projection. Use `PartialEq::eq` when it covers all semantic state.
		equivalent_fn: fn(&Newer, &Newer) -> bool,
	},
}

impl<Older, Newer, E> StateStep<Older, Newer, E> {
	pub(super) fn reversible(&self) -> bool {
		matches!(self, Self::Reversible { .. })
	}
}

pub(super) struct StepVersions {
	pub(super) previous: u32,
	pub(super) current: u32,
}

pub(super) struct Transition<Older, Newer, E> {
	versions: StepVersions,
	pub(super) step: StateStep<Older, Newer, E>,
}

impl<Older, Newer, E> Transition<Older, Newer, E> {
	pub(super) fn new(
		versions: StepVersions,
		step: StateStep<Older, Newer, E>,
	) -> Result<Self, StateSchemaError<E>> {
		let StepVersions { previous, current } = versions;
		if current == 0 {
			return Err(StateSchemaError::VersionIsZero);
		}
		if current <= previous {
			return Err(StateSchemaError::NonIncreasingVersion { previous, current });
		}
		Ok(Self { versions, step })
	}

	pub(super) fn upgrade(&self, older: Older) -> Result<Newer, StateSchemaError<E>> {
		let (StateStep::Upgrade { upgrade_fn } | StateStep::Reversible { upgrade_fn, .. }) =
			self.step;
		upgrade_fn(older).map_err(|source| StateSchemaError::Upgrade {
			from: self.versions.previous,
			to: self.versions.current,
			source,
		})
	}

	// On the return trip recover each intermediate value exactly once. A
	// later step cannot mask information lost by an earlier projection.
	pub(super) fn project<Output, Failure: From<StateSchemaError<E>>>(
		&self,
		value: &Newer,
		target: u32,
		project_previous_fn: impl FnOnce(Older) -> Result<(Output, Older), Failure>,
	) -> Result<(Output, Newer), Failure> {
		let StateStep::Reversible {
			downgrade_fn,
			equivalent_fn,
			..
		} = self.step
		else {
			return Err(StateSchemaError::UnsupportedWriteVersion { version: target }.into());
		};
		let previous = downgrade_fn(value).map_err(|source| StateSchemaError::Downgrade {
			from: self.versions.current,
			to: self.versions.previous,
			source,
		})?;
		let (output, recovered) = project_previous_fn(previous)?;
		let upgraded = self.upgrade(recovered)?;
		if !equivalent_fn(value, &upgraded) {
			return Err(StateSchemaError::LossyDowngrade {
				from: self.versions.current,
				to: self.versions.previous,
			}
			.into());
		}
		Ok((output, upgraded))
	}
}

/// A typed path between two concrete versions, for boundaries that already
/// have typed values. No serialization or schema registry is required.
/// Use [`super::StateSchema`] with the same steps to dispatch on a wire tag.
pub struct StateChain<First, Current, E> {
	first: u32,
	current: u32,
	reversible: bool,
	path: Box<dyn ValuePath<First, Current, E>>,
}

trait ValuePath<First, Current, E>: Send + Sync {
	fn upgrade(&self, first: First) -> Result<Current, StateSchemaError<E>>;
	fn project(
		&self,
		value: ProjectionInput<'_, Current>,
	) -> Result<(First, Current), StateSchemaError<E>>
	where
		First: Clone;
}

// Only the caller's value is borrowed. Move every projected value down the
// path so we only need one copy of the final output to verify the return trip.
enum ProjectionInput<'a, T> {
	Borrowed(&'a T),
	Owned(T),
}

struct Identity;

impl<T, E> ValuePath<T, T, E> for Identity {
	fn upgrade(&self, first: T) -> Result<T, StateSchemaError<E>> {
		Ok(first)
	}

	fn project(&self, value: ProjectionInput<'_, T>) -> Result<(T, T), StateSchemaError<E>>
	where
		T: Clone,
	{
		let output = match value {
			ProjectionInput::Borrowed(value) => value.clone(),
			ProjectionInput::Owned(value) => value,
		};
		Ok((output.clone(), output))
	}
}

struct ExtendedPath<First, Previous, Current, E> {
	prefix: StateChain<First, Previous, E>,
	transition: Transition<Previous, Current, E>,
}

impl<First, Previous, Current, E> ValuePath<First, Current, E>
	for ExtendedPath<First, Previous, Current, E>
{
	fn upgrade(&self, first: First) -> Result<Current, StateSchemaError<E>> {
		self.transition.upgrade(self.prefix.upgrade(first)?)
	}

	fn project(
		&self,
		value: ProjectionInput<'_, Current>,
	) -> Result<(First, Current), StateSchemaError<E>>
	where
		First: Clone,
	{
		let current = match &value {
			ProjectionInput::Borrowed(value) => *value,
			ProjectionInput::Owned(value) => value,
		};
		self.transition
			.project(current, self.prefix.first, |previous| {
				self.prefix.path.project(ProjectionInput::Owned(previous))
			})
	}
}

impl<First, E> StateChain<First, First, E> {
	/// Starts a typed path at its oldest supported version.
	pub fn new(version: u32) -> Result<Self, StateSchemaError<E>> {
		if version == 0 {
			return Err(StateSchemaError::VersionIsZero);
		}
		Ok(Self {
			first: version,
			current: version,
			reversible: true,
			path: Box::new(Identity),
		})
	}
}

impl<First, Current, E> StateChain<First, Current, E> {
	/// Appends the next supported version. Version tags must increase and may have gaps.
	pub fn extend<Next: 'static>(
		self,
		version: u32,
		step: StateStep<Current, Next, E>,
	) -> Result<StateChain<First, Next, E>, StateSchemaError<E>>
	where
		First: 'static,
		Current: 'static,
		E: 'static,
	{
		let transition = Transition::new(
			StepVersions {
				previous: self.current,
				current: version,
			},
			step,
		)?;
		Ok(StateChain {
			first: self.first,
			current: version,
			reversible: self.reversible && transition.step.reversible(),
			path: Box::new(ExtendedPath {
				prefix: self,
				transition,
			}),
		})
	}

	/// Converts the oldest supported value into the current one.
	pub fn upgrade(&self, first: First) -> Result<Current, StateSchemaError<E>> {
		self.path.upgrade(first)
	}

	/// Projects into the concrete starting version and checks the complete
	/// return path. The original representation is cloned for verification.
	pub fn downgrade(&self, value: &Current) -> Result<First, StateSchemaError<E>>
	where
		First: Clone,
	{
		if !self.reversible {
			return Err(StateSchemaError::UnsupportedWriteVersion {
				version: self.first,
			});
		}
		self.path
			.project(ProjectionInput::Borrowed(value))
			.map(|(first, _)| first)
	}
}
