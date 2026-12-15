import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as PubSub from "effect/PubSub";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import { DEFAULT_EVENT_BUFFER_SIZE } from "../contract.ts";

/** The supplied capacity cannot be used for a bounded event buffer. */
export class EventBufferSizeError extends Data.TaggedError(
	"EventBufferSizeError",
)<{
	/** Capacity that the caller requested. */
	readonly bufferSize: number;
}> {}

/** The subscriber missed events before the next available value. */
export class EventLagError extends Data.TaggedError("EventLagError")<{
	/** Maximum number of pending events. */
	readonly bufferSize: number;
	/** Number of events lost at this gap. */
	readonly missed: number;
}> {}

export function checkEventBufferSize(
	bufferSize: number,
): EventBufferSizeError | undefined {
	// Shared buffers use JavaScript arrays with unsigned 32-bit lengths.
	return Number.isInteger(bufferSize) &&
		bufferSize > 0 &&
		bufferSize <= 0xffff_ffff
		? undefined
		: new EventBufferSizeError({ bufferSize });
}

type Delivery<A> = {
	readonly value: A;
	readonly missed: number;
};

export function failOnGap<A>(
	deliveries: Stream.Stream<Delivery<A>>,
	bufferSize: number,
): Stream.Stream<A, EventLagError> {
	return Stream.mapEffect(deliveries, ({ value, missed }) => {
		return missed === 0
			? Effect.succeed(value)
			: Effect.fail(new EventLagError({ bufferSize, missed }));
	});
}

/** A shared, nonblocking buffer. Each subscriber detects gaps independently. */
export function createBoundedBroadcast<A>(
	snapshotFn?: () => A,
	bufferSize: number = DEFAULT_EVENT_BUFFER_SIZE,
) {
	const hub = Effect.runSync(
		PubSub.sliding<{ readonly sequence: number; readonly value: A }>(
			bufferSize,
		),
	);
	let next = 0;
	function publish(value: A): void {
		if (PubSub.isShutdownUnsafe(hub)) {
			return;
		}
		const item = { sequence: next++, value };
		// publishUnsafe does not run the sliding strategy on overflow.
		if (!PubSub.publishUnsafe(hub, item)) {
			Effect.runSync(PubSub.publish(hub, item));
		}
	}
	const deliveries = Stream.unwrap(
		Effect.map(Effect.scope, (scope) => {
			if (PubSub.isShutdownUnsafe(hub)) {
				return Stream.empty;
			}
			// Attach and sample in one synchronous step, before the first pull can yield.
			const subscription = Effect.runSync(
				Scope.provide(PubSub.subscribe(hub), scope),
			);
			let expected = next;
			const updates = Stream.map(
				Stream.fromSubscription(subscription),
				(item): Delivery<A> => {
					const missed = item.sequence - expected;
					expected = item.sequence + 1;
					return { value: item.value, missed };
				},
			);
			return snapshotFn === undefined
				? updates
				: Stream.concat(
						Stream.make({ value: snapshotFn(), missed: 0 }),
						updates,
					);
		}),
	);
	return { deliveries, publish, shutdown: PubSub.shutdown(hub) };
}
