import {
	FONT_LOADING_DONE_EVENT,
	SCROLL_EVENT,
	SCROLL_RESTORATION_LAYOUT_EVENTS,
	SCROLL_RESTORATION_STOP_EVENTS,
} from "../protocol/contract.ts";
import { readScrollPosition } from "./scroll.ts";
import type { ScrollPosition } from "./scroll.ts";

/*
Back and Forward restore the window position that Vorma saved for the entry.
If the page is still loading, the browser may clamp the position to the
available scroll range. Vorma retries when the range changes until the window
reaches the saved position.

User input, an external scroll, a new scroll request, a commit to another
history entry, or client disposal ends the pending restoration.
*/

export type ScrollRestorationState =
	| { readonly kind: "idle" }
	| {
			readonly kind: "pending";
			readonly entryKey: string | undefined;
			readonly stopFn: () => void;
	  };

type RetryState =
	| { readonly kind: "waiting" }
	| { readonly kind: "scheduled"; readonly frame: number }
	| { readonly kind: "stopped" };

function readScrollRange() {
	const root = document.scrollingElement ?? document.documentElement;
	return {
		width: root.scrollWidth - root.clientWidth,
		height: root.scrollHeight - root.clientHeight,
	};
}

function checkReached(input: {
	readonly position: ScrollPosition;
	readonly target: ScrollPosition;
}): boolean {
	const { position, target } = input;
	// Browsers can store fractional offsets that differ from the request by less than a pixel.
	return (
		Math.abs(position.x - target.x) < 1 &&
		Math.abs(position.y - target.y) < 1
	);
}

/**
 * Returns a pending restoration if the preceding scroll request did not reach
 * `target`. Otherwise, returns `idle`.
 */
export function startScrollRestoration(input: {
	readonly target: ScrollPosition;
	readonly entryKey: string | undefined;
	readonly onStopFn: () => void;
}): ScrollRestorationState {
	const { target } = input;
	let applied = readScrollPosition();
	if (checkReached({ position: applied, target })) {
		return { kind: "idle" };
	}
	const abort = new AbortController();
	let retry: RetryState = { kind: "waiting" };
	let range = readScrollRange();
	function checkExternalScroll(): void {
		const current = readScrollPosition();
		if (current.x !== applied.x || current.y !== applied.y) {
			stop();
		}
	}
	function restore(): void {
		// Other code can scroll before the browser dispatches the scroll event.
		checkExternalScroll();
		if (retry.kind !== "scheduled") {
			return;
		}
		retry = { kind: "waiting" };
		const next = readScrollRange();
		if (next.width === range.width && next.height === range.height) {
			return;
		}
		range = next;
		window.scrollTo({ left: target.x, top: target.y, behavior: "instant" });
		applied = readScrollPosition();
		if (checkReached({ position: applied, target })) {
			stop();
		}
	}
	function scheduleRetry(): void {
		if (retry.kind === "waiting") {
			retry = {
				kind: "scheduled",
				frame: requestAnimationFrame(restore),
			};
		}
	}
	const resize = new ResizeObserver(scheduleRetry);
	const mutations = new MutationObserver(scheduleRetry);
	function stop(): void {
		if (retry.kind === "stopped") {
			return;
		}
		if (retry.kind === "scheduled") {
			cancelAnimationFrame(retry.frame);
		}
		retry = { kind: "stopped" };
		abort.abort();
		resize.disconnect();
		mutations.disconnect();
		input.onStopFn();
	}
	const listenerOptions = {
		capture: true,
		passive: true,
		signal: abort.signal,
	} as const;
	for (const eventName of Object.values(SCROLL_RESTORATION_STOP_EVENTS)) {
		window.addEventListener(eventName, stop, listenerOptions);
	}
	window.addEventListener(SCROLL_EVENT, checkExternalScroll, listenerOptions);
	for (const event of Object.values(SCROLL_RESTORATION_LAYOUT_EVENTS)) {
		window.addEventListener(event, scheduleRetry, listenerOptions);
	}
	document.fonts?.addEventListener(
		FONT_LOADING_DONE_EVENT,
		scheduleRetry,
		listenerOptions,
	);
	resize.observe(document.documentElement);
	resize.observe(document.body);
	// Fixed-height roots can overflow without resizing. Coalesce mutations
	// and resource loads into one retry per frame, with no idle polling.
	mutations.observe(document.documentElement, {
		subtree: true,
		childList: true,
		characterData: true,
		attributes: true,
	});
	return { kind: "pending", entryKey: input.entryKey, stopFn: stop };
}
