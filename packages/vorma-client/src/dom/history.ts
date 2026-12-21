import * as Result from "effect/Result";
import type { HistoryPlacement } from "../engine/history.ts";
import {
	sameHistoryEntry,
	sameHistorySlot,
	selectWrittenPosition,
} from "../engine/history.ts";
import type {
	CancelTraversalResult,
	HostHistoryEntry,
	HostHistoryPosition,
	HostUnverifiedWrite,
	HostDocumentLoad,
	HostDocumentLoadResult,
} from "../engine/host.ts";
import { checkHistoryDelta, historyRefusal } from "../engine/host.ts";
import { BROWSER_STATE_PROTOCOL } from "../protocol/contract.ts";
import { createRandomId } from "../random-id.ts";
import type { ScrollPosition } from "./scroll.ts";

/*
Vorma owns the browser application's history entries. It stores navigation user
state, an entry key, and an entry position in namespaced fields of
history.state, and retains other fields when replacing an entry. Scroll
positions are remembered per entry key in session storage, because a departed
entry cannot be written after the browser moves.

A position is an epoch identifier and an index. The entry that a document boots
on starts a new epoch at index 0, and so does an entry that Vorma writes while
the current entry has no position, such as an entry that a plain fragment link
added. A push from an entry with a position keeps its epoch and adds one to its
index, and a replace keeps both. Within one epoch, the difference between two
indexes is the distance between the two entries. Vorma never gives a position
to an entry that it did not write, so two entries in different epochs have no
known distance from their positions. Where the browser has the Navigation API,
the index of `navigation.currentEntry` gives the distance between any two
entries of the document, including entries that Vorma did not write.
*/

const USER_STATE_FIELD = BROWSER_STATE_PROTOCOL.historyStateFields.userState;
const ENTRY_KEY_FIELD = BROWSER_STATE_PROTOCOL.historyStateFields.entryKey;
const ENTRY_EPOCH_FIELD = BROWSER_STATE_PROTOCOL.historyStateFields.entryEpoch;
const ENTRY_INDEX_FIELD = BROWSER_STATE_PROTOCOL.historyStateFields.entryIndex;
const SCROLL_STORAGE_KEY = BROWSER_STATE_PROTOCOL.scrollStorageKey;
/** Bounds the remembered positions; the browser's own history bound is of this order. */
const REMEMBERED_SCROLL_LIMIT = 50;

// The browser keeps a deserialized state object for the current entry.
// A replacement creates a new object even when the key and URL survive.
// Keep revisions local to the document without extending the object's lifetime.
const stateRevisions = new WeakMap<object, string>();

function readStateRevision(state: Record<string, unknown>): string | undefined {
	if (state[USER_STATE_FIELD] === undefined) {
		return undefined;
	}
	let revision = stateRevisions.get(state);
	if (revision === undefined) {
		revision = createRandomId();
		stateRevisions.set(state, revision);
	}
	return revision;
}

export type HistoryStateError = {
	readonly kind: "history-state-error";
	readonly msg: string;
	readonly cause: unknown;
	readonly unrestored?: HostUnverifiedWrite;
};

/** The history state as a record of fields; a state that is not an object holds no fields. */
function readStateRecord(value: unknown): Record<string, unknown> {
	return typeof value === "object" && value !== null
		? (value as Record<string, unknown>)
		: {};
}

/** The position that the state's fields hold; undefined when they hold none. */
function readPosition(
	state: Record<string, unknown>,
): HostHistoryPosition | undefined {
	const epoch = state[ENTRY_EPOCH_FIELD];
	const index = state[ENTRY_INDEX_FIELD];
	return typeof epoch === "string" &&
		epoch !== "" &&
		typeof index === "number" &&
		Number.isSafeInteger(index) &&
		index >= 0
		? { epoch, index }
		: undefined;
}

/** The index of the current entry in the Navigation API's entries; undefined where the browser has no Navigation API. */
function readNavigationIndex(): number | undefined {
	const navigation: unknown = Reflect.get(window, "navigation");
	if (typeof navigation !== "object" || navigation === null) {
		return undefined;
	}
	const entry: unknown = Reflect.get(navigation, "currentEntry");
	if (typeof entry !== "object" || entry === null) {
		return undefined;
	}
	const index: unknown = Reflect.get(entry, "index");
	return typeof index === "number" &&
		Number.isSafeInteger(index) &&
		index >= 0
		? index
		: undefined;
}

/** Reads native user state and Vorma's entry fields without imposing a user-data codec. */
export function readBrowserHistoryEntry(): Result.Result<
	HostHistoryEntry,
	HistoryStateError
> {
	return Result.map(readHistorySnapshot(), ({ entry }) => entry);
}

function readHistorySnapshot(): Result.Result<
	{ readonly entry: HostHistoryEntry; readonly snapshot: unknown },
	HistoryStateError
> {
	const read = Result.try(() => {
		const snapshot: unknown = window.history.state;
		const state = readStateRecord(snapshot);
		const entryKey = state[ENTRY_KEY_FIELD];
		const entry = {
			href: window.location.href,
			userState: state[USER_STATE_FIELD],
			stateRevision: readStateRevision(state),
			entryKey: typeof entryKey === "string" ? entryKey : undefined,
			position: readPosition(state),
			navigationIndex: readNavigationIndex(),
		};
		return { entry, snapshot };
	});
	return Result.isSuccess(read)
		? Result.succeed(read.success)
		: Result.fail({
				kind: "history-state-error",
				msg: "The browser refused the history read",
				cause: read.failure,
			});
}

/** Writes a new or replaced history entry and returns the entry that it produced. */
export function writeBrowserHistoryEntry(input: {
	readonly href: string;
	readonly placement: HistoryPlacement;
	readonly userState: unknown;
	readonly entryKey: string;
}): Result.Result<HostHistoryEntry, HistoryStateError> {
	const written = Result.try(() => {
		const current = readStateRecord(window.history.state);
		const position = selectWrittenPosition({
			current: readPosition(current),
			placement: input.placement,
		});
		const next: Record<string, unknown> = {
			[USER_STATE_FIELD]: input.userState,
			[ENTRY_KEY_FIELD]: input.entryKey,
			[ENTRY_EPOCH_FIELD]: position.epoch,
			[ENTRY_INDEX_FIELD]: position.index,
		};
		if (input.placement === "push") {
			window.history.pushState(next, "", input.href);
		} else {
			window.history.replaceState(
				{ ...current, ...next },
				"",
				input.href,
			);
		}
		return position;
	});
	if (Result.isFailure(written)) {
		return Result.fail({
			kind: "history-state-error",
			msg: "The browser refused the history write",
			cause: written.failure,
		});
	}
	// Browsers can silently rate-limit history writes. Check the key and
	// position too, since boot and same-URL writes can preserve the address.
	const entry = readBrowserHistoryEntry();
	if (Result.isFailure(entry)) {
		return Result.fail({
			...entry.failure,
			unrestored: {
				href: input.href,
				entryKey: input.entryKey,
				position: written.success,
				placement: input.placement === "push" ? "push" : "replace",
			},
		});
	}
	const { href, entryKey, position } = entry.success;
	if (
		href !== input.href ||
		entryKey !== input.entryKey ||
		position?.epoch !== written.success.epoch ||
		position.index !== written.success.index
	) {
		return Result.fail({
			kind: "history-state-error",
			msg: "The browser did not apply the history write",
			cause: new Error(
				"The current history entry differs from the requested entry.",
			),
		});
	}
	return entry;
}

type RememberedScroll = ReadonlyArray<readonly [string, ScrollPosition]>;

/** One remembered position when the stored entry has that shape. */
function readRememberedEntry(
	entry: unknown,
): ReadonlyArray<readonly [string, ScrollPosition]> {
	if (!Array.isArray(entry)) {
		return [];
	}
	const key: unknown = entry[0];
	const position: unknown = entry[1];
	if (
		typeof key !== "string" ||
		typeof position !== "object" ||
		position === null ||
		!("x" in position) ||
		!("y" in position) ||
		typeof position.x !== "number" ||
		typeof position.y !== "number" ||
		!Number.isFinite(position.x) ||
		!Number.isFinite(position.y)
	) {
		return [];
	}
	return [[key, { x: position.x, y: position.y }] as const];
}

/** The remembered positions; storage that is absent, unreadable, or not in this shape remembers nothing. */
function readRemembered(): RememberedScroll {
	const stored = Result.try(() => sessionStorage.getItem(SCROLL_STORAGE_KEY));
	if (Result.isFailure(stored) || stored.success === null) {
		return [];
	}
	const text = stored.success;
	const parsed = Result.try(() => JSON.parse(text) as unknown);
	if (Result.isFailure(parsed) || !Array.isArray(parsed.success)) {
		return [];
	}
	return parsed.success.flatMap(readRememberedEntry);
}

/** Remembers the scroll position of the entry that `key` names. */
export function rememberScroll(key: string, scroll: ScrollPosition): void {
	const entries = readRemembered().filter(([other]) => other !== key);
	entries.push([key, scroll]);
	// A failed storage write must not prevent navigation.
	Result.try(() => {
		sessionStorage.setItem(
			SCROLL_STORAGE_KEY,
			JSON.stringify(entries.slice(-REMEMBERED_SCROLL_LIMIT)),
		);
	});
}

export function recallScroll(key: string): ScrollPosition | undefined {
	return readRemembered().find(([other]) => other === key)?.[1];
}

/** The URL without its fragment. */
function readUrlWithoutFragment(url: URL): string {
	const fragmentStart = url.href.indexOf("#");
	return fragmentStart === -1 ? url.href : url.href.slice(0, fragmentStart);
}

type RecoverHistoryWriteFn = (movement: {
	readonly placement: "push" | "replace";
	readonly departed: HostHistoryEntry;
	readonly arrived: HostHistoryEntry;
}) =>
	| Exclude<CancelTraversalResult, { kind: "replaced" }>
	| { readonly kind: "deferred" | "superseded" };

/** A fragment change alone does not load a new document. Write that
 * entry first, then reload it and report any failure to the host. */
export function loadDocument(
	load: HostDocumentLoad,
	recoverWriteFn: RecoverHistoryWriteFn,
): HostDocumentLoadResult {
	if (load.kind === "reload") {
		return Result.mapError(
			Result.try(() => window.location.reload()),
			historyRefusal,
		);
	}
	const urls = Result.try(() => {
		const current = new URL(window.location.href);
		return { current, target: new URL(load.href, current) };
	});
	if (Result.isFailure(urls)) {
		return Result.fail({ cause: urls.failure });
	}
	const { current, target } = urls.success;
	if (
		!target.href.includes("#") ||
		readUrlWithoutFragment(target) !== readUrlWithoutFragment(current)
	) {
		return Result.mapError(
			Result.try(() => {
				if (load.kind === "push") {
					window.location.assign(target.href);
				} else {
					window.location.replace(target.href);
				}
			}),
			historyRefusal,
		);
	}
	const before = readHistorySnapshot();
	if (Result.isFailure(before)) {
		return Result.fail({ cause: before.failure.cause });
	}
	// A reload handler can mutate the object that history.state returned.
	const snapshot = Result.try(() => {
		return load.kind === "replace"
			? structuredClone(before.success.snapshot)
			: undefined;
	});
	if (Result.isFailure(snapshot)) {
		return Result.fail({ cause: snapshot.failure });
	}
	// A fresh key distinguishes an applied write from a rate-limited one
	// even when the current entry already has the requested fragment.
	const written = writeBrowserHistoryEntry({
		href: target.href,
		placement: load.kind,
		entryKey: createRandomId(),
		userState: undefined,
	});
	if (Result.isFailure(written)) {
		return Result.fail(written.failure);
	}
	const movement = {
		placement: load.kind,
		departed: before.success.entry,
		arrived: written.success,
	};
	const reload = Result.try(() => window.location.reload());
	if (Result.isSuccess(reload)) {
		return Result.succeed(movement);
	}
	// The browser has already changed history. Never overwrite a later
	// navigation. Going back after a push leaves that entry in Forward.
	const observed = readBrowserHistoryEntry();
	const recovery = Result.isFailure(observed)
		? { kind: "failed", cause: observed.failure.cause }
		: !sameHistoryEntry({
					expected: written.success,
					observed: observed.success,
			  })
			? { kind: "superseded" }
			: load.kind === "push"
				? recoverWriteFn({ ...movement, placement: "push" })
				: restoreReplacedEntry(
						before.success.entry,
						snapshot.success,
						recoverWriteFn,
					);
	return Result.fail({
		...(recovery.kind === "failed" || recovery.kind === "superseded"
			? { unrestored: movement }
			: {}),
		cause: {
			kind: "interrupted-reload",
			message:
				"The browser changed history and refused the document reload.",
			placement: load.kind,
			cause: reload.failure,
			recovery,
		},
	});
}

function restoreReplacedEntry(
	departed: HostHistoryEntry,
	snapshot: unknown,
	recoverWriteFn: RecoverHistoryWriteFn,
): ReturnType<RecoverHistoryWriteFn> {
	const restored = Result.try(() =>
		window.history.replaceState(snapshot, "", departed.href),
	);
	if (Result.isFailure(restored)) {
		return { kind: "failed", cause: restored.failure };
	}
	const current = readHistorySnapshot();
	if (Result.isFailure(current)) {
		return { kind: "failed", cause: current.failure.cause };
	}
	const { entry, snapshot: restoredState } = current.success;
	if (
		!sameHistorySlot({ expected: departed, observed: entry }) ||
		(entry.userState === undefined) !== (departed.userState === undefined)
	) {
		return {
			kind: "failed",
			cause: new Error(
				"The browser did not restore the replaced history entry.",
			),
		};
	}
	// The temporary entry had a fresh key. Restoring the original key in
	// this synchronous write restores the original snapshot, even for values
	// such as typed arrays that have new object identities after cloning.
	if (departed.stateRevision !== undefined) {
		stateRevisions.set(
			readStateRecord(restoredState),
			departed.stateRevision,
		);
	}
	return recoverWriteFn({
		placement: "replace",
		departed,
		arrived: { ...entry, stateRevision: departed.stateRevision },
	});
}

/**
 * Moves the browser by a nonzero number of entries; the move completes later,
 * with a `popstate` event. A distance of zero would reload the document.
 */
export function traverseHistory(delta: number): Result.Result<void, unknown> {
	if (!checkHistoryDelta(delta) || delta === 0) {
		return Result.fail(
			new RangeError(
				"A browser history move requires a nonzero signed 32-bit integer.",
			),
		);
	}
	return Result.try(() => window.history.go(delta));
}
