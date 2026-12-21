import * as Clock from "effect/Clock";
import * as Data from "effect/Data";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Fiber from "effect/Fiber";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import type * as Stream from "effect/Stream";
import { DEFAULT_EVENT_BUFFER_SIZE, MAX_TIMER_MILLIS } from "../../contract.ts";
import {
	createBoundedBroadcast,
	checkEventBufferSize,
	failOnGap,
} from "../broadcast.ts";
import type { EventBufferSizeError, EventLagError } from "../broadcast.ts";
export { EventBufferSizeError, EventLagError } from "../broadcast.ts";
import { installInChildScope } from "../installation.ts";
import type { ActivitySource } from "./activity-tracker.ts";

export {
	createActivityTracker,
	type ActivitySource,
	type ActivityTracker,
} from "./activity-tracker.ts";

const timingOptions = [
	"startDelayMillis",
	"stopDelayMillis",
	"minActiveMillis",
] as const;

/** Invalid timing option supplied to `createActivityIndicator`. */
export class ActivityIndicatorConfigError extends Data.TaggedError(
	"ActivityIndicatorConfigError",
)<{
	/** Name of the timing option that failed validation. */
	readonly delay: (typeof timingOptions)[number];
	/** Invalid duration in milliseconds supplied by the caller. */
	readonly delayMillis: number;
}> {}

/** Work activity changes immediately. The indicator follows the configured delays. */
export type ActivityIndicatorState = {
	/** Whether at least one observed source reports active work. */
	readonly isWorkActive: boolean;
	/** Whether the indicator is active after applying the timing options. */
	readonly isIndicatorActive: boolean;
};

/** A scoped indicator observes activity sources without owning their work. */
export type ActivityIndicator = {
	/** Reads the current indicator state. */
	readonly getState: Effect.Effect<ActivityIndicatorState>;
	/** Reads the current indicator state synchronously. */
	readonly getStateSync: () => ActivityIndicatorState;
	/**
	 * Stream starting with the current state and emitting every subsequent
	 * distinct state transition until the indicator's scope closes. The shared
	 * buffer holds 64 changes by default. A subscriber that falls behind fails at the first
	 * gap. Use `onChangeFn` for synchronous observation of every transition.
	 */
	readonly changes: Stream.Stream<ActivityIndicatorState, EventLagError>;
};

type IndicatorState =
	| { readonly kind: "initializing" }
	| { readonly kind: "inactive" }
	| { readonly kind: "starting"; readonly timer: Fiber.Fiber<void, never> }
	| { readonly kind: "start-unconfirmed" }
	| { readonly kind: "active"; readonly startedAtNanos: bigint }
	| {
			readonly kind: "stopping";
			readonly startedAtNanos: bigint;
			readonly timer: Fiber.Fiber<void, never>;
	  }
	| { readonly kind: "stop-unconfirmed"; readonly startedAtNanos: bigint }
	| { readonly kind: "disposed" };

type ActivityReading =
	| {
			readonly kind: "current";
			readonly isWorkActive: boolean;
			readonly failures: ReadonlyArray<unknown>;
	  }
	| {
			readonly kind: "superseded";
			readonly failures: ReadonlyArray<unknown>;
	  };

const SNAPSHOT_INACTIVE: ActivityIndicatorState = Object.freeze({
	isWorkActive: false,
	isIndicatorActive: false,
});
const SNAPSHOT_STARTING: ActivityIndicatorState = Object.freeze({
	isWorkActive: true,
	isIndicatorActive: false,
});
const SNAPSHOT_ACTIVE: ActivityIndicatorState = Object.freeze({
	isWorkActive: true,
	isIndicatorActive: true,
});
const SNAPSHOT_STOPPING: ActivityIndicatorState = Object.freeze({
	isWorkActive: false,
	isIndicatorActive: true,
});

function getIndicatorSnapshot(
	indicator: IndicatorState,
): ActivityIndicatorState {
	switch (indicator.kind) {
		case "initializing":
		case "inactive":
		case "disposed":
			return SNAPSHOT_INACTIVE;
		case "starting":
		case "start-unconfirmed":
			return SNAPSHOT_STARTING;
		case "active":
			return SNAPSHOT_ACTIVE;
		case "stopping":
		case "stop-unconfirmed":
			return SNAPSHOT_STOPPING;
	}
}

type IndicatorOptions = {
	readonly sources: ReadonlyArray<ActivitySource>;
	readonly startDelayMillis: number;
	readonly stopDelayMillis: number;
	readonly minActiveMillis: number;
	readonly onChangeFn?: (state: ActivityIndicatorState) => void;
	readonly onSourceErrorFn: (cause: unknown) => void;
	/** Shared capacity in events. Defaults to 64. */
	readonly bufferSize?: number;
};

/**
 * Observes a fixed collection of activity sources using the ambient Effect
 * `Clock` and `Scope`. The indicator starts after `startDelayMillis` of
 * continuous work. It stops once work has been idle for `stopDelayMillis`
 * and the indicator has been active for at least `minActiveMillis`.
 * Overlapping work does not restart the timers. All three durations must
 * be finite numbers from zero through 2,147,483,647 milliseconds.
 *
 * Closing the surrounding `Scope` cancels any pending delay fiber, removes all
 * source subscriptions, resets both state fields to `false`
 * without a final notification, and closes the `changes` stream. A failed
 * or interrupted installation releases any subscriptions and pending timers
 * before control returns to the caller. Source reads, removal failures and
 * errors in `onChangeFn` are reported to `onSourceErrorFn`.
 */
export function createActivityIndicator(
	input: IndicatorOptions & { readonly bufferSize?: never },
): Effect.Effect<ActivityIndicator, ActivityIndicatorConfigError, Scope.Scope>;
export function createActivityIndicator(
	input: IndicatorOptions,
): Effect.Effect<
	ActivityIndicator,
	ActivityIndicatorConfigError | EventBufferSizeError,
	Scope.Scope
>;
export function createActivityIndicator(
	input: IndicatorOptions,
): Effect.Effect<
	ActivityIndicator,
	ActivityIndicatorConfigError | EventBufferSizeError,
	Scope.Scope
> {
	const install = Effect.gen(function* () {
		const timing = {
			startDelayMillis: input.startDelayMillis,
			stopDelayMillis: input.stopDelayMillis,
			minActiveMillis: input.minActiveMillis,
		};
		for (const delay of timingOptions) {
			const delayMillis = timing[delay];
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

		const { bufferSize = DEFAULT_EVENT_BUFFER_SIZE } = input;
		const invalid = checkEventBufferSize(bufferSize);
		if (invalid !== undefined) {
			return yield* Effect.fail(invalid);
		}
		const clock = yield* Clock.Clock;
		const context = yield* Effect.context<never>();
		const forkTimer = Effect.runForkWith(context);
		const sources = [...new Set(input.sources)];
		const { onChangeFn, onSourceErrorFn } = input;
		const { startDelayMillis, stopDelayMillis, minActiveMillis } = timing;

		let indicator: IndicatorState = { kind: "initializing" };
		let current = SNAPSHOT_INACTIVE;
		let activityRead:
			| { readonly kind: "idle" }
			| { readonly kind: "reading" } = { kind: "idle" };

		const broadcast = createBoundedBroadcast(() => current, bufferSize);
		yield* Effect.addFinalizer(() => broadcast.shutdown);

		function publishState(
			next: ActivityIndicatorState,
		): ReadonlyArray<unknown> {
			if (
				current.isWorkActive !== next.isWorkActive ||
				current.isIndicatorActive !== next.isIndicatorActive
			) {
				current = next;
				broadcast.publish(next);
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
				if (indicator.kind === "disposed" || activityRead !== reading) {
					return { kind: "superseded", failures };
				}
				if (Result.isSuccess(count) && count.success > 0) {
					activityRead = { kind: "idle" };
					return { kind: "current", isWorkActive: true, failures };
				}
			}
			activityRead = { kind: "idle" };
			return { kind: "current", isWorkActive: false, failures };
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

		function scheduleTransition(
			delayMillis: number,
			due: Extract<
				IndicatorState,
				{ kind: "start-unconfirmed" | "stop-unconfirmed" }
			>,
		): void {
			const wait =
				delayMillis === 0
					? Effect.yieldNow
					: Effect.sleep(Duration.millis(delayMillis));
			let scheduled: IndicatorState | undefined;
			const timer = forkTimer(
				Effect.andThen(
					wait,
					Effect.sync(() => {
						if (indicator === scheduled) {
							indicator = due;
							reconcileActivity();
						}
					}),
				),
			);
			scheduled =
				due.kind === "start-unconfirmed"
					? { kind: "starting", timer }
					: {
							kind: "stopping",
							timer,
							startedAtNanos: due.startedAtNanos,
						};
			indicator = scheduled;
		}

		function scheduleStop(startedAtNanos: bigint): void {
			const elapsedMillis = Math.max(
				0,
				Duration.toMillis(
					Duration.nanos(
						clock.monotonicTimeNanosUnsafe() - startedAtNanos,
					),
				),
			);
			const remainingMinActiveMillis = Math.max(
				0,
				minActiveMillis - elapsedMillis,
			);
			const delayMillis = Math.max(
				stopDelayMillis,
				remainingMinActiveMillis,
			);
			scheduleTransition(delayMillis, {
				kind: "stop-unconfirmed",
				startedAtNanos,
			});
		}

		function reconcileActivity(): void {
			if (
				indicator.kind === "initializing" ||
				indicator.kind === "disposed"
			) {
				return;
			}
			const reading = readActivity();
			if (reading.kind === "superseded") {
				reportErrors(reading.failures);
				return;
			}
			const previous = indicator;
			switch (previous.kind) {
				case "inactive":
					if (reading.isWorkActive) {
						scheduleTransition(startDelayMillis, {
							kind: "start-unconfirmed",
						});
					}
					break;
				case "starting":
					if (!reading.isWorkActive) {
						previous.timer.interruptUnsafe();
						indicator = { kind: "inactive" };
					}
					break;
				case "active":
					if (!reading.isWorkActive) {
						scheduleStop(previous.startedAtNanos);
					}
					break;
				case "stopping":
					if (reading.isWorkActive) {
						previous.timer.interruptUnsafe();
						indicator = {
							kind: "active",
							startedAtNanos: previous.startedAtNanos,
						};
					}
					break;
				case "start-unconfirmed":
					indicator = reading.isWorkActive
						? {
								kind: "active",
								startedAtNanos:
									clock.monotonicTimeNanosUnsafe(),
							}
						: { kind: "inactive" };
					break;
				case "stop-unconfirmed":
					indicator = reading.isWorkActive
						? {
								kind: "active",
								startedAtNanos: previous.startedAtNanos,
							}
						: { kind: "inactive" };
					break;
			}
			const changeFailures =
				indicator !== previous
					? publishState(getIndicatorSnapshot(indicator))
					: [];
			reportErrors([...changeFailures, ...reading.failures]);
		}

		for (const source of sources) {
			yield* Effect.acquireRelease(
				Effect.sync(() => source.subscribe(reconcileActivity)),
				(unsubscribe) => {
					return Effect.sync(() => {
						const detached = Result.try(unsubscribe);
						if (Result.isFailure(detached)) {
							reportErrors([detached.failure]);
						}
					});
				},
			);
		}

		indicator = { kind: "inactive" };
		// Register disposal after source subscriptions so LIFO closes mark the
		// indicator disposed and interrupt any pending timer before unsubscribing.
		yield* Effect.addFinalizer(() => {
			return Effect.suspend(() => {
				const previous = indicator;
				indicator = { kind: "disposed" };
				current = SNAPSHOT_INACTIVE;
				if (
					previous.kind === "starting" ||
					previous.kind === "stopping"
				) {
					return Fiber.interrupt(previous.timer);
				}
				return Effect.void;
			});
		});

		reconcileActivity();

		return {
			getState: Effect.sync(() => current),
			getStateSync: () => current,
			changes: failOnGap(broadcast.deliveries, bufferSize),
		};
	});
	return installInChildScope(() => install);
}
