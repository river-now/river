import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import {
	generateRandomTextId,
	RANDOM_TEXT_ID_ALPHABETS,
} from "../../id/random-text/index.ts";
import type { RandomTextIdError } from "../../id/random-text/index.ts";
import {
	captureBinding,
	captureReply,
	checkIdentifier,
	checkText,
	decodeSlot,
	ownerDetached,
} from "./contract.ts";

/** Stable, nonempty application identifiers. Keep credentials out of these values. */
export type SubmissionBinding = {
	/** Operation under the original business rules. */
	readonly operation: string;
	/** Logical destination of the command. */
	readonly destination: string;
	/** Stable owner scope, independent of transient credentials. */
	readonly scope: string;
	/** Identifies the encoding and meaning of the reference and command. */
	readonly format: string;
};

/** One application-defined action. Preserve the entire reference across attempts. */
export type SubmissionReference = SubmissionBinding & {
	/** Nonempty opaque text. Use a fresh reference for each new intent. */
	readonly reference: string;
};

/** Immutable input for a single intentional action. */
export type SubmissionCommand = SubmissionReference & {
	/** Lossless text encoding of all inputs, including preconditions. */
	readonly command: string;
};

/**
 * Use `not-dispatched` only when no transmission from this attempt could have
 * reached the operation. This result preserves uncertainty from earlier
 * attempts. A transport can send multiple copies and deliver only the last
 * reply. One server's refusal cannot exclude earlier execution. Use `settled`
 * only for a definitive result of the original action. All other replies are
 * `unresolved`.
 */
export type SubmissionReply<A> = {
	/** A refusal of this attempt alone cannot resolve a prior attempt. */
	readonly kind: "not-dispatched" | "unresolved" | "settled";
	/** Application result for this attempt. Supply undefined explicitly for a void operation. */
	readonly value: A;
};

/** Acquire current credentials in this function. Check the owner again after any asynchronous preparation. */
export type SubmissionSender<A, E = never, R = never> = (
	submission: SubmissionCommand,
) => Effect.Effect<SubmissionReply<A>, E, R>;

/** Failure of preparation, storage coordination, recovery or local dispatch control. */
export type SubmissionError =
	| {
			/** A stale owner cannot dispatch or replace another owner's data. */
			readonly kind:
				| "invalid-submission"
				| "invalid-reply"
				| "invalid-slot"
				| "binding-mismatch"
				| "owner-detached"
				| "slot-changed"
				| "unverified-command"
				| "submission-busy"
				| "submission-closed";
	  }
	| {
			/** A durable change requires a fresh revision. */
			readonly kind: "revision-unavailable";
			/** Failure from the secure generator. */
			readonly cause: RandomTextIdError;
	  };

/** Retire after authoritative resolution or explicit abandonment. This cannot cancel a server operation. */
export type SubmissionRecovery<E = never, R = never> = {
	/** Lookup input without the private command. Check access at the service. */
	readonly reference: SubmissionReference;
	/**
	 * Close local dispatch and remove this entry. Retry on storage failure.
	 * A detached owner cannot start cleanup. A change already in progress may
	 * commit after detachment. Reopen the slot under the original owner to check.
	 */
	readonly retire: Effect.Effect<void, SubmissionError | E, R>;
};

/** All handles from one loaded command share local status, dispatch and retirement.
 * Separate slot openings can race. The service must enforce business invariants. */
export type PreparedSubmission<
	A,
	SendError = never,
	SendServices = never,
	StoreError = never,
	StoreServices = never,
> = SubmissionRecovery<StoreError, StoreServices> & {
	/** Each run explicitly attempts the same command. Failures after sender entry leave the action unresolved. */
	readonly attempt: Effect.Effect<
		SubmissionReply<A>,
		SendError | StoreError | SubmissionError,
		SendServices | StoreServices
	>;
	/** Current local knowledge. Retirement does not establish any server outcome. */
	readonly status: () => SubmissionState["kind"];
};

/** Bind a changing session to a signal and abort it on account change. Omit the signal only for a fixed owner. */
export type SubmissionOwner = {
	/** Stable identifiers for this owner and operation. */
	readonly binding: SubmissionBinding;
	/** Detachment blocks new sends and storage changes and suppresses late replies. Work in progress may finish. */
	readonly lifetime?: AbortSignal;
};

/** The application chooses a fresh reference and encodes the command once per intentional action. */
export type SubmissionInput<A, E = never, R = never> = {
	/** A complete opaque reference, such as a server ID or an encoded tuple with a random ID. */
	readonly reference: string;
	/** Exact command text, including units, resource and preconditions. */
	readonly command: string;
	/** The only dispatch path on this handle. */
	readonly sendFn: SubmissionSender<A, E, R>;
};

/** One bounded slot. Keep the revision even when empty. Never reuse a revision after eviction or reset. */
export type SubmissionSlotValue =
	| {
			/** An empty slot can receive a new intent. */
			readonly kind: "vacant";
			/** An initial revision must identify this incarnation of the slot. */
			readonly revision: string;
	  }
	| (SubmissionReference & {
			/** Only lookup is possible after restart. */
			readonly kind: "reference";
			/** Revision of the saved reference. */
			readonly revision: string;
	  })
	| (SubmissionCommand & {
			/** Restoring dispatch also requires independent verification. */
			readonly kind: "command";
			/** Revision of the saved command. */
			readonly revision: string;
	  });

/** Atomic change to exactly one slot. */
export type SubmissionSlotChange = {
	/** Compare against the current revision in the same atomic operation. */
	readonly expectedRevision: string;
	/** Store this entire value on a match. */
	readonly replacement: SubmissionSlotValue;
};

/**
 * Bind the store to a fixed owner and slot. Bound bytes and slot count.
 * Never evict pending work to accept another submission. Fail a save at capacity.
 * A reset needs a new initial revision.
 * A store that cannot provide atomic conditional updates
 * cannot coordinate concurrent owners.
 */
export type SubmissionStore<E = never, R = never> = {
	/** Each run must read the latest durable value. Decode stored data as plain data. */
	readonly read: Effect.Effect<unknown, E, R>;
	/** Return true only after durable replacement, false on mismatch. Fail on an unknown outcome. */
	readonly compareExchangeFn: (
		change: SubmissionSlotChange,
	) => Effect.Effect<boolean, E, R>;
};

/** A loaded slot never dispatches automatically. An occupied slot cannot prepare a replacement. */
export type SubmissionSlot<E = never, R = never> =
	| {
			/** One intent can win the conditional save against this vacancy. */
			readonly kind: "vacant";
			/** Capture now. The first attempt must save before the sender runs. */
			readonly prepare: <A, SendError, SendServices>(
				input: SubmissionInput<A, SendError, SendServices> & {
					/** Choose the data that the application permits the store to retain. */
					readonly retain: "reference" | "command";
				},
			) => Result.Result<
				PreparedSubmission<A, SendError, SendServices, E, R>,
				SubmissionError
			>;
	  }
	| (SubmissionRecovery<E, R> & {
			/** The store has no command. */
			readonly kind: "reference";
	  })
	| (SubmissionRecovery<E, R> & {
			/** The saved command is untrusted until verified. */
			readonly kind: "command";
			/** Verify the entire original submission against trusted evidence before restoring dispatch. */
			readonly restore: <
				A,
				SendError,
				SendServices,
				VerifyError,
				VerifyServices,
			>(input: {
				/** Decoding or comparing a digest in the same untrusted entry cannot establish authenticity. */
				readonly verifyFn: (
					submission: SubmissionCommand,
				) => Effect.Effect<boolean, VerifyError, VerifyServices>;
				/** Dispatch the verified input under its original semantics. */
				readonly sendFn: SubmissionSender<A, SendError, SendServices>;
			}) => Effect.Effect<
				PreparedSubmission<A, SendError, SendServices, E, R>,
				SubmissionError | VerifyError,
				VerifyServices
			>;
	  });

type RetryState = "prepared" | "unresolved";
type SubmissionState =
	| { readonly kind: RetryState }
	| { readonly kind: "saving" }
	| { readonly kind: "sending" }
	| { readonly kind: "settled" }
	| { readonly kind: "closed" };

function failure(
	kind: Exclude<SubmissionError["kind"], "revision-unavailable">,
): SubmissionError {
	return { kind };
}

function newRevision(): Result.Result<string, SubmissionError> {
	return Result.mapError(
		generateRandomTextId({
			alphabet: RANDOM_TEXT_ID_ALPHABETS.base64Url,
			length: Math.ceil(256 / 6),
		}),
		(cause): SubmissionError => {
			return { kind: "revision-unavailable", cause };
		},
	);
}

function captureReference({
	operation,
	destination,
	scope,
	format,
	reference,
}: SubmissionCommand): SubmissionReference {
	return Object.freeze({ operation, destination, scope, format, reference });
}

// An application getter can throw or detach the owner before it returns.
function captureWhileAttached<A>(
	lifetime: AbortSignal | undefined,
	captureFn: () => A | undefined,
	invalid: "invalid-slot" | "invalid-submission" = "invalid-submission",
): Result.Result<A, SubmissionError> {
	if (ownerDetached(lifetime)) {
		return Result.fail(failure("owner-detached"));
	}
	const captured = Result.try(captureFn);
	if (ownerDetached(lifetime)) {
		return Result.fail(failure("owner-detached"));
	}
	return Result.isFailure(captured) || captured.success === undefined
		? Result.fail(failure(invalid))
		: Result.succeed(captured.success);
}

function captureOwner(input: SubmissionOwner) {
	const observed = Result.try(() => {
		const lifetime = input.lifetime;
		if (typeof ownerDetached(lifetime) !== "boolean") {
			throw new TypeError("Expected an AbortSignal.");
		}
		return lifetime;
	});
	if (Result.isFailure(observed)) {
		return Result.fail(failure("invalid-submission"));
	}
	const lifetime = observed.success;
	return captureWhileAttached(lifetime, () => {
		const binding = captureBinding(input.binding);
		return binding === undefined ? undefined : { binding, lifetime };
	});
}

function captureCommand<A, E, R>(
	binding: SubmissionBinding,
	{ reference, command, sendFn }: SubmissionInput<A, E, R>,
) {
	if (
		!checkIdentifier(reference) ||
		!checkText(command) ||
		typeof sendFn !== "function"
	) {
		return undefined;
	}
	return {
		submission: Object.freeze({ ...binding, reference, command }),
		sendFn,
	};
}

type Persistence<E, R> = {
	readonly confirm: Effect.Effect<void, SubmissionError | E, R>;
	readonly clear: Effect.Effect<void, SubmissionError | E, R>;
};

// Check the owner before invoking application code and again before delivering
// application data, including typed errors. Interruptions still interrupt the fiber.
function whileAttached<A, E, R>(
	lifetime: AbortSignal | undefined,
	runFn: () => Effect.Effect<A, E, R>,
): Effect.Effect<A, E | SubmissionError, R> {
	return Effect.gen(function* () {
		if (ownerDetached(lifetime)) {
			return yield* Effect.fail(failure("owner-detached"));
		}
		const result = yield* Effect.result(runFn());
		if (ownerDetached(lifetime)) {
			return yield* Effect.fail(failure("owner-detached"));
		}
		return yield* Effect.fromResult(result);
	});
}

// Reading application properties can itself detach the owner.
function decodeWhileAttached<A>(
	lifetime: AbortSignal | undefined,
	decodeFn: () => A | undefined,
	invalid: "invalid-slot" | "invalid-reply",
): Effect.Effect<A, SubmissionError> {
	return whileAttached(lifetime, () => {
		const value = decodeFn();
		return value === undefined
			? Effect.fail(failure(invalid))
			: Effect.succeed(value);
	});
}

function createDispatch<StoreError, StoreServices>(input: {
	readonly submission: SubmissionCommand;
	readonly lifetime: AbortSignal | undefined;
	readonly persistence: Persistence<StoreError, StoreServices>;
	readonly initial: RetryState;
}) {
	const { submission, lifetime, persistence } = input;
	let state: SubmissionState = { kind: input.initial };

	const retire = whileAttached(lifetime, () => {
		if (state.kind === "saving" || state.kind === "sending") {
			return Effect.fail(failure("submission-busy"));
		}
		state = { kind: "closed" };
		return persistence.clear;
	});
	function checkClosed() {
		return state.kind === "closed" || state.kind === "settled";
	}
	function bind<A, E, R>(
		sendFn: SubmissionSender<A, E, R>,
	): PreparedSubmission<A, E, R, StoreError, StoreServices> {
		const attempt = Effect.acquireUseRelease(
			Effect.suspend((): Effect.Effect<RetryState, SubmissionError> => {
				if (ownerDetached(lifetime)) {
					return Effect.fail(failure("owner-detached"));
				}
				switch (state.kind) {
					case "closed":
					case "settled":
						return Effect.fail(failure("submission-closed"));
					case "saving":
					case "sending":
						return Effect.fail(failure("submission-busy"));
					case "prepared":
					case "unresolved": {
						const previous = state.kind;
						state = { kind: "saving" };
						return Effect.succeed(previous);
					}
				}
			}),
			() => {
				return Effect.gen(function* () {
					yield* whileAttached(lifetime, () => persistence.confirm);
					const raw = yield* whileAttached(lifetime, () => {
						state = { kind: "sending" };
						return sendFn(submission);
					});
					return yield* decodeWhileAttached(
						lifetime,
						() => captureReply(raw),
						"invalid-reply",
					);
				});
			},
			(previous, exit) => {
				return Effect.sync(() => {
					if (state.kind === "saving") {
						state = { kind: previous };
					} else if (Exit.isFailure(exit)) {
						state = { kind: "unresolved" };
					} else {
						state = {
							kind:
								exit.value.kind === "not-dispatched"
									? previous
									: exit.value.kind,
						};
					}
				});
			},
		);
		return Object.freeze({
			reference: captureReference(submission),
			status: () => state.kind,
			attempt,
			retire,
		});
	}
	return { bind, checkClosed, retire };
}

/**
 * Capture one command in memory. Losing this process loses the local recovery
 * path. Use openSubmissionSlot when the application permits persistent recovery.
 * Each run of `attempt` invokes the sender at most once. The transport may
 * transmit the same command more than once. A sender failure or
 * interruption after entry leaves the action unresolved. The library never
 * retries automatically. Keep credentials out of the reference and command.
 */
export function prepareSubmission<A, E, R>(
	input: SubmissionOwner & SubmissionInput<A, E, R>,
): Result.Result<PreparedSubmission<A, E, R>, SubmissionError> {
	const owner = captureOwner(input);
	if (Result.isFailure(owner)) {
		return Result.fail(owner.failure);
	}
	const { binding, lifetime } = owner.success;
	return Result.map(
		captureWhileAttached(lifetime, () => captureCommand(binding, input)),
		({ submission, sendFn }) => {
			return createDispatch({
				submission,
				lifetime,
				initial: "prepared",
				persistence: { confirm: Effect.void, clear: Effect.void },
			}).bind(sendFn);
		},
	);
}

type Saved = Exclude<SubmissionSlotValue, { kind: "vacant" }>;

type SaveState =
	| { readonly kind: "unstarted" | "uncertain"; readonly vacancy: string }
	| { readonly kind: "confirmed" };

function matchesSaved(input: {
	expected: Saved;
	current: SubmissionSlotValue;
}): boolean {
	const { expected, current } = input;
	return (
		current.kind !== "vacant" &&
		current.revision === expected.revision &&
		current.operation === expected.operation &&
		current.destination === expected.destination &&
		current.scope === expected.scope &&
		current.format === expected.format &&
		current.reference === expected.reference &&
		(current.kind === "command"
			? expected.kind === "command" &&
				current.command === expected.command
			: expected.kind === "reference")
	);
}

function slotPersistence<E, R>(input: {
	readonly store: SubmissionStore<E, R>;
	readonly lifetime: AbortSignal | undefined;
	readonly read: Effect.Effect<SubmissionSlotValue, SubmissionError | E, R>;
	readonly saved: Saved;
	readonly vacancy?: string;
}): Persistence<E, R> {
	const { store, read, saved, vacancy, lifetime } = input;
	let save: SaveState =
		vacancy === undefined
			? { kind: "confirmed" }
			: { kind: "unstarted", vacancy };
	function replace(change: SubmissionSlotChange) {
		return Effect.flatMap(
			whileAttached(lifetime, () => store.compareExchangeFn(change)),
			(installed) => {
				return typeof installed === "boolean"
					? Effect.succeed(installed)
					: Effect.fail(failure("invalid-slot"));
			},
		);
	}
	const confirm = Effect.gen(function* () {
		if (save.kind !== "unstarted") {
			// A lost acknowledgement can leave our exact write in the slot.
			const current = yield* read;
			if (matchesSaved({ expected: saved, current })) {
				save = { kind: "confirmed" };
				return;
			}
			if (
				save.kind === "confirmed" ||
				current.kind !== "vacant" ||
				current.revision !== save.vacancy
			) {
				return yield* Effect.fail(failure("slot-changed"));
			}
		}
		const expectedRevision = save.vacancy;
		save = { kind: "uncertain", vacancy: expectedRevision };
		const installed = yield* replace({
			expectedRevision,
			replacement: saved,
		});
		// A delayed earlier save can win the race with this one.
		if (
			installed !== true &&
			!matchesSaved({ expected: saved, current: yield* read })
		) {
			return yield* Effect.fail(failure("slot-changed"));
		}
		save = { kind: "confirmed" };
	});
	const clear = Effect.gen(function* () {
		if (save.kind === "unstarted") {
			return;
		}
		const revision = yield* Effect.fromResult(newRevision());
		const replacement = Object.freeze({
			kind: "vacant" as const,
			revision,
		});
		// Fence a delayed first save even if its caller stopped waiting for it.
		if (
			save.kind === "uncertain" &&
			(yield* replace({
				expectedRevision: save.vacancy,
				replacement,
			}))
		) {
			return;
		}
		yield* replace({
			expectedRevision: saved.revision,
			replacement,
		});
	});
	return { confirm, clear };
}

/**
 * Open one application-owned storage slot. The store must preserve conditional
 * updates across tabs and restarts. Inspect a saved reference before choosing
 * recovery or abandonment. Each explicit attempt confirms the durable entry
 * again. Deletion cannot recall a send that another owner has already started.
 * A saved entry may predate dispatch or outlast a successful reply. Resolve it
 * with the service or explicitly abandon recovery before clearing it. Losing
 * the entry cannot establish whether the service committed an action.
 */
export function openSubmissionSlot<E, R>(
	input: SubmissionOwner & {
		/** Storage for a single outstanding action. */
		readonly store: SubmissionStore<E, R>;
	},
): Effect.Effect<SubmissionSlot<E, R>, E | SubmissionError, R> {
	const owner = captureOwner(input);
	if (Result.isFailure(owner)) {
		return Effect.fail(owner.failure);
	}
	const { binding, lifetime } = owner.success;
	const capturedStore = captureWhileAttached(
		lifetime,
		() => {
			const source = input.store;
			const read = source?.read;
			const replaceFn = source?.compareExchangeFn;
			if (!Effect.isEffect(read) || typeof replaceFn !== "function") {
				return undefined;
			}
			return { read, compareExchangeFn: replaceFn.bind(source) };
		},
		"invalid-slot",
	);
	if (Result.isFailure(capturedStore)) {
		return Effect.fail(capturedStore.failure);
	}
	const store = capturedStore.success;
	const read = Effect.gen(function* () {
		const raw = yield* whileAttached(lifetime, () => store.read);
		const value = yield* decodeWhileAttached(
			lifetime,
			() => decodeSlot(raw),
			"invalid-slot",
		);
		if (
			value.kind !== "vacant" &&
			(value.operation !== binding.operation ||
				value.destination !== binding.destination ||
				value.scope !== binding.scope ||
				value.format !== binding.format)
		) {
			return yield* Effect.fail(failure("binding-mismatch"));
		}
		return value;
	});
	return Effect.map(read, (slot): SubmissionSlot<E, R> => {
		if (slot.kind === "vacant") {
			return {
				kind: "vacant",
				prepare: (request) => {
					const captured = captureWhileAttached(lifetime, () => {
						const retain = request.retain;
						if (retain !== "reference" && retain !== "command") {
							return undefined;
						}
						const command = captureCommand(binding, request);
						return command === undefined
							? undefined
							: { retain, ...command };
					});
					if (Result.isFailure(captured)) {
						return Result.fail(captured.failure);
					}
					const { submission, retain, sendFn } = captured.success;
					return Result.map(newRevision(), (revision) => {
						const saved: Saved =
							retain === "command"
								? Object.freeze({
										kind: retain,
										revision,
										...submission,
									})
								: Object.freeze({
										kind: retain,
										revision,
										...captureReference(submission),
									});
						return createDispatch({
							submission,
							lifetime,
							initial: "prepared",
							persistence: slotPersistence({
								store,
								lifetime,
								read,
								saved,
								vacancy: slot.revision,
							}),
						}).bind(sendFn);
					});
				},
			};
		}
		const persistence = slotPersistence({
			store,
			lifetime,
			read,
			saved: slot,
		});
		const reference = Object.freeze({
			...binding,
			reference: slot.reference,
		});
		if (slot.kind === "reference") {
			return {
				kind: "reference",
				reference,
				retire: whileAttached(lifetime, () => persistence.clear),
			};
		}
		const submission = Object.freeze({
			...reference,
			command: slot.command,
		});
		const dispatch = createDispatch({
			submission,
			lifetime,
			persistence,
			initial: "unresolved",
		});
		return {
			kind: "command",
			reference,
			retire: dispatch.retire,
			restore: (request) => {
				const captured = captureWhileAttached(lifetime, () => {
					const { verifyFn, sendFn } = request;
					return typeof verifyFn === "function" &&
						typeof sendFn === "function"
						? { verifyFn, sendFn }
						: undefined;
				});
				return Effect.gen(function* () {
					if (ownerDetached(lifetime)) {
						return yield* Effect.fail(failure("owner-detached"));
					}
					const { verifyFn, sendFn } =
						yield* Effect.fromResult(captured);
					if (dispatch.checkClosed()) {
						return yield* Effect.fail(failure("submission-closed"));
					}
					const verified = yield* whileAttached(lifetime, () =>
						verifyFn(submission),
					);
					if (dispatch.checkClosed()) {
						return yield* Effect.fail(failure("submission-closed"));
					}
					if (verified !== true) {
						return yield* Effect.fail(
							failure("unverified-command"),
						);
					}
					return dispatch.bind(sendFn);
				});
			},
		};
	});
}
