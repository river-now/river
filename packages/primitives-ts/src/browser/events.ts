import * as Effect from "effect/Effect";
import * as Queue from "effect/Queue";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import { checkEventBufferSize, failOnGap } from "../async-work/broadcast.ts";
import type {
	EventBufferSizeError,
	EventLagError,
} from "../async-work/broadcast.ts";
import { DEFAULT_EVENT_BUFFER_SIZE } from "../contract.ts";

/** Stream setup failed or the consumer fell behind browser events. */
export type BrowserEventStreamError = EventBufferSizeError | EventLagError;

export function listen(
	setupFn: () => {
		readonly target: EventTarget;
		readonly event: string;
		readonly handler: () => void;
		readonly onErrorFn: ((cause: unknown) => void) | undefined;
	},
): Effect.Effect<void, never, Scope.Scope> {
	return Effect.acquireRelease(
		Effect.sync(() => {
			const { target, event, handler, onErrorFn } = setupFn();
			function listener(): void {
				if (onErrorFn === undefined) {
					handler();
					return;
				}
				const called = Result.try(handler);
				if (Result.isFailure(called)) {
					onErrorFn(called.failure);
				}
			}
			target.addEventListener(event, listener);
			return () => target.removeEventListener(event, listener);
		}),
		(remove) => Effect.sync(remove),
	).pipe(Effect.asVoid);
}

export function browserEventStream<A>(
	bufferSize: number = DEFAULT_EVENT_BUFFER_SIZE,
	subscribeFn: (
		emit: (value: A) => void,
	) => Effect.Effect<void, never, Scope.Scope>,
): Stream.Stream<A, BrowserEventStreamError> {
	const invalid = checkEventBufferSize(bufferSize);
	if (invalid !== undefined) {
		return Stream.fail(invalid);
	}
	return Stream.suspend(() => {
		let expected = 0;
		const events = Stream.callback<{
			readonly sequence: number;
			readonly value: A;
		}>(
			(queue) => {
				let next = 0;
				return subscribeFn((value) => {
					Queue.offerUnsafe(queue, { sequence: next++, value });
				});
			},
			{ bufferSize, strategy: "sliding" },
		);
		return failOnGap(
			Stream.map(events, ({ sequence, value }) => {
				const missed = sequence - expected;
				expected = sequence + 1;
				return { value, missed };
			}),
			bufferSize,
		);
	});
}
