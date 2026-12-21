import * as Cause from "effect/Cause";
import * as Clock from "effect/Clock";
import * as Context from "effect/Context";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { createJoinableScope } from "primitives-ts/__internal";

export { MAX_TIMER_MILLIS } from "primitives-ts/__internal";

/** A failing diagnostic sink must never interrupt cleanup or prevent
 * delivery to an independent event subscriber. */
export function reportDiagnostic(...messages: ReadonlyArray<string>): void {
	Result.try(() => console.error(...messages));
}

function defaultCleanupErrorHandler(): void {
	reportDiagnostic("A Vorma cleanup failed.");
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
	scope: Scope.Scope,
	cleanupFn: () => unknown,
	onCleanupErrorFn: (cause: unknown) => void = defaultCleanupErrorHandler,
): void {
	function runSyncCleanup(): void {
		const outcome = Result.try(cleanupFn);
		if (Result.isFailure(outcome)) {
			onCleanupErrorFn(outcome.failure);
		}
	}
	if (scope.state._tag === "Closed") {
		runSyncCleanup();
		return;
	}
	Effect.runSync(Scope.addFinalizer(scope, Effect.sync(runSyncCleanup)));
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
	runCleanup(closing, onCleanupErrorFn);
}

/** Start cleanup independently, including when the caller itself must be interrupted. */
export function runCleanup(
	cleanup: Effect.Effect<void>,
	onCleanupErrorFn: (cause: unknown) => void = defaultCleanupErrorHandler,
): void {
	Effect.runCallback(cleanup, {
		onExit: (exit) => {
			if (Exit.isFailure(exit) && !Cause.hasInterruptsOnly(exit.cause)) {
				onCleanupErrorFn(Cause.squash(exit.cause));
			}
		},
	});
}

/** An application resource ends when its last holder releases it or its owner closes. */
export function createRetainedResource(input: {
	readonly owner: Scope.Scope;
	readonly dispose: Effect.Effect<void>;
}): { readonly retain: () => (() => void) | undefined } {
	const lifetime = createJoinableScope(input.owner);
	runCleanup(Scope.addFinalizer(lifetime.scope, input.dispose));
	let holds = 0;

	function retain(): (() => void) | undefined {
		if (checkScopeClosed(lifetime.scope) || checkScopeClosed(input.owner)) {
			return undefined;
		}
		holds += 1;
		let released = false;
		return () => {
			if (released || checkScopeClosed(lifetime.scope)) {
				return;
			}
			released = true;
			holds -= 1;
			if (holds === 0) {
				runCleanup(lifetime.close(Exit.void));
			}
		};
	}

	return { retain };
}

/** A reusable single-slot Effect timer backed by `Clock.sleep`. Both
 * callbacks can run before schedule returns. Cancellation is silent. */
export type ClientTimerHandle = {
	readonly schedule: (
		delayMillis: number,
		onFireFn: () => void,
		onFailureFn: (cause: unknown) => void,
	) => void;
	readonly cancel: () => void;
};

/** Effect v4 structured concurrency runtime owned by one Vorma client instance. */
export type ClientRuntime = {
	/** Interrupt independent tasks together before waiting for any cleanup. */
	readonly taskScope: Scope.Closeable;
	readonly provideServices: <A, E, R>(
		effect: Effect.Effect<A, E, R>,
	) => Effect.Effect<A, E>;
	/** Runs with client services. The caller and the client task scope or
	 * its supplied child scope both wait for cancellation to finish. */
	readonly runTask: <A, E>(
		task: Effect.Effect<A, E>,
		owner?: Scope.Scope,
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
	function stopped(): boolean {
		return checkScopeClosed(tasks) || checkScopeClosed(scope);
	}

	const groups = new WeakMap<Scope.Closeable, Scope.Closeable>();

	function supervise<A, E>(
		effect: Effect.Effect<A, E, any>,
		owner: Scope.Closeable = scope,
	): Effect.Effect<A, E> {
		return Effect.withFiber((fiber) => {
			if (stopped() || checkScopeClosed(owner)) {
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

	function runTask<A, E>(
		task: Effect.Effect<A, E>,
		owner: Scope.Scope = tasks,
	): Effect.Effect<A, E> {
		// A synchronous loader must be able to complete without another
		// scheduler turn. Register the child before application code runs
		// because it can close the owner while the fork is starting.
		const supervised = Effect.withFiber((fiber) => {
			if (stopped() || checkScopeClosed(owner)) {
				return Effect.interrupt;
			}
			Fiber.runIn(fiber, owner);
			return provideServices(task);
		});
		return Effect.acquireUseRelease(
			Effect.forkChild(supervised, { startImmediately: true }),
			Fiber.join,
			(fiber) => Fiber.interrupt(fiber),
		);
	}

	function forkInScope<A, E>(
		ownerScope: Scope.Closeable,
		effect: Effect.Effect<A, E, any>,
		options?: { readonly onExit?: (exit: Exit.Exit<A, E>) => void },
	): Fiber.Fiber<A, E> | undefined {
		if (checkScopeClosed(ownerScope) || stopped()) {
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
			| { readonly kind: "starting" }
			| {
					readonly kind: "scheduled";
					readonly fiber: Fiber.Fiber<void, never>;
			  };
		let slot: TimerSlot = { kind: "idle" };

		function replace(next: TimerSlot): void {
			const previous = slot;
			slot = next;
			if (previous.kind === "scheduled") {
				previous.fiber.interruptUnsafe();
			}
		}

		return {
			schedule: (delayMillis, onFireFn, onFailureFn) => {
				// Prior cleanup, service lookup, and sleep itself can cancel
				// this request or replace it before the fiber is returned.
				const starting = { kind: "starting" } as const;
				replace(starting);
				if (slot !== starting) {
					return;
				}
				const launched = Result.try(() => {
					return forkInScope(
						ownerScope,
						Effect.sleep(Duration.millis(delayMillis)),
					);
				});
				if (Result.isFailure(launched)) {
					if (slot === starting) {
						slot = { kind: "idle" };
						if (!checkScopeClosed(ownerScope) && !stopped()) {
							onFailureFn(launched.failure);
						}
					}
					return;
				}
				const fiber = launched.success;
				if (slot !== starting) {
					fiber?.interruptUnsafe();
					return;
				}
				if (fiber === undefined) {
					slot = { kind: "idle" };
					return;
				}
				const scheduled = { kind: "scheduled", fiber } as const;
				slot = scheduled;
				// addObserver runs immediately for an already completed sleep.
				fiber.addObserver((exit) => {
					if (slot !== scheduled) {
						return;
					}
					slot = { kind: "idle" };
					if (checkScopeClosed(ownerScope) || stopped()) {
						return;
					}
					if (Exit.isFailure(exit)) {
						onFailureFn(Cause.squash(exit.cause));
						return;
					}
					const fired = Result.try(onFireFn);
					if (Result.isFailure(fired)) {
						onFailureFn(fired.failure);
					}
				});
			},
			cancel: () => replace({ kind: "idle" }),
		};
	}

	return {
		taskScope: tasks,
		provideServices,
		runTask,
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
