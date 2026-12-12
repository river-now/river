import * as Effect from "effect/Effect";
import type * as Scope from "effect/Scope";
import { createObservableValue } from "../../observable-values/index.ts";

/** A source reports its active registration count and synchronous changes. */
export type ActivitySource = {
	/** Returns the current count. */
	readonly getActiveCount: () => number;
	/** Subscribes to future count changes and returns an independent remover. */
	readonly subscribe: (listener: () => void) => () => void;
};

/** A tracker counts Effect work independently of any indicator's lifetime or timing. */
export type ActivityTracker = ActivitySource & {
	/**
	 * Tracks an Effect until it succeeds, fails, or is interrupted.
	 */
	readonly track: <A, E, R>(
		effect: Effect.Effect<A, E, R>,
	) => Effect.Effect<A, E, R>;
	/**
	 * Registers one active count tied to the surrounding `Scope`, decrementing
	 * automatically when that scope closes.
	 */
	readonly scoped: Effect.Effect<void, never, Scope.Scope>;
};

/**
 * Creates an idle tracker without timers or global state. Every tracked Effect
 * or scoped lease counts independently. Listener failures are routed to
 * `onListenerErrorFn` synchronously. If the reporter throws during registration,
 * the tracker rolls back the count and notifies subscribers before propagating
 * the defect.
 */
export function createActivityTracker(input: {
	readonly onListenerErrorFn: (cause: unknown) => void;
}): ActivityTracker {
	const count = createObservableValue({
		initialValue: 0,
		compareValuesForEqualityFn: ({ left, right }) => left === right,
		onListenerErrorFn: input.onListenerErrorFn,
	});

	const decrement = Effect.sync(() => {
		count.updateValue((value) => value - 1);
	});
	// The observable stores the new count before it calls any listeners. If a
	// reporter throws, acquisition fails before Effect registers the release.
	const increment = Effect.sync(() => {
		count.updateValue((value) => value + 1);
	}).pipe(Effect.onError(() => decrement));

	return {
		getActiveCount: count.getValue,
		subscribe: (listener) => {
			return count.subscribe(() => {
				listener();
			});
		},
		track: <A, E, R>(effect: Effect.Effect<A, E, R>) => {
			return Effect.acquireUseRelease(
				increment,
				() => effect,
				() => decrement,
			);
		},
		scoped: Effect.acquireRelease(increment, () => decrement),
	};
}
