import * as Cause from "effect/Cause";
import * as Clock from "effect/Clock";
import * as Context from "effect/Context";
import * as Deferred from "effect/Deferred";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";

export { MAX_TIMER_MILLIS } from "primitives-ts/__internal";

function defaultCleanupErrorHandler(cause: unknown): void {
	console.error("A Vorma cleanup failed.", cause);
}

/** Reports whether an Effect `Scope` has already closed. */
export function checkScopeClosed(scope: Scope.Scope): boolean {
	return scope.state._tag === "Closed";
}

/**
 * Registers a synchronous cleanup finalizer on `scope`, isolating any thrown
 * error through `onCleanupErrorFn`. If `scope` is already closed, the cleanup
 * runs immediately.
 */
export function addSyncFinalizer(
	scope: Scope.Closeable,
	cleanupFn: () => unknown,
	onCleanupErrorFn: (cause: unknown) => void = defaultCleanupErrorHandler,
): void {
	function runCleanup(): void {
		const outcome = Result.try(cleanupFn);
		if (Result.isFailure(outcome)) {
			onCleanupErrorFn(outcome.failure);
		}
	}
	if (scope.state._tag === "Closed") {
		runCleanup();
		return;
	}
	Effect.runSync(Scope.addFinalizer(scope, Effect.sync(runCleanup)));
}

/**
 * Closes a `Scope.Closeable`, running all synchronous finalizers synchronously
 * and letting any asynchronous finalizers complete without throwing.
 */
export function closeScope(
	scope: Scope.Closeable,
	onCleanupErrorFn: (cause: unknown) => void = defaultCleanupErrorHandler,
): void {
	const closing = Scope.closeUnsafe(scope, Exit.void);
	if (closing === undefined) {
		return;
	}
	Effect.runCallback(closing, {
		onExit: (exit) => {
			if (Exit.isFailure(exit) && !Cause.hasInterruptsOnly(exit.cause)) {
				onCleanupErrorFn(Cause.squash(exit.cause));
			}
		},
	});
}

/** An application resource ends when its last holder releases it or its owner closes. */
export function createRetainedResource(input: {
	readonly owner: Scope.Closeable;
	readonly dispose: Effect.Effect<void>;
}): { readonly retain: () => (() => void) | undefined } {
	const lifetime = Scope.forkUnsafe(input.owner);
	let state:
		| { readonly kind: "open"; holds: number }
		| {
				readonly kind: "releasing";
				readonly done: Deferred.Deferred<void>;
		  } = { kind: "open", holds: 0 };

	// Keep the child attached only until cleanup completes. If the owner
	// closes during cleanup it must wait before releasing application services.
	Effect.runCallback(
		Scope.addFinalizer(
			lifetime,
			Effect.suspend(() => {
				return state.kind === "open"
					? input.dispose
					: Deferred.await(state.done);
			}),
		),
	);

	function retain(): (() => void) | undefined {
		if (state.kind !== "open" || checkScopeClosed(input.owner)) {
			return undefined;
		}
		state.holds += 1;
		let released = false;
		return () => {
			if (
				released ||
				state.kind !== "open" ||
				checkScopeClosed(lifetime)
			) {
				return;
			}
			released = true;
			state.holds -= 1;
			if (state.holds !== 0) {
				return;
			}
			const done = Deferred.makeUnsafe<void>();
			state = { kind: "releasing", done };
			Effect.runCallback(input.dispose, {
				onExit: (exit) => {
					Deferred.doneUnsafe(done, exit);
					closeScope(lifetime);
				},
			});
		};
	}

	return { retain };
}

/** A reusable single-slot Effect timer backed by `Clock.sleep`. */
export type ClientTimerHandle = {
	readonly schedule: (delayMillis: number, onFire: () => void) => void;
	readonly cancel: () => void;
	readonly checkPending: () => boolean;
};

/** Effect v4 structured concurrency runtime owned by one Vorma client instance. */
export type ClientRuntime = {
	readonly provideServices: <A, E, R>(
		effect: Effect.Effect<A, E, R>,
	) => Effect.Effect<A, E>;
	readonly runCallback: <A, E>(
		effect: Effect.Effect<A, E, any>,
		options?: { readonly onExit?: (exit: Exit.Exit<A, E>) => void },
	) => () => void;
	/**
	 * Forks an Effect fiber tied to `ownerScope`. Closing `ownerScope`
	 * interrupts any still-live fibers synchronously, and completed fibers
	 * detach automatically without retaining scope finalizers.
	 */
	readonly forkInScope: <A, E>(
		ownerScope: Scope.Closeable,
		effect: Effect.Effect<A, E, any>,
		options?: { readonly onExit?: (exit: Exit.Exit<A, E>) => void },
	) => Fiber.Fiber<A, E> | undefined;
	readonly monotonicTimeMillis: () => number;
	readonly createTimerHandle: (
		ownerScope?: Scope.Closeable,
	) => ClientTimerHandle;
};

export function createClientRuntime(
	scope: Scope.Closeable,
	getServices: () => Context.Context<never>,
): ClientRuntime {
	// A navigation can end while its interrupted fibers still run finalizers.
	// Register each fiber before application code can reenter client disposal.
	const tasks = Scope.forkUnsafe(scope, "parallel");

	const groups = new WeakMap<Scope.Closeable, Scope.Closeable>();

	function supervise<A, E>(
		effect: Effect.Effect<A, E, any>,
		owner: Scope.Closeable = scope,
	): Effect.Effect<A, E> {
		return Effect.withFiber((fiber) => {
			if (checkScopeClosed(scope) || checkScopeClosed(owner)) {
				return Effect.interrupt;
			}
			Fiber.runIn(fiber, tasks);
			if (owner !== scope) {
				// Interrupt all siblings together. The client waits for cleanup
				// even when the shorter-lived owner must release immediately.
				let group = groups.get(owner);
				if (group === undefined) {
					const created = Scope.makeUnsafe("parallel");
					groups.set(owner, created);
					addSyncFinalizer(owner, () => closeScope(created));
					group = created;
				}
				Fiber.runIn(fiber, group);
			}
			return effect as Effect.Effect<A, E>;
		});
	}

	function runCallback<A, E>(
		effect: Effect.Effect<A, E, any>,
		options?: { readonly onExit?: (exit: Exit.Exit<A, E>) => void },
	): () => void {
		return Effect.runCallbackWith(getServices())(
			supervise(effect),
			options?.onExit === undefined
				? undefined
				: { onExit: options.onExit },
		);
	}

	function provideServices<A, E, R>(
		effect: Effect.Effect<A, E, R>,
	): Effect.Effect<A, E> {
		return Effect.suspend(() => {
			return Effect.provideContext(
				effect as Effect.Effect<A, E, never>,
				getServices(),
			);
		});
	}

	function forkInScope<A, E>(
		ownerScope: Scope.Closeable,
		effect: Effect.Effect<A, E, any>,
		options?: { readonly onExit?: (exit: Exit.Exit<A, E>) => void },
	): Fiber.Fiber<A, E> | undefined {
		if (checkScopeClosed(ownerScope) || checkScopeClosed(scope)) {
			options?.onExit?.(Exit.interrupt());
			return undefined;
		}
		const fiber = Effect.runForkWith(getServices())(
			supervise(effect, ownerScope),
		);
		if (options?.onExit !== undefined) {
			fiber.addObserver(options.onExit);
		}
		return fiber;
	}

	function createTimerHandle(
		ownerScope: Scope.Closeable = scope,
	): ClientTimerHandle {
		type TimerSlot =
			| { readonly kind: "idle" }
			| {
					readonly kind: "scheduled";
					readonly fiber: Fiber.Fiber<void, never>;
			  };
		let slot: TimerSlot = { kind: "idle" };

		function cancel(): void {
			if (slot.kind !== "scheduled") {
				return;
			}
			const previous = slot.fiber;
			slot = { kind: "idle" };
			previous.interruptUnsafe();
		}

		return {
			schedule: (delayMillis, onFire) => {
				cancel();
				let currentSlot: TimerSlot | undefined;
				const fiber = forkInScope(
					ownerScope,
					Effect.sleep(Duration.millis(delayMillis)).pipe(
						Effect.andThen(
							Effect.sync(() => {
								if (slot !== currentSlot) {
									return;
								}
								slot = { kind: "idle" };
								onFire();
							}),
						),
					),
					{
						onExit: () => {
							if (slot === currentSlot) {
								slot = { kind: "idle" };
							}
						},
					},
				);
				if (fiber !== undefined) {
					currentSlot = { kind: "scheduled", fiber };
					slot = currentSlot;
				}
			},
			cancel,
			checkPending: () => slot.kind === "scheduled",
		};
	}

	return {
		provideServices,
		runCallback,
		forkInScope,
		monotonicTimeMillis: () => {
			const clock = Context.get(getServices(), Clock.Clock);
			return Duration.toMillis(
				Duration.nanos(clock.monotonicTimeNanosUnsafe()),
			);
		},
		createTimerHandle,
	};
}
