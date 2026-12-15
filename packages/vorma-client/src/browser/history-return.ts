import * as Result from "effect/Result";
import {
	traverseHistory,
	readBrowserHistoryEntry,
	writeBrowserHistoryEntry,
} from "../dom/history.ts";
import type {
	CancelTraversalResult,
	HostHistoryEntry,
	HostUnsettledTraversal,
} from "../engine/host.ts";
import { readDestination } from "../engine/targets.ts";
import type { PendingNav } from "../engine/types.ts";
import { createRandomId } from "../random-id.ts";

/*
Browser-only traversal rollback and pending document-leave state machine.
Core `NavMachine` stays platform-neutral (`idle` | `running` | `disposed`),
while the browser host tracks `history.go(delta)` rollback awaiting `popstate`
and unsettled-traversal document leaves awaiting potential BFCache restoration.
*/

/** Browser-specific host transition state outside core `NavMachine`. */
export type BrowserHostNavState =
	/** No browser rollback or document leave is in progress. */
	| { readonly kind: "idle" }
	/** Browser `history.go(delta)` rollback is in progress to restore a departed entry. */
	| {
			readonly kind: "returning-history";
			/** History entry that the committed page occupied before the cancelled traversal. */
			readonly departed: HostHistoryEntry;
			/** Whether `history.go` is still executing or waiting for its asynchronous `popstate`. */
			readonly phase: "initiating" | "awaiting-popstate";
	  }
	/** Browser is performing a full document load after departing from an unsettled traversal. */
	| {
			readonly kind: "leaving-document";
			/** Pending navigation slice kept visible until unload or BFCache restoration. */
			readonly nav: PendingNav;
			/** Unsettled traversal preserved across potential BFCache restoration. */
			readonly unsettledTraversal: HostUnsettledTraversal;
	  };

/** Events transitioning `BrowserHostNavState`. */
export type BrowserHostNavEvent =
	/** Clears any browser-specific rollback or document-leaving state. */
	| { readonly kind: "clear" }
	/** Begins rolling back browser history to `departed`. */
	| {
			readonly kind: "begin-return";
			/** History entry that the rollback targets. */
			readonly departed: HostHistoryEntry;
	  }
	/** Records that `history.go(delta)` returned and rollback is now awaiting `popstate`. */
	| { readonly kind: "mark-return-moved" }
	/** Records an unsettled-traversal full document leave for potential BFCache restoration. */
	| {
			readonly kind: "leave-document";
			/** Pending navigation slice kept active while leaving the document. */
			readonly nav: PendingNav;
			/** Unsettled traversal preserved while leaving the document. */
			readonly unsettledTraversal: HostUnsettledTraversal;
	  };

/** Pure state transition function for browser-specific host navigation states. */
export function transitionBrowserHostNavState(
	state: BrowserHostNavState,
	event: BrowserHostNavEvent,
): BrowserHostNavState {
	switch (event.kind) {
		case "clear":
			return state.kind === "idle" ? state : { kind: "idle" };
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
		case "leave-document":
			return {
				kind: "leaving-document",
				nav: event.nav,
				unsettledTraversal: event.unsettledTraversal,
			};
	}
}

/** Whether a restoration `popstate` landed back on the entry that a cancelled traversal left. */
export function checkReturnedToDepartedEntry(input: {
	readonly departed: HostHistoryEntry;
	readonly arrived: HostHistoryEntry;
}): boolean {
	const { departed, arrived } = input;
	if (
		departed.navigationIndex !== undefined &&
		arrived.navigationIndex !== undefined
	) {
		return arrived.navigationIndex === departed.navigationIndex;
	}
	if (arrived.position !== undefined && departed.position !== undefined) {
		return (
			arrived.position.epoch === departed.position.epoch &&
			arrived.position.index === departed.position.index &&
			(departed.entryKey === undefined ||
				arrived.entryKey === departed.entryKey)
		);
	}
	if (arrived.entryKey !== undefined) {
		return arrived.entryKey === departed.entryKey;
	}
	return arrived.position === undefined;
}

function measureReturnDistance(
	traversal: HostUnsettledTraversal,
): number | undefined {
	const { departed, arrived } = traversal;
	if (
		departed.navigationIndex !== undefined &&
		arrived.navigationIndex !== undefined
	) {
		const distance = departed.navigationIndex - arrived.navigationIndex;
		return distance === 0 ? undefined : distance;
	}
	if (
		departed.position !== undefined &&
		arrived.position !== undefined &&
		departed.position.epoch === arrived.position.epoch &&
		departed.position.index !== arrived.position.index
	) {
		return departed.position.index - arrived.position.index;
	}
	return undefined;
}

function checkBrowserAtArrivedEntry(arrived: HostHistoryEntry): boolean {
	const current = readBrowserHistoryEntry();
	if (
		Result.isFailure(current) ||
		current.success.entryKey !== arrived.entryKey
	) {
		return false;
	}
	if (arrived.navigationIndex !== undefined) {
		return (
			current.success.navigationIndex === arrived.navigationIndex &&
			readDestination(new URL(current.success.href)) ===
				readDestination(new URL(arrived.href))
		);
	}
	return current.success.href === arrived.href;
}

/**
 * Restores browser history after a cancelled traversal by moving back with
 * `history.go(delta)` when the distance is known (preserving forward history),
 * or by replacing the arrived entry in a new epoch when the distance is unknown
 * or external code mutated history.
 */
export function cancelBrowserTraversal(input: {
	readonly traversal: HostUnsettledTraversal;
	readonly getStateFn: () => BrowserHostNavState;
	readonly setStateFn: (next: BrowserHostNavState) => void;
}): CancelTraversalResult {
	const { traversal, getStateFn, setStateFn } = input;
	const distance = measureReturnDistance(traversal);
	if (
		distance !== undefined &&
		checkBrowserAtArrivedEntry(traversal.arrived)
	) {
		const returning = transitionBrowserHostNavState(getStateFn(), {
			kind: "begin-return",
			departed: traversal.departed,
		});
		setStateFn(returning);
		const moved = traverseHistory(distance);
		if (getStateFn() !== returning) {
			return { kind: "settled" };
		}
		if (Result.isFailure(moved)) {
			setStateFn(
				transitionBrowserHostNavState(getStateFn(), { kind: "clear" }),
			);
			return { kind: "failed", cause: moved.failure };
		}
		setStateFn(
			transitionBrowserHostNavState(returning, {
				kind: "mark-return-moved",
			}),
		);
		return { kind: "returning" };
	}
	setStateFn(transitionBrowserHostNavState(getStateFn(), { kind: "clear" }));
	const rewritten = writeBrowserHistoryEntry({
		href: traversal.departed.href,
		placement: "replace-in-new-epoch",
		userState: traversal.departed.userState,
		entryKey: createRandomId(),
	});
	if (Result.isFailure(rewritten)) {
		return { kind: "failed", cause: rewritten.failure };
	}
	return { kind: "replaced", entry: rewritten.success };
}
