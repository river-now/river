import * as Clock from "effect/Clock";
import * as Data from "effect/Data";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Fiber from "effect/Fiber";
import * as PubSub from "effect/PubSub";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import { MAX_TIMER_MILLIS } from "../../contract.ts";
import { installInChildScope } from "../installation.ts";
import type { ActivitySource } from "./activity-tracker.ts";

export {
	createActivityTracker,
	type ActivitySource,
	type ActivityTracker,
} from "./activity-tracker.ts";

/** Invalid delay or minimum visible duration supplied to `createActivityIndicator`. */
export class ActivityIndicatorConfigError extends Data.TaggedError(
	"ActivityIndicatorConfigError",
)<{
	/** Which timing option (`show`, `hide`, or `minVisible`) failed validation. */
	readonly delay: "show" | "hide" | "minVisible";
	/** Invalid duration in milliseconds supplied by the caller. */
	readonly delayMillis: number;
}> {}

/** Activity changes immediately; visibility follows the configured delays. */
export type ActivityIndicatorState = {
	/** Whether at least one observed source reports active work. */
	readonly isActive: boolean;
	/** Whether the indicator is visible after applying show and hide delays. */
	readonly isVisible: boolean;
};

/** A scoped indicator observes activity sources without owning their work. */
export type ActivityIndicator = {
	/** Reads the current indicator state. */
	readonly getState: Effect.Effect<ActivityIndicatorState>;
	/** Reads the current indicator state synchronously. */
	readonly getStateSync: () => ActivityIndicatorState;
	/**
	 * Stream starting with the current state and emitting every subsequent
	 * distinct state transition until the indicator's scope closes.
	 */
	readonly changes: Stream.Stream<ActivityIndicatorState>;
};

type VisibilityState =
	| { readonly kind: "initializing" }
	| { readonly kind: "hidden" }
	| { readonly kind: "showing"; readonly timer: Fiber.Fiber<void, never> }
	| { readonly kind: "show-unconfirmed" }
	| { readonly kind: "visible"; readonly shownAtNanos: bigint }
	| {
			readonly kind: "hiding";
			readonly shownAtNanos: bigint;
			readonly timer: Fiber.Fiber<void, never>;
	  }
	| { readonly kind: "hide-unconfirmed"; readonly shownAtNanos: bigint }
	| { readonly kind: "disposed" };

type ActivityReading =
	| {
			readonly kind: "current";
			readonly isActive: boolean;
			readonly failures: ReadonlyArray<unknown>;
	  }
	| {
			readonly kind: "superseded";
			readonly failures: ReadonlyArray<unknown>;
	  };

const SNAPSHOT_HIDDEN: ActivityIndicatorState = Object.freeze({
	isActive: false,
	isVisible: false,
});
const SNAPSHOT_SHOWING: ActivityIndicatorState = Object.freeze({
	isActive: true,
	isVisible: false,
});
const SNAPSHOT_VISIBLE: ActivityIndicatorState = Object.freeze({
	isActive: true,
	isVisible: true,
});
const SNAPSHOT_HIDING: ActivityIndicatorState = Object.freeze({
	isActive: false,
	isVisible: true,
});

function getIndicatorSnapshot(
	visibility: VisibilityState,
): ActivityIndicatorState {
	switch (visibility.kind) {
		case "initializing":
		case "hidden":
		case "disposed":
			return SNAPSHOT_HIDDEN;
		case "showing":
		case "show-unconfirmed":
			return SNAPSHOT_SHOWING;
		case "visible":
			return SNAPSHOT_VISIBLE;
		case "hiding":
		case "hide-unconfirmed":
			return SNAPSHOT_HIDING;
	}
}

/**
 * Observes a fixed collection of activity sources using the ambient Effect
 * `Clock` and `Scope`. Continuous activity starts a show delay; once visible,
 * continuous inactivity hides the indicator only after both `hideDelayMillis`
 * since inactivity began and `minVisibleMillis` since the indicator became
 * visible have elapsed. Changes that retain the same active or inactive state
 * do not restart either delay. All three durations must be finite numbers from
 * zero through 2,147,483,647 milliseconds.
 *
 * Closing the surrounding `Scope` cancels any pending delay fiber, removes all
 * source subscriptions, resets the readable state to inactive and hidden
 * without a final notification, and closes the `changes` stream. A failed
 * or interrupted installation releases any subscriptions and pending timers
 * before control returns to the caller.
 */
export function createActivityIndicator(input: {
	readonly sources: ReadonlyArray<ActivitySource>;
	readonly showDelayMillis: number;
	readonly hideDelayMillis: number;
	readonly minVisibleMillis: number;
	readonly onChangeFn?: (state: ActivityIndicatorState) => void;
	readonly onSourceErrorFn: (cause: unknown) => void;
}): Effect.Effect<
	ActivityIndicator,
	ActivityIndicatorConfigError,
	Scope.Scope
> {
	const install = Effect.gen(function* () {
		for (const [delay, delayMillis] of [
			["show", input.showDelayMillis],
			["hide", input.hideDelayMillis],
			["minVisible", input.minVisibleMillis],
		] as const) {
			if (
				!Number.isFinite(delayMillis) ||
				delayMillis < 0 ||
				delayMillis > MAX_TIMER_MILLIS
			) {
				return yield* Effect.fail(
					new ActivityIndicatorConfigError({ delay, delayMillis }),
				);
			}
		}

		const clock = yield* Clock.Clock;
		const context = yield* Effect.context<never>();
		const forkTimer = Effect.runForkWith(context);
		const sources = [...new Set(input.sources)];
		const {
			showDelayMillis,
			hideDelayMillis,
			minVisibleMillis,
			onChangeFn,
			onSourceErrorFn,
		} = input;

		const pubsub = yield* Effect.acquireRelease(
			PubSub.unbounded<ActivityIndicatorState>({ replay: 1 }),
			(queue) => PubSub.shutdown(queue),
		);

		let visibility: VisibilityState = { kind: "initializing" };
		let current = SNAPSHOT_HIDDEN;
		let activityRead:
			| { readonly kind: "idle" }
			| { readonly kind: "reading" } = { kind: "idle" };

		PubSub.publishUnsafe(pubsub, current);

		function publishState(
			next: ActivityIndicatorState,
		): ReadonlyArray<unknown> {
			if (
				current.isActive !== next.isActive ||
				current.isVisible !== next.isVisible
			) {
				current = next;
				PubSub.publishUnsafe(pubsub, next);
				if (onChangeFn !== undefined) {
					const called = Result.try(() => {
						onChangeFn(next);
					});
					if (Result.isFailure(called)) {
						return [called.failure];
					}
				}
			}
			return [];
		}

		function readActivity(): ActivityReading {
			const reading = { kind: "reading" } as const;
			activityRead = reading;
			const failures: Array<unknown> = [];
			for (const source of sources) {
				const count = Result.try(() => source.getActiveCount());
				if (Result.isFailure(count)) {
					failures.push(count.failure);
				}
				if (
					visibility.kind === "disposed" ||
					activityRead !== reading
				) {
					return { kind: "superseded", failures };
				}
				if (Result.isSuccess(count) && count.success > 0) {
					activityRead = { kind: "idle" };
					return { kind: "current", isActive: true, failures };
				}
			}
			activityRead = { kind: "idle" };
			return { kind: "current", isActive: false, failures };
		}

		function reportErrors(failures: ReadonlyArray<unknown>): void {
			const reportingErrors: Array<unknown> = [];
			for (const failure of failures) {
				const reported = Result.try(() => {
					onSourceErrorFn(failure);
				});
				if (Result.isFailure(reported)) {
					reportingErrors.push(reported.failure);
				}
			}
			if (reportingErrors.length > 0) {
				throw new AggregateError(
					reportingErrors,
					"The activity-indicator error handler failed.",
				);
			}
		}

		function scheduleShow(): void {
			const wait =
				showDelayMillis === 0
					? Effect.yieldNow
					: Effect.sleep(Duration.millis(showDelayMillis));
			let scheduled: VisibilityState | undefined;
			const timer = forkTimer(
				Effect.andThen(
					wait,
					Effect.sync(() => {
						if (visibility !== scheduled) {
							return;
						}
						visibility = { kind: "show-unconfirmed" };
						const reading = readActivity();
						if (reading.kind === "superseded") {
							reportErrors(reading.failures);
							return;
						}
						visibility = reading.isActive
							? {
									kind: "visible",
									shownAtNanos:
										clock.monotonicTimeNanosUnsafe(),
								}
							: { kind: "hidden" };
						const changeFailures = publishState(
							getIndicatorSnapshot(visibility),
						);
						reportErrors([...changeFailures, ...reading.failures]);
					}),
				),
			);
			scheduled = { kind: "showing", timer };
			visibility = scheduled;
		}

		function scheduleHide(shownAtNanos: bigint): void {
			const elapsedMillis = Math.max(
				0,
				Duration.toMillis(
					Duration.nanos(
						clock.monotonicTimeNanosUnsafe() - shownAtNanos,
					),
				),
			);
			const remainingMinVisibleMillis = Math.max(
				0,
				minVisibleMillis - elapsedMillis,
			);
			const delayMillis = Math.max(
				hideDelayMillis,
				remainingMinVisibleMillis,
			);
			const wait =
				delayMillis === 0
					? Effect.yieldNow
					: Effect.sleep(Duration.millis(delayMillis));
			let scheduled: VisibilityState | undefined;
			const timer = forkTimer(
				Effect.andThen(
					wait,
					Effect.sync(() => {
						if (visibility !== scheduled) {
							return;
						}
						visibility = {
							kind: "hide-unconfirmed",
							shownAtNanos,
						};
						const reading = readActivity();
						if (reading.kind === "superseded") {
							reportErrors(reading.failures);
							return;
						}
						visibility = reading.isActive
							? { kind: "visible", shownAtNanos }
							: { kind: "hidden" };
						const changeFailures = publishState(
							getIndicatorSnapshot(visibility),
						);
						reportErrors([...changeFailures, ...reading.failures]);
					}),
				),
			);
			scheduled = { kind: "hiding", shownAtNanos, timer };
			visibility = scheduled;
		}

		function reconcileActivity(): void {
			if (
				visibility.kind === "initializing" ||
				visibility.kind === "disposed"
			) {
				return;
			}
			const reading = readActivity();
			if (reading.kind === "superseded") {
				reportErrors(reading.failures);
				return;
			}
			const previous = visibility;
			switch (previous.kind) {
				case "hidden":
					if (reading.isActive) {
						scheduleShow();
					}
					break;
				case "showing":
					if (!reading.isActive) {
						previous.timer.interruptUnsafe();
						visibility = { kind: "hidden" };
					}
					break;
				case "visible":
					if (!reading.isActive) {
						scheduleHide(previous.shownAtNanos);
					}
					break;
				case "hiding":
					if (reading.isActive) {
						previous.timer.interruptUnsafe();
						visibility = {
							kind: "visible",
							shownAtNanos: previous.shownAtNanos,
						};
					}
					break;
				case "show-unconfirmed":
					visibility = reading.isActive
						? {
								kind: "visible",
								shownAtNanos: clock.monotonicTimeNanosUnsafe(),
							}
						: { kind: "hidden" };
					break;
				case "hide-unconfirmed":
					visibility = reading.isActive
						? {
								kind: "visible",
								shownAtNanos: previous.shownAtNanos,
							}
						: { kind: "hidden" };
					break;
			}
			const changeFailures =
				visibility !== previous
					? publishState(getIndicatorSnapshot(visibility))
					: [];
			reportErrors([...changeFailures, ...reading.failures]);
		}

		for (const source of sources) {
			yield* Effect.acquireRelease(
				Effect.sync(() => source.subscribe(reconcileActivity)),
				(unsubscribe) => {
					return Effect.sync(() => {
						Result.try(unsubscribe);
					});
				},
			);
		}

		visibility = { kind: "hidden" };
		// Register disposal after source subscriptions so LIFO closes mark the
		// indicator disposed and interrupt any pending timer before unsubscribing.
		yield* Effect.addFinalizer(() => {
			return Effect.suspend(() => {
				const previous = visibility;
				visibility = { kind: "disposed" };
				current = SNAPSHOT_HIDDEN;
				if (previous.kind === "showing" || previous.kind === "hiding") {
					return Fiber.interrupt(previous.timer);
				}
				return Effect.void;
			});
		});

		reconcileActivity();

		return {
			getState: Effect.sync(() => current),
			getStateSync: () => current,
			changes: Stream.fromPubSub(pubsub),
		};
	});
	return installInChildScope(install);
}
