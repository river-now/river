import * as Result from "effect/Result";
import {
	traverseHistory,
	readBrowserHistoryEntry,
	writeBrowserHistoryEntry,
} from "../dom/history.ts";
import { decideHistoryReturn, sameHistoryEntry } from "../engine/history.ts";
import type {
	CancelTraversalResult,
	HostHistoryEntry,
	HostUnsettledTraversal,
} from "../engine/host.ts";
import { createRandomId } from "../random-id.ts";

/** Only the browser knows which physical movements still await a popstate. */
export type BrowserHostNavState =
	/** No browser rollback is in progress. */
	| { readonly kind: "idle" }
	/** The load failed without a verified final write. Only the original
	 * arrival is safe to restore. */
	| {
			readonly kind: "refused-load";
			/** The pending movement before the load attempt. */
			readonly traversal: HostUnsettledTraversal;
	  }
	/** The core owns rollback of a movement that includes a failed fragment reload. */
	| {
			readonly kind: "interrupted-write";
			/** The traversal that was pending when the browser wrote the fragment. */
			readonly traversal: HostUnsettledTraversal;
			/** The entry after the failed push or restored replacement. */
			readonly arrived: HostHistoryEntry;
			/** A push anywhere in the movement discards the forward branch. */
			readonly placement: "push" | "replace";
	  }
	/** Browser `history.go(delta)` rollback is in progress to restore a departed entry. */
	| {
			readonly kind: "returning-history";
			/** History entry that the committed page occupied before the cancelled traversal. */
			readonly departed: HostHistoryEntry;
			/** Whether `history.go` is still executing or waiting for its asynchronous `popstate`. */
			readonly phase: "initiating" | "awaiting-popstate";
	  };

/** Events transitioning `BrowserHostNavState`. */
export type BrowserHostNavEvent =
	/** Clears browser-specific rollback state. */
	| { readonly kind: "clear" }
	/** Require the original arrival when the host cannot verify a final write. */
	| {
			readonly kind: "refuse-load";
			/** The pending movement before the load attempt. */
			readonly traversal: HostUnsettledTraversal;
	  }
	/** Includes a failed fragment reload in the pending traversal rollback. */
	| {
			readonly kind: "interrupt-write";
			/** The pending traversal now also owns this write. */
			readonly traversal: HostUnsettledTraversal;
			/** The entry after the failed push or restored replacement. */
			readonly arrived: HostHistoryEntry;
			/** The fragment write that preceded the refused reload. */
			readonly placement: "push" | "replace";
	  }
	/** Begins rolling back browser history to `departed`. */
	| {
			readonly kind: "begin-return";
			/** History entry that the rollback targets. */
			readonly departed: HostHistoryEntry;
	  }
	/** Records that `history.go(delta)` returned and rollback is now awaiting `popstate`. */
	| { readonly kind: "mark-return-moved" };

/** Redirects can rebuild the movement record around the same two entries. */
export function pendingHistoryReturn(
	state: BrowserHostNavState,
	traversal: HostUnsettledTraversal,
): HostUnsettledTraversal | undefined {
	if (
		(state.kind !== "interrupted-write" && state.kind !== "refused-load") ||
		state.traversal.departed !== traversal.departed ||
		state.traversal.arrived !== traversal.arrived
	) {
		return undefined;
	}
	return state.kind === "refused-load"
		? traversal
		: {
				departed: traversal.departed,
				arrived: state.arrived,
				placement: state.placement,
			};
}

/** Pure state transition function for browser-specific host navigation states. */
export function transitionBrowserHostNavState(
	state: BrowserHostNavState,
	event: BrowserHostNavEvent,
): BrowserHostNavState {
	switch (event.kind) {
		case "clear":
			return state.kind === "idle" ? state : { kind: "idle" };
		case "refuse-load":
			return pendingHistoryReturn(state, event.traversal) === undefined
				? { kind: "refused-load", traversal: event.traversal }
				: state;
		case "interrupt-write":
			return {
				kind: "interrupted-write",
				traversal: event.traversal,
				arrived: event.arrived,
				placement:
					event.traversal.placement === "push" ||
					pendingHistoryReturn(state, event.traversal)?.placement ===
						"push"
						? "push"
						: event.placement,
			};
		case "begin-return":
			return {
				kind: "returning-history",
				departed: event.departed,
				phase: "initiating",
			};
		case "mark-return-moved":
			return state.kind === "returning-history" &&
				state.phase === "initiating"
				? { ...state, phase: "awaiting-popstate" }
				: state;
	}
}

/**
 * Restores browser history after a cancelled traversal by moving back with
 * `history.go(delta)` when the distance is known (preserving forward history),
 * or by replacing the arrived entry in a new epoch when the distance is unknown.
 * A rollback of an interrupted write requires the exact entry that the host wrote.
 */
export function cancelBrowserTraversal(input: {
	readonly traversal: HostUnsettledTraversal;
	readonly getStateFn: () => BrowserHostNavState;
	readonly setStateFn: (next: BrowserHostNavState) => void;
}): CancelTraversalResult {
	const { getStateFn, setStateFn } = input;
	const state = getStateFn();
	// A failed rollback leaves the movement available to a later navigation.
	const pending = pendingHistoryReturn(state, input.traversal);
	const traversal = pending ?? input.traversal;
	const current = readBrowserHistoryEntry();
	if (Result.isFailure(current)) {
		return { kind: "failed", cause: current.failure.cause };
	}
	if (
		state.kind === "refused-load" &&
		pending !== undefined &&
		!sameHistoryEntry({
			expected: traversal.arrived,
			observed: current.success,
		})
	) {
		return {
			kind: "failed",
			cause: new Error(
				"The history entry changed during the failed document load.",
			),
		};
	}
	const decision = decideHistoryReturn({
		traversal,
		current: current.success,
	});
	if (decision.kind === "failed") {
		return decision;
	}
	if (decision.kind === "move") {
		return returnToBrowserEntry({
			departed: traversal.departed,
			distance: decision.distance,
			getStateFn,
			setStateFn,
		});
	}
	const rewritten = writeBrowserHistoryEntry({
		href: traversal.departed.href,
		placement: "replace-in-new-epoch",
		userState: traversal.departed.userState,
		entryKey: createRandomId(),
	});
	if (Result.isFailure(rewritten)) {
		return { kind: "failed", cause: rewritten.failure };
	}
	if (getStateFn() === state) {
		setStateFn(transitionBrowserHostNavState(state, { kind: "clear" }));
	}
	return { kind: "replaced", entry: rewritten.success };
}

/** A failed document reload immediately after a push has a known distance
 * even when the departure had no history metadata. */
export function returnToBrowserEntry(input: {
	readonly departed: HostHistoryEntry;
	readonly distance: number;
	readonly getStateFn: () => BrowserHostNavState;
	readonly setStateFn: (next: BrowserHostNavState) => void;
}): Exclude<CancelTraversalResult, { kind: "replaced" }> {
	const { departed, distance, getStateFn, setStateFn } = input;
	const previous = getStateFn();
	const returning = transitionBrowserHostNavState(previous, {
		kind: "begin-return",
		departed,
	});
	setStateFn(returning);
	const moved = traverseHistory(distance);
	if (getStateFn() !== returning) {
		return { kind: "settled" };
	}
	if (Result.isFailure(moved)) {
		setStateFn(previous);
		return { kind: "failed", cause: moved.failure };
	}
	setStateFn(
		transitionBrowserHostNavState(returning, {
			kind: "mark-return-moved",
		}),
	);
	return { kind: "returning" };
}
