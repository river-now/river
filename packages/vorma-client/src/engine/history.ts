import {
	compareStructuredCloneValues,
	compareValuesForStructuralEquality,
} from "primitives-ts/value-comparison";
import { createRandomId } from "../random-id.ts";
import type { CommittedFrame } from "./core-state.ts";
import type {
	HostHistoryEntry,
	HostHistoryPosition,
	HostUnsettledTraversal,
} from "./host.ts";
import { readDestination } from "./targets.ts";

/** Loaders can enumerate nested keys and use a Map key or Set member
 * by identity. Reusing their work requires preserving these observations. */
export function sameHistoryState(input: {
	readonly left: unknown;
	readonly right: unknown;
}): boolean {
	return compareValuesForStructuralEquality({
		...input,
		propertyOrder: "compare",
	});
}

type LoaderLocation = { readonly href: string; readonly historyState: unknown };

export function sameClientLoaderLocation(input: {
	readonly left: LoaderLocation;
	readonly right: LoaderLocation;
}): boolean {
	const { left, right } = input;
	return (
		left.href === right.href &&
		sameHistoryState({
			left: left.historyState,
			right: right.historyState,
		})
	);
}

export function mountedEntry(frame: CommittedFrame): HostHistoryEntry {
	return {
		href: frame.href,
		userState: frame.historyState,
		stateRevision: frame.historyStateRevision,
		entryKey: frame.entryKey,
		position: frame.entryPosition,
		navigationIndex: frame.entryNavigationIndex,
	};
}

/** Loaders can read the full URL and history state. A commit preview
 * also identifies the entry that will receive their output. */
export function sameHistoryLocation(input: {
	readonly expected: HostHistoryEntry;
	readonly observed: HostHistoryEntry;
}): boolean {
	const { expected, observed } = input;
	return (
		expected.href === observed.href &&
		expected.entryKey === observed.entryKey &&
		expected.stateRevision === observed.stateRevision
	);
}

type HistoryPair = {
	readonly expected: HostHistoryEntry;
	readonly observed: HostHistoryEntry;
};

/** Checks the full URL, entry key, position, and state revision before a
 * conditional history write. The host can clone user state on each read. */
export function sameHistoryEntry(input: HistoryPair): boolean {
	return sameHistoryLocation(input) && samePosition(input);
}

/** A host can restore its own snapshot with a fresh copy of the user state.
 * Matching the slot alone cannot establish equality after ordinary traversal. */
export function sameHistorySlot({ expected, observed }: HistoryPair): boolean {
	return (
		expected.href === observed.href &&
		expected.entryKey === observed.entryKey &&
		samePosition({ expected, observed })
	);
}

function samePosition(input: HistoryPair): boolean {
	const { expected, observed } = input;
	return (
		expected.navigationIndex === observed.navigationIndex &&
		expected.position?.epoch === observed.position?.epoch &&
		expected.position?.index === observed.position?.index
	);
}

/** Returning through browser history can deserialize an entry again. A
 * Push can leave it in place if both the mounted and restored values match
 * the requested state. A new revision alone does not imply different data. */
export function canKeepHistoryEntry(input: {
	readonly frame: CommittedFrame;
	readonly current: HostHistoryEntry;
	readonly href: string;
	readonly historyState: unknown;
}): boolean {
	const { frame, current, href, historyState } = input;
	return (
		frame.entryKey !== undefined &&
		frame.entryKey === current.entryKey &&
		frame.href === href &&
		current.href === href &&
		samePosition({ expected: mountedEntry(frame), observed: current }) &&
		compareStructuredCloneValues({
			left: frame.historyState,
			right: historyState,
		}) &&
		compareStructuredCloneValues({
			left: current.userState,
			right: historyState,
		})
	);
}

/** Use `push` to append an entry, `replace` to keep the current position,
 * and `replace-in-new-epoch` to start a fresh epoch at boot. */
export type HistoryPlacement = "push" | "replace" | "replace-in-new-epoch";

/** Computes the next history position. Writing from an untracked entry
 * starts a new epoch because the host cannot infer the previous distance. */
export function selectWrittenPosition(input: {
	readonly current: HostHistoryPosition | undefined;
	readonly placement: HistoryPlacement;
}): HostHistoryPosition {
	const { current, placement } = input;
	if (current === undefined || placement === "replace-in-new-epoch") {
		return { epoch: createRandomId(), index: 0 };
	}
	return placement === "push"
		? { epoch: current.epoch, index: current.index + 1 }
		: current;
}

/** A matching distance alone cannot establish that the browser returned
 * to the mounted entry. Traversal can deserialize the same user state with
 * a fresh revision, so compare its contents in that case. */
export function checkReturnedToDepartedEntry(input: {
	readonly departed: HostHistoryEntry;
	readonly arrived: HostHistoryEntry;
}): boolean {
	const { departed, arrived } = input;
	return (
		(departed.entryKey !== undefined ||
			departed.navigationIndex !== undefined) &&
		sameHistorySlot({ expected: departed, observed: arrived }) &&
		((departed.stateRevision !== undefined &&
			arrived.stateRevision === departed.stateRevision) ||
			compareStructuredCloneValues({
				left: departed.userState,
				right: arrived.userState,
			}))
	);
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

/** A cancelled traversal must restore the mounted page even if an external
 * history edit removed its entry. Undoing a host write requires the exact
 * entry that the host wrote. */
export function decideHistoryReturn(input: {
	readonly traversal: HostUnsettledTraversal;
	readonly current: HostHistoryEntry;
}):
	| { readonly kind: "move"; readonly distance: number }
	| { readonly kind: "replace" }
	| { readonly kind: "failed"; readonly cause: Error } {
	const { current, traversal } = input;
	const { arrived } = traversal;
	if (
		traversal.placement !== undefined &&
		!sameHistoryEntry({ expected: arrived, observed: current })
	) {
		return {
			kind: "failed",
			cause: new Error("The interrupted history entry changed."),
		};
	}
	const atArrival =
		current.entryKey === arrived.entryKey &&
		(arrived.navigationIndex === undefined
			? current.href === arrived.href
			: current.navigationIndex === arrived.navigationIndex &&
				readDestination(new URL(current.href)) ===
					readDestination(new URL(arrived.href)));
	// A push discards every entry ahead of it. If the departure no longer
	// exists or the distance is unknown, start a new epoch at the arrival.
	const distance = atArrival ? measureReturnDistance(traversal) : undefined;
	return distance !== undefined &&
		(traversal.placement !== "push" || distance < 0)
		? { kind: "move", distance }
		: { kind: "replace" };
}
