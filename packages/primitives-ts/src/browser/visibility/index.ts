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
import { DOM_EVENT_VISIBILITY_CHANGE } from "../../contract.ts";

/**
 * Registers a scoped `visibilitychange` listener on `input.document` that
 * invokes `input.onVisibilityChangeFn` synchronously with the document's
 * current `visibilityState`. Closing the surrounding `Scope` removes the DOM
 * listener.
 */
export function onDocumentVisibilityChange(input: {
	readonly document: Document;
	readonly onVisibilityChangeFn: (state: DocumentVisibilityState) => void;
	readonly onErrorFn?: (cause: unknown) => void;
}): Effect.Effect<void, never, Scope.Scope> {
	return listen(() => {
		const { document, onVisibilityChangeFn, onErrorFn } = input;
		return {
			target: document,
			event: DOM_EVENT_VISIBILITY_CHANGE,
			handler: () => onVisibilityChangeFn(document.visibilityState),
			onErrorFn,
		};
	});
}

/**
 * Streams `visibilityState` values whenever `visibilitychange` fires on the
 * supplied browser document, without an initial emission. Each emission
 * captures `document.visibilityState` at event dispatch time. Compose
 * `Stream.debounce` when debounced delivery is needed. Closing the stream's
 * scope removes the DOM listener.
 *
 * Each subscription buffers up to 64 pending events by default. To change
 * the capacity, set `bufferSize` to a positive integer up to 2^32 - 1. A slow
 * consumer fails at the first gap before receiving any later events.
 */
export function documentVisibilityStream(input: {
	readonly document: Document;
	readonly bufferSize?: never;
}): Stream.Stream<DocumentVisibilityState, EventLagError>;
export function documentVisibilityStream(input: {
	readonly document: Document;
	readonly bufferSize?: number;
}): Stream.Stream<DocumentVisibilityState, BrowserEventStreamError>;
export function documentVisibilityStream(input: {
	readonly document: Document;
	readonly bufferSize?: number;
}): Stream.Stream<DocumentVisibilityState, BrowserEventStreamError> {
	return browserEventStream<DocumentVisibilityState>(
		input.bufferSize,
		(emit) => {
			return onDocumentVisibilityChange({
				document: input.document,
				onVisibilityChangeFn: emit,
			});
		},
	);
}
