import type * as Effect from "effect/Effect";
import type * as Scope from "effect/Scope";
import type * as Stream from "effect/Stream";
import type { EventLagError } from "../../async-work/broadcast.ts";
import { browserEventStream, listen } from "../events.ts";
import type { BrowserEventStreamError } from "../events.ts";
export {
	EventBufferSizeError,
	EventLagError,
} from "../../async-work/broadcast.ts";
export type { BrowserEventStreamError } from "../events.ts";
import { DOM_EVENT_FOCUS } from "../../contract.ts";

/**
 * Registers a scoped `focus` listener on `input.window` that invokes
 * `input.onFocusFn` synchronously when the event fires. Closing the
 * surrounding `Scope` removes the DOM listener.
 */
export function onWindowFocus(input: {
	readonly window: Window;
	readonly onFocusFn: () => void;
	readonly onErrorFn?: (cause: unknown) => void;
}): Effect.Effect<void, never, Scope.Scope> {
	return listen(() => {
		const { window, onFocusFn, onErrorFn } = input;
		return {
			target: window,
			event: DOM_EVENT_FOCUS,
			handler: onFocusFn,
			onErrorFn,
		};
	});
}

/**
 * Streams `focus` events from the supplied browser window without an initial
 * emission. Compose `Stream.debounce` when debounced delivery is needed.
 * Closing the stream's scope removes the DOM listener.
 *
 * Each subscription buffers up to 64 pending events by default. To change
 * the capacity, set `bufferSize` to a positive integer up to 2^32 - 1. A slow
 * consumer fails at the first gap before receiving any later events.
 */
export function windowFocusStream(input: {
	readonly window: Window;
	readonly bufferSize?: never;
}): Stream.Stream<void, EventLagError>;
export function windowFocusStream(input: {
	readonly window: Window;
	readonly bufferSize?: number;
}): Stream.Stream<void, BrowserEventStreamError>;
export function windowFocusStream(input: {
	readonly window: Window;
	readonly bufferSize?: number;
}): Stream.Stream<void, BrowserEventStreamError> {
	return browserEventStream<void>(input.bufferSize, (emit) => {
		return onWindowFocus({
			window: input.window,
			onFocusFn: emit,
		});
	});
}
