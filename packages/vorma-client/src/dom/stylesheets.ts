import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import type { AssetRequestPriority } from "../protocol/contract.ts";
import {
	ASSET_REQUEST_PRIORITY,
	DOCUMENT_PROTOCOL,
	DEV_CSS_HANDOFF_SYMBOL,
	DOM_EVENT_LOAD,
	DOM_EVENT_ERROR,
	STYLESHEET_LINK_SYMBOLS,
} from "../protocol/contract.ts";
import type {
	PreparationState,
	StylesheetEvent,
	StylesheetRequestPriority,
} from "./stylesheet-state.ts";
import { transitionStylesheet } from "./stylesheet-state.ts";

/*
Managed stylesheets are the stylesheet bundles that Vorma adds to the document
for the pages that client navigation commits. For each bundle that the document
does not have, a preparation inserts a stylesheet link with a media query that
matches no medium, so that the stylesheet loads and the browser parses it
without applying it. In the same task, a foreground preparation inserts a style preload
for the same URL before the stylesheet link. Chromium gives a stylesheet with a
media query that matches no medium a lower request priority than a style
preload, so the preload starts the request at the priority of a style preload,
and the stylesheet link uses the preload's response. The browser makes one
request for the bundle, also when its response is not cacheable. The
preparation waits for the `load` or `error` event of the stylesheet link
itself, which fires after the browser has parsed the stylesheet or has failed
to load it.

At commit, `applyStylesheets` removes each prepared link's media query in the
synchronous commit section, which also changes the DOM for the destination, so
each parsed stylesheet applies in the same task as that DOM change. A
stylesheet that failed to load does not fail the navigation. Its link leaves
the document when the load fails, the commit applies nothing for it, and the
next preparation of that bundle inserts and waits for a new stylesheet.

A preparation returns the page's stylesheets, and the commit applies exactly
those. Two preparations that share a bundle share its stylesheet, so each
commit reads that stylesheet's own state, also after an earlier commit applied
it or after its load failed.

There is no time limit. A stylesheet request that never settles keeps the
preparation, and therefore the navigation, pending until a newer navigation
supersedes it, as a browser's own document navigation waits for its
stylesheets. A new stylesheet link takes the place that the destination's
bundle order gives it among the managed stylesheets that the document has when
the preparation inserts it. A commit corrects conflicting
orders with a state-preserving DOM move. Removing and reinserting a link would
load the stylesheet again. The commit removes departing styles or
disables them while another preparation holds them. Entry styles and dynamic
imports remain active for the document.
*/

const BUNDLE_ATTR = DOCUMENT_PROTOCOL.attrs.cssBundle;
const PERSISTENT_ATTR = DOCUMENT_PROTOCOL.attrs.cssPersistent;
const PRELOAD_ATTR = DOCUMENT_PROTOCOL.attrs.cssPreload;
const UNAPPLIED_MEDIA = DOCUMENT_PROTOCOL.unappliedMedia;

const LAZY_STYLESHEET_SYMBOL = STYLESHEET_LINK_SYMBOLS.lazyStylesheet;
const REQUESTED_STYLESHEET_SYMBOL = STYLESHEET_LINK_SYMBOLS.requestedStylesheet;

function readRequestedStylesheet(link: HTMLLinkElement) {
	return Reflect.get(link, REQUESTED_STYLESHEET_SYMBOL) as string | undefined;
}
const APPLY_PREPARED_STYLESHEET_SYMBOL =
	STYLESHEET_LINK_SYMBOLS.applyPreparedStylesheet;

/** Shared by the build loader and the host, including across hook attachment. */
type LazyStylesheet = {
	readonly ready: Promise<HTMLLinkElement | undefined>;
	readonly replaceFn: (
		path: string,
		reportFailureFn: (() => void) | undefined,
	) => HTMLLinkElement;
};

// A replacement detaches the old link without settling the import. A
// synchronous commit and an asynchronous waiter must consult the same state.
const lazySettlements = new WeakMap<
	LazyStylesheet["ready"],
	Deferred.Deferred<void>
>();
function resolveLazySettlement({ ready }: LazyStylesheet) {
	const known = lazySettlements.get(ready);
	if (known !== undefined) {
		return known;
	}
	const settled = Deferred.makeUnsafe<void>();
	function finish() {
		Deferred.doneUnsafe(settled, Effect.void);
	}
	void ready.then(finish, finish);
	lazySettlements.set(ready, settled);
	return settled;
}

function readLazyStylesheet(link: HTMLLinkElement): LazyStylesheet | undefined {
	return Reflect.get(link, LAZY_STYLESHEET_SYMBOL) as
		| LazyStylesheet
		| undefined;
}

type StylesheetPreparation = {
	/** A development CSS update replaces the link and its URL together. */
	path: string;
	link: HTMLLinkElement;
	/** Completes when the stylesheet loads, fails, or loses its last hold. */
	readonly settled: Deferred.Deferred<void>;
	/** Promise counterpart for non-Effect callers (lazy stylesheet imports). */
	readonly settledPromise: Promise<void>;
	readonly resolveSettledFn: () => void;
	/** Active holds keeping this prepared stylesheet in the document while loading or loaded. */
	holdCount: number;
	/** Whether an asset preload holds this stylesheet; it holds at most one hold, which the next commit releases. */
	hasBackgroundHold: boolean;
	state: PreparationState;
};

/** One stylesheet of a page: one that the document has applied, one that a preparation loads, or one requested under a closed scope. */
type PageStylesheet =
	| {
			readonly kind: "dynamic-import";
			readonly path: string;
			readonly link: HTMLLinkElement;
			readonly settled: Deferred.Deferred<void>;
	  }
	| {
			readonly kind: "prepared";
			readonly preparation: StylesheetPreparation;
	  }
	| { readonly kind: "released"; readonly path: string };

/** The stylesheets of one page, in the page's bundle order, as a commit applies them. */
export type PageStylesheets = ReadonlyArray<PageStylesheet>;

const preparations = new WeakMap<HTMLLinkElement, StylesheetPreparation>();

// An edit can merge an active layout, speculative preload and pack, or even
// two layouts that now share a URL. Forward their existing holds and handles
// to one owner. Compress the path when another merge follows a previous one.
function resolvePreparationOwner(
	preparation: StylesheetPreparation,
): StylesheetPreparation {
	let owner = preparation;
	for (;;) {
		const current = preparations.get(owner.link);
		if (current === undefined || current === owner) {
			return owner;
		}
		owner = current;
		preparations.set(preparation.link, owner);
	}
}

function createPreparedStylesheet(
	preparation: StylesheetPreparation,
): PageStylesheet {
	return {
		kind: "prepared",
		get preparation() {
			return resolvePreparationOwner(preparation);
		},
	};
}

/** Share the same in-flight link with dynamic imports, even outside the active host. */
function trackPreparation(preparation: StylesheetPreparation): void {
	const { link } = preparation;
	Reflect.set(link, APPLY_PREPARED_STYLESHEET_SYMBOL, () => {
		const pending = readLazyStylesheet(link);
		if (pending !== undefined) {
			return pending.ready;
		}
		const state = preparation.state;
		if (state.kind !== "loading" && state.kind !== "loaded") {
			return Promise.resolve(state.kind === "applied" ? link : undefined);
		}
		if (!tryAcquireHold(preparation)) {
			return Promise.resolve(undefined);
		}
		return trackLazyStylesheet({
			link,
			path: preparation.path,
			preparation,
		});
	});
	preparations.set(link, preparation);
}

/** A commit's bundles that the document cannot apply. */
export type UnpreparedStylesheetsError = {
	readonly kind: "unprepared-stylesheets";
	/** The bundles without an applied stylesheet and without a prepared stylesheet that has loaded or failed to load. */
	readonly bundles: ReadonlyArray<string>;
};

type ManagedLinkIndex = {
	readonly allApplied: Array<HTMLLinkElement>;
	readonly allPreloaded: Array<HTMLLinkElement>;
	readonly applied: Map<string, HTMLLinkElement>;
	readonly preloaded: Map<string, HTMLLinkElement>;
};

function indexManagedLinks(): ManagedLinkIndex {
	const allApplied: Array<HTMLLinkElement> = [];
	const allPreloaded: Array<HTMLLinkElement> = [];
	const applied = new Map<string, HTMLLinkElement>();
	const preloaded = new Map<string, HTMLLinkElement>();
	for (const link of document.head.querySelectorAll<HTMLLinkElement>(
		DOCUMENT_PROTOCOL.elements.link,
	)) {
		const bundle = link.getAttribute(BUNDLE_ATTR);
		if (bundle !== null) {
			allApplied.push(link);
			if (!applied.has(bundle) || link.hasAttribute(PERSISTENT_ATTR)) {
				applied.set(bundle, link);
			}
		}
		const preload = link.getAttribute(PRELOAD_ATTR);
		if (preload !== null) {
			allPreloaded.push(link);
			if (!preloaded.has(preload)) {
				preloaded.set(preload, link);
			}
		}
	}
	return { allApplied, allPreloaded, applied, preloaded };
}

/** Reads the stylesheet bundles that the initial document applied. */
export function readDocumentStylesheets(): PageStylesheets {
	return Array.from(indexManagedLinks().applied, ([path, link]) => {
		return createPreparedStylesheet(adoptAppliedLink(link, path));
	});
}

/** Preserve outstanding stylesheet handles across a successful development CSS swap. */
function replaceDevStylesheet(input: {
	readonly previous: HTMLLinkElement;
	readonly next: HTMLLinkElement;
}): void {
	const preparation = preparations.get(input.previous);
	const path = input.next.getAttribute(BUNDLE_ATTR);
	if (preparation?.state.kind !== "applied" || path === null) {
		return;
	}
	const incoming = preparations.get(input.next);
	if (incoming !== undefined && incoming !== preparation) {
		preparation.holdCount += incoming.holdCount;
	}
	preparation.state = { kind: "applied" };
	preparation.link = input.next;
	preparation.path = path;
	trackPreparation(preparation);
}

type BootstrapCss = {
	readonly loading: ReadonlyArray<HTMLLinkElement>;
	readonly onFailureFn: () => void;
};

type DevCssHandoff = {
	readonly targetsByOriginalBundle: Map<string, string>;
	readonly importedBundles: Set<string>;
	readonly originalBundlesByLink: WeakMap<HTMLLinkElement, Set<string>>;
	readonly resolveFn: (
		originalBundles: ReadonlyArray<string>,
	) => ReadonlyArray<string>;
	readonly onImportFn: () => void;
	/** Only a successful replacement inherits a link's original bundles. */
	readonly releaseLinkFn: (input: {
		readonly previous: HTMLLinkElement;
		readonly next?: HTMLLinkElement;
	}) => void;
	readonly takeFn?: (input: {
		readonly hasLiveHost: boolean;
	}) => BootstrapCss;
};

function readDevCssHandoff(): DevCssHandoff | undefined {
	return Reflect.get(document, DEV_CSS_HANDOFF_SYMBOL) as
		| DevCssHandoff
		| undefined;
}

/**
 * Claim every active and pending link in the same task that installs the
 * host. The bootstrap script detaches its listeners before returning.
 * Capture initial handles before any load can change a link's URL.
 */
export function takeBootstrapStylesheets(input: {
	readonly scope: Scope.Scope;
	readonly referencedBundles: Iterable<string>;
	readonly hasLiveHost: boolean;
}) {
	const handoff = readDevCssHandoff();
	if (handoff === undefined) {
		return undefined;
	}
	const bootstrap = handoff.takeFn?.({ hasLiveHost: input.hasLiveHost });
	if (bootstrap === undefined && handoff.targetsByOriginalBundle.size === 0) {
		return undefined;
	}
	const links = indexManagedLinks();
	const applied = new Map<string, string>();
	const latest = new Map<string, string>();
	for (const link of links.allApplied) {
		for (const original of handoff.originalBundlesByLink.get(link) ?? []) {
			applied.set(original, link.getAttribute(BUNDLE_ATTR)!);
		}
	}
	const referenced = new Set(input.referencedBundles);
	for (const [original, target] of handoff.targetsByOriginalBundle) {
		if (
			original !== target &&
			(applied.has(original) ||
				referenced.has(original) ||
				handoff.importedBundles.has(original))
		) {
			latest.set(original, target);
		}
	}
	const stylesheets = readDocumentStylesheets();
	// The first host owns every swap until the last host detaches. A second
	// boot only needs handles and mappings, even during a lazy load event.
	if (input.hasLiveHost) {
		return { stylesheets, applied, latest };
	}
	const loading = (bootstrap?.loading ?? []).map((link) => {
		return trackLoadingStylesheet({
			link,
			path: link.getAttribute(PRELOAD_ATTR)!,
			priority: { kind: "background" },
			hold: "scoped",
		});
	});
	// An edit can have one download and several independently applied
	// links. Each link owns its own swap and must follow a later retry.
	for (const link of links.allApplied) {
		const path = link.getAttribute(BUNDLE_ATTR)!;
		const replacement = readRequestedStylesheet(link);
		if (replacement === undefined || replacement === path) {
			continue;
		}
		const owner = adoptAppliedLink(link, path);
		const pending =
			owner.state.kind === "applied"
				? owner.state.replacement
				: undefined;
		if (pending?.kind === "loading") {
			if (pending.target === replacement) {
				continue;
			}
			owner.state = { kind: "applied" };
			pending.cancelFn();
		}
		const preloaded = links.preloaded.get(replacement);
		if (
			preloaded !== undefined &&
			(readLazyStylesheet(preloaded) !== undefined ||
				findHoldablePreparation({
					path: replacement,
					linkIndex: links,
				}) !== undefined)
		) {
			startDevStylesheetSwap({
				owner,
				replacement,
				scope: input.scope,
				onFailureFn: bootstrap?.onFailureFn,
			});
		} else {
			// Follow the next build or an import retry while retaining the
			// last stylesheet that actually applied.
			owner.state = {
				kind: "applied",
				replacement: { kind: "failed" },
			};
		}
	}
	for (const preparation of loading) {
		releaseStylesheetHold(preparation);
	}
	return { stylesheets, applied, latest };
}

/** Start replacements before a pack or navigation can request their URLs. */
export function updateDevStylesheets(input: {
	readonly scope: Scope.Scope;
	readonly pairs: ReadonlyArray<readonly [string, string]>;
	readonly onFailureFn: (() => void) | undefined;
	readonly onAcceptedFn: () => void;
}): "reload" | "swap" {
	const replacements = new Map(input.pairs);
	const destinations = new Set(replacements.values());
	const converging = new Set<string>();
	const updates = [];
	const links = indexManagedLinks();
	for (const link of links.allApplied) {
		const path = link.getAttribute(BUNDLE_ATTR)!;
		const previous = preparations.get(link)?.state;
		const pending =
			previous?.kind === "applied" ? previous.replacement : undefined;
		const requested = readRequestedStylesheet(link) ?? path;
		const replacement = replacements.get(requested);
		// A chain or cycle needs the same active URL in two positions if
		// any transfer fails. Check the entire batch, including lag from an
		// earlier edit, before starting even a synchronous replacement.
		if (destinations.has(path) && (replacement ?? requested) !== path) {
			return "reload";
		}
		if (replacement !== undefined) {
			updates.push({ link, path, pending, replacement });
			if (replacement !== path) {
				converging.add(replacement);
			}
		}
	}
	input.onAcceptedFn();
	// Retire every superseded load before merging owners. A duplicate can
	// disappear in the merge, taking its last cancellation handle with it.
	for (const { link, path, pending, replacement } of updates) {
		if (pending?.kind !== "lazy" || replacement === path) {
			adoptAppliedLink(link, path).state = { kind: "applied" };
		}
		if (pending?.kind === "loading") {
			pending.cancelFn();
		}
	}
	// Converging on an applied URL must also merge its existing copies.
	// Transfer every handle and persistence marker to one cascade position.
	for (const link of links.allApplied) {
		const path = link.getAttribute(BUNDLE_ATTR)!;
		const active = links.applied.get(path)!;
		if (converging.has(path) && link !== active) {
			activateDevSwap({ previous: link, next: active });
		}
	}
	for (const link of links.allPreloaded) {
		const target = replacements.get(link.getAttribute(PRELOAD_ATTR)!);
		if (target !== undefined) {
			readLazyStylesheet(link)?.replaceFn(target, input.onFailureFn);
		}
	}
	for (const { link, path, replacement } of updates) {
		if (!link.isConnected) {
			continue;
		}
		const owner = adoptAppliedLink(link, path);
		if (replacement === path) {
			Reflect.deleteProperty(link, REQUESTED_STYLESHEET_SYMBOL);
		} else {
			Reflect.set(link, REQUESTED_STYLESHEET_SYMBOL, replacement);
		}
		if (replacement !== path) {
			startDevStylesheetSwap({
				scope: input.scope,
				owner,
				replacement,
				onFailureFn: input.onFailureFn,
			});
		}
	}
	return "swap";
}

function activateDevSwap(input: {
	readonly previous: HTMLLinkElement;
	readonly next: HTMLLinkElement;
	readonly preparation?: StylesheetPreparation | undefined;
}) {
	const { previous, next, preparation } = input;
	// The first occurrence of a shared URL sets its cascade position.
	if (
		!next.hasAttribute(BUNDLE_ATTR) ||
		(previous.compareDocumentPosition(next) &
			Node.DOCUMENT_POSITION_FOLLOWING) !==
			0
	) {
		document.head.moveBefore(next, previous);
	}
	if (preparation) {
		updateStylesheet(preparation, "apply");
	}
	if (previous.hasAttribute(PERSISTENT_ATTR)) {
		next.setAttribute(PERSISTENT_ATTR, "");
	}
	Reflect.deleteProperty(next, REQUESTED_STYLESHEET_SYMBOL);
	replaceDevStylesheet({ previous, next });
	if (previous !== next) {
		readDevCssHandoff()?.releaseLinkFn({ previous, next });
		previous.remove();
	}
}

// A dynamic import keeps its stylesheet for the document even when the
// browser host goes away. Its final link must also replace any older owner.
function followLazyDevSwap(owner: StylesheetPreparation, lazy: LazyStylesheet) {
	const { link } = owner;
	const previous =
		owner.state.kind === "applied" ? owner.state.replacement : undefined;
	const { ready } = lazy;
	owner.state = {
		kind: "applied",
		replacement: { kind: "lazy", ready },
	};
	if (previous?.kind === "lazy" && previous.ready === ready) {
		return;
	}
	void ready.then((next) => {
		const current =
			owner.state.kind === "applied"
				? owner.state.replacement
				: undefined;
		if (
			current?.kind !== "lazy" ||
			current.ready !== ready ||
			!link.isConnected
		) {
			return;
		}
		if (next?.isConnected) {
			activateDevSwap({ previous: link, next });
		} else {
			owner.state = {
				kind: "applied",
				replacement: { kind: "failed" },
			};
		}
	});
}

/** Only the current edit of a still-applied link may take its place in the cascade. */
function startDevStylesheetSwap(input: {
	readonly scope: Scope.Scope;
	readonly owner: StylesheetPreparation;
	readonly replacement: string;
	readonly onFailureFn: (() => void) | undefined;
}): void {
	const { owner, replacement } = input;
	const { link } = owner;
	const preloaded = indexManagedLinks().preloaded.get(replacement);
	const lazy = preloaded && readLazyStylesheet(preloaded);
	if (lazy) {
		followLazyDevSwap(owner, lazy);
		return;
	}
	const swap = Effect.withFiber((fiber) => {
		const state: PreparationState = {
			kind: "applied",
			replacement: {
				kind: "loading",
				target: replacement,
				cancelFn: () => fiber.interruptUnsafe(),
			},
		};
		owner.state = state;
		return Effect.scoped(
			Effect.gen(function* () {
				const prepared = yield* prepareStylesheets([replacement]);
				yield* prepared.ready;
				if (
					owner.state !== state ||
					!link.isConnected ||
					readRequestedStylesheet(link) !== replacement
				) {
					return;
				}
				const sheet = prepared.stylesheets[0]!;
				if (sheet.kind === "released") {
					return;
				}
				const next =
					sheet.kind === "prepared"
						? sheet.preparation.link
						: sheet.link;
				if (!next.isConnected) {
					return;
				}
				activateDevSwap({
					previous: link,
					next,
					preparation:
						sheet.kind === "prepared"
							? sheet.preparation
							: undefined,
				});
			}),
		).pipe(
			Effect.onExit((exit) => {
				return Effect.sync(() => {
					if (owner.state !== state) {
						return;
					}
					if (readRequestedStylesheet(link) !== replacement) {
						owner.state = { kind: "applied" };
						return;
					}
					if (
						!link.isConnected ||
						(Exit.isFailure(exit) &&
							Cause.hasInterruptsOnly(exit.cause))
					) {
						const pending =
							indexManagedLinks().preloaded.get(replacement);
						const shared = pending && readLazyStylesheet(pending);
						if (link.isConnected && shared) {
							followLazyDevSwap(owner, shared);
						} else {
							owner.state = { kind: "applied" };
						}
						return;
					}
					owner.state = {
						kind: "applied",
						replacement: { kind: "failed" },
					};
					input.onFailureFn?.();
				});
			}),
		);
	});
	Effect.runSync(
		Effect.forkIn(swap, input.scope, { startImmediately: true }),
	);
}

/** The bundles of a page's stylesheets, in the page's order. */
export function listStylesheetBundles(
	stylesheets: PageStylesheets,
): ReadonlyArray<string> {
	return stylesheets.map((stylesheet) => {
		return stylesheet.kind === "prepared"
			? stylesheet.preparation.path
			: stylesheet.path;
	});
}

function tryAcquireHold(preparation: StylesheetPreparation): boolean {
	const { state } = preparation;
	if (state.kind === "removed" || state.kind === "failed") {
		return false;
	}
	preparation.holdCount += 1;
	return true;
}

function releaseStylesheetHold(held: StylesheetPreparation): void {
	const preparation = resolvePreparationOwner(held);
	if (preparation.holdCount <= 0) {
		return;
	}
	preparation.holdCount -= 1;
	if (preparation.holdCount === 0 && preparation.state.kind !== "applied") {
		updateStylesheet(preparation, "release");
	}
}

function acquireAdditionalHold(
	preparation: StylesheetPreparation,
): Effect.Effect<boolean, never, Scope.Scope> {
	return Effect.gen(function* () {
		const scope = yield* Effect.scope;
		const held = yield* Effect.acquireRelease(
			Effect.sync(() => tryAcquireHold(preparation)),
			(acquired) => {
				return acquired
					? Effect.sync(() => releaseStylesheetHold(preparation))
					: Effect.void;
			},
		);
		return held && scope.state._tag !== "Closed";
	});
}

/** An initial document link can also serve a pending navigation or a resident pack. */
function adoptAppliedLink(
	link: HTMLLinkElement,
	path: string,
): StylesheetPreparation {
	const known = preparations.get(link);
	if (known !== undefined) {
		return known;
	}
	const settled = Deferred.makeUnsafe<void>();
	Deferred.doneUnsafe(settled, Effect.void);
	const preparation: StylesheetPreparation = {
		link,
		path,
		settled,
		settledPromise: Promise.resolve(),
		resolveSettledFn: () => {},
		holdCount: 0,
		hasBackgroundHold: false,
		state: { kind: "applied" },
	};
	trackPreparation(preparation);
	return preparation;
}

/**
 * Starts managed stylesheet loads inside the surrounding `Scope` and returns
 * the page stylesheets plus an `Effect` that waits for every load or error
 * without applying destination styles. Closing the `Scope` releases each hold,
 * and releasing the last hold removes any stylesheet that was not applied.
 * `ready` stays pending while a stylesheet request is pending, because the
 * wait has no time limit.
 */
export function prepareStylesheets(
	bundles: ReadonlyArray<string>,
	priority: AssetRequestPriority = ASSET_REQUEST_PRIORITY.auto,
): Effect.Effect<
	{
		readonly stylesheets: PageStylesheets;
		readonly ready: Effect.Effect<void>;
	},
	never,
	Scope.Scope
> {
	return Effect.gen(function* () {
		const scope = yield* Effect.scope;
		const order = [...new Set(bundles)];
		const linkIndex = indexManagedLinks();
		const stylesheets: Array<PageStylesheet> = [];
		const waits: Array<Effect.Effect<void>> = [];
		for (const [index, path] of order.entries()) {
			const applied = linkIndex.applied.get(path);
			if (applied !== undefined) {
				const preparation = adoptAppliedLink(applied, path);
				const held = yield* acquireAdditionalHold(preparation);
				stylesheets.push(
					held
						? createPreparedStylesheet(preparation)
						: { kind: "released", path },
				);
				continue;
			}
			if (scope.state._tag === "Closed") {
				stylesheets.push({ kind: "released", path });
				continue;
			}
			const loading = linkIndex.preloaded.get(path) ?? null;
			if (loading !== null) {
				const lazyStylesheet = readLazyStylesheet(loading);
				if (lazyStylesheet !== undefined) {
					const settled = resolveLazySettlement(lazyStylesheet);
					stylesheets.push({
						kind: "dynamic-import",
						path,
						link: loading,
						settled,
					});
					waits.push(Deferred.await(settled));
					continue;
				}
			}
			const preparation = yield* acquireStylesheet({
				priority,
				order,
				index,
				path,
				linkIndex,
			});
			stylesheets.push(createPreparedStylesheet(preparation));
			waits.push(Deferred.await(preparation.settled));
		}
		return {
			stylesheets,
			ready:
				waits.length === 0
					? Effect.void
					: waits.length === 1
						? waits[0]!
						: Effect.forEach(waits, (wait) => wait, {
								concurrency: "unbounded",
								discard: true,
							}),
		};
	});
}

/**
 * The place for a new stylesheet of the bundle at `index` of the destination's
 * order: after the nearest earlier bundle that the document has, else before
 * the nearest later one, else at the end of the head. Prefetch order must not
 * determine the cascade order of newly applied bundles, so the destination's
 * order relative to the managed stylesheets that the document already has,
 * applied or prepared, decides the place.
 */
function findInsertionPoint(input: {
	readonly order: ReadonlyArray<string>;
	readonly index: number;
	readonly linkIndex: ManagedLinkIndex;
}): { readonly parent: Node; readonly before: Node | null } {
	function findIndexedLink(bundle: string): HTMLLinkElement | undefined {
		const applied = input.linkIndex.applied.get(bundle);
		if (applied?.parentNode != null) {
			return applied;
		}
		const preloaded = input.linkIndex.preloaded.get(bundle);
		if (preloaded?.parentNode != null) {
			return preloaded;
		}
		return undefined;
	}
	for (let cursor = input.index - 1; cursor >= 0; cursor -= 1) {
		const link = findIndexedLink(input.order[cursor]!);
		if (link?.parentNode != null) {
			return { parent: link.parentNode, before: link.nextSibling };
		}
	}
	for (
		let cursor = input.index + 1;
		cursor < input.order.length;
		cursor += 1
	) {
		const link = findIndexedLink(input.order[cursor]!);
		if (link?.parentNode != null) {
			return { parent: link.parentNode, before: link };
		}
	}
	return { parent: document.head, before: null };
}

/**
 * Acquires a scoped hold on the preparation that loads `path`. If the
 * surrounding `Scope` is already closed, `Effect.acquireRelease` executes the
 * release finalizer immediately and removes the newly inserted links.
 */
function acquireStylesheet(input: {
	readonly priority: AssetRequestPriority;
	readonly order: ReadonlyArray<string>;
	readonly index: number;
	readonly path: string;
	readonly linkIndex: ManagedLinkIndex;
}): Effect.Effect<StylesheetPreparation, never, Scope.Scope> {
	return Effect.gen(function* () {
		const previous = findHoldablePreparation(input);
		if (previous !== undefined) {
			const held = yield* acquireAdditionalHold(previous);
			if (held) {
				if (
					input.priority === ASSET_REQUEST_PRIORITY.auto &&
					previous.state.kind === "loading" &&
					previous.state.priority.kind === "background"
				) {
					previous.link.fetchPriority = ASSET_REQUEST_PRIORITY.auto;
				}
				return previous;
			}
		}
		return yield* Effect.acquireRelease(
			Effect.sync(() => {
				const created = insertPreparation({
					...input,
					priority:
						input.priority === ASSET_REQUEST_PRIORITY.low
							? "background"
							: "style-preload",
					hold: "scoped",
				});
				if (Result.isFailure(created)) {
					throw created.failure;
				}
				return created.success;
			}),
			(preparation) => {
				return Effect.sync(() => {
					releaseStylesheetHold(preparation);
				});
			},
		);
	});
}

/** The preparation of `path` that the document has and that is loading or loaded. */
function findHoldablePreparation(input: {
	readonly path: string;
	readonly linkIndex: ManagedLinkIndex;
}): StylesheetPreparation | undefined {
	const existing = input.linkIndex.preloaded.get(input.path);
	const previous =
		existing === undefined ? undefined : preparations.get(existing);
	const state = previous?.state;
	return state?.kind === "loading" || state?.kind === "loaded"
		? previous
		: undefined;
}

function trackLoadingStylesheet(input: {
	readonly link: HTMLLinkElement;
	readonly path: string;
	readonly priority: StylesheetRequestPriority;
	readonly hold: "scoped" | "until-commit";
}): StylesheetPreparation {
	const { link, path, priority } = input;
	const settled = Deferred.makeUnsafe<void>();
	const settledResolvers = Promise.withResolvers<void>();
	function handleLoad(): void {
		updateStylesheet(preparation, "load");
	}
	function handleError(): void {
		updateStylesheet(preparation, "error");
	}
	function removeListeners(): void {
		link.removeEventListener(DOM_EVENT_LOAD, handleLoad);
		link.removeEventListener(DOM_EVENT_ERROR, handleError);
	}
	const preparation: StylesheetPreparation = {
		path,
		link,
		settled,
		settledPromise: settledResolvers.promise,
		resolveSettledFn: settledResolvers.resolve,
		holdCount: 1,
		hasBackgroundHold: input.hold === "until-commit",
		state: {
			kind: "loading",
			priority,
			removeListenersFn: removeListeners,
		},
	};
	trackPreparation(preparation);
	link.addEventListener(DOM_EVENT_LOAD, handleLoad);
	link.addEventListener(DOM_EVENT_ERROR, handleError);
	return preparation;
}

/**
 * Inserts a stylesheet link for `path` that loads without applying, at the
 * place that the destination's bundle order gives it, with one hold. A
 * `style-preload` preparation inserts a style preload for the same URL before
 * the link, which gives the request the priority of a style preload. A
 * `background` preparation gives the link alone a low fetch priority.
 */
function insertPreparation(input: {
	readonly order: ReadonlyArray<string>;
	readonly index: number;
	readonly path: string;
	readonly linkIndex: ManagedLinkIndex;
	readonly priority: StylesheetRequestPriority["kind"];
	readonly hold: "scoped" | "until-commit";
}): Result.Result<StylesheetPreparation, unknown> {
	const { path, linkIndex } = input;
	linkIndex.preloaded.get(path)?.remove();
	linkIndex.preloaded.delete(path);
	const place = findInsertionPoint(input);
	const link = document.createElement(DOCUMENT_PROTOCOL.elements.link);
	link.rel = DOCUMENT_PROTOCOL.linkRelations.stylesheet;
	link.media = UNAPPLIED_MEDIA;
	link.crossOrigin = DOCUMENT_PROTOCOL.assetCrossOrigin;
	link.href = path;
	link.setAttribute(PRELOAD_ATTR, path);
	let priority: StylesheetRequestPriority;
	if (input.priority === "style-preload") {
		const preloadLink = document.createElement(
			DOCUMENT_PROTOCOL.elements.link,
		);
		preloadLink.rel = DOCUMENT_PROTOCOL.linkRelations.preload;
		preloadLink.as = DOCUMENT_PROTOCOL.styleDestination;
		preloadLink.crossOrigin = DOCUMENT_PROTOCOL.assetCrossOrigin;
		preloadLink.href = path;
		priority = { kind: "style-preload", preloadLink };
	} else {
		link.fetchPriority = ASSET_REQUEST_PRIORITY.low;
		priority = { kind: "background" };
	}
	const preparation = trackLoadingStylesheet({
		link,
		path,
		priority,
		hold: input.hold,
	});
	const inserted = Result.try(() => {
		if (priority.kind === "style-preload") {
			// The preload starts the request before the stylesheet link asks for the
			// same URL, so the stylesheet link uses the preload's response.
			place.parent.insertBefore(priority.preloadLink, place.before);
		}
		place.parent.insertBefore(link, place.before);
	});
	if (Result.isFailure(inserted)) {
		updateStylesheet(preparation, "release");
		preparations.delete(link);
		return Result.fail(inserted.failure);
	}
	linkIndex.preloaded.set(path, link);
	return Result.succeed(preparation);
}

/**
 * Starts a low-priority load of each bundle that the document has neither
 * applied nor is loading, without applying it, for an asset preload.
 * `bundles` is the destination's bundle order, which places each new
 * stylesheet as a navigation's preparation would. The asset preload keeps one
 * hold on each stylesheet of `bundles` that is loading or loaded, which no
 * scope releases, so that the stylesheet stays in the document, parsed and
 * unapplied, until the next commit or a load failure. A later
 * navigation's preparation of the bundle takes another hold on it instead of
 * loading the bundle again.
 */
export function preloadStylesheets(bundles: ReadonlyArray<string>): void {
	const order = [...new Set(bundles)];
	const linkIndex = indexManagedLinks();
	for (const [index, path] of order.entries()) {
		if (linkIndex.applied.has(path)) {
			continue;
		}
		const loading = linkIndex.preloaded.get(path);
		if (
			loading !== undefined &&
			readLazyStylesheet(loading) !== undefined
		) {
			continue;
		}
		const previous = findHoldablePreparation({ path, linkIndex });
		if (previous !== undefined) {
			if (!previous.hasBackgroundHold && tryAcquireHold(previous)) {
				previous.hasBackgroundHold = true;
			}
			continue;
		}
		insertPreparation({
			order,
			index,
			path,
			linkIndex,
			priority: "background",
			hold: "until-commit",
		});
	}
}

function releaseBackgroundHold(preparation: StylesheetPreparation): void {
	if (preparation.hasBackgroundHold) {
		preparation.hasBackgroundHold = false;
		releaseStylesheetHold(preparation);
	}
}

function updateStylesheet(
	preparation: StylesheetPreparation,
	event: StylesheetEvent,
): void {
	const previous = preparation.state;
	const next = transitionStylesheet(previous, event);
	if (next === previous) {
		return;
	}
	preparation.state = next;
	if (previous.kind === "loading") {
		previous.removeListenersFn();
		if (previous.priority.kind === "style-preload") {
			previous.priority.preloadLink.remove();
		}
	}
	if (next.kind === "removed" || next.kind === "failed") {
		preparation.link.remove();
	} else if (previous.kind === "applied" && next.kind === "loaded") {
		// A navigation can retain this very node and later apply it for a
		// different view after a development build has reused its URL.
		readDevCssHandoff()?.releaseLinkFn({ previous: preparation.link });
		if (previous.replacement?.kind === "loading") {
			previous.replacement.cancelFn();
		}
		preparation.link.media = UNAPPLIED_MEDIA;
		Reflect.deleteProperty(preparation.link, REQUESTED_STYLESHEET_SYMBOL);
		preparation.link.removeAttribute(BUNDLE_ATTR);
		preparation.link.setAttribute(PRELOAD_ATTR, preparation.path);
	} else if (next.kind === "applied") {
		preparation.link.removeAttribute(PRELOAD_ATTR);
		preparation.link.setAttribute(BUNDLE_ATTR, preparation.path);
		preparation.link.removeAttribute(DOCUMENT_PROTOCOL.attrs.media);
		// Activation takes over the speculative hold even outside a page
		// commit (a live edit or dynamic import can activate a preload).
		releaseBackgroundHold(preparation);
	}
	if (previous.kind === "loading") {
		Deferred.doneUnsafe(preparation.settled, Effect.void);
		preparation.resolveSettledFn();
	}
}

/** Whether the commit can use the page's stylesheet: applied, loaded, or failed to load. */
function checkSettledStylesheet(stylesheet: PageStylesheet): boolean {
	if (stylesheet.kind === "released") {
		return false;
	}
	if (stylesheet.kind === "dynamic-import") {
		return Deferred.isDoneUnsafe(stylesheet.settled);
	}
	const { state } = stylesheet.preparation;
	return (
		state.kind === "failed" ||
		((state.kind === "loaded" || state.kind === "applied") &&
			document.head.contains(stylesheet.preparation.link))
	);
}

/** Pre-validated stylesheet activation plan that has not yet mutated `<link>` elements. */
export type StylesheetsPlan = {
	readonly links: ReadonlyArray<HTMLLinkElement>;
	readonly departing: ReadonlyArray<HTMLLinkElement>;
	readonly background: ReadonlyArray<StylesheetPreparation>;
	readonly stylesheets: PageStylesheets;
};

/**
 * Checks that every stylesheet of a page is applied, loaded, or failed to load
 * without modifying any `<link>` elements in the document.
 */
export function planStylesheets(
	stylesheets: PageStylesheets,
): Result.Result<StylesheetsPlan, UnpreparedStylesheetsError> {
	const index = indexManagedLinks();
	const selected = new Set<HTMLLinkElement>();
	const unprepared = stylesheets.flatMap((stylesheet) => {
		if (checkSettledStylesheet(stylesheet)) {
			const link =
				stylesheet.kind === "prepared"
					? stylesheet.preparation.link
					: index.applied.get(stylesheet.path);
			if (
				link?.parentNode === document.head &&
				!link.hasAttribute(PERSISTENT_ATTR)
			) {
				selected.add(link);
			}
			return [];
		}
		return [
			stylesheet.kind === "prepared"
				? stylesheet.preparation.path
				: stylesheet.path,
		];
	});
	if (unprepared.length > 0) {
		return Result.fail({
			kind: "unprepared-stylesheets",
			bundles: unprepared,
		});
	}
	const departing = index.allApplied.filter(
		(link) => !selected.has(link) && !link.hasAttribute(PERSISTENT_ATTR),
	);
	const background = index.allPreloaded.flatMap((link) => {
		const preparation = preparations.get(link);
		return preparation?.hasBackgroundHold ? [preparation] : [];
	});
	return Result.succeed({
		stylesheets,
		links: [...selected],
		departing,
		background,
	});
}

/** Activates every prepared stylesheet in a previously validated plan. */
export function applyStylesheetsPlan(
	plan: StylesheetsPlan,
): Result.Result<void, unknown> {
	return Result.try(() => {
		// Walk backwards so each link has an ordered suffix to precede. A
		// speculative load may have inserted these links in any order.
		let next: HTMLLinkElement | undefined;
		for (const link of [...plan.links].reverse()) {
			if (
				next !== undefined &&
				(link.compareDocumentPosition(next) &
					Node.DOCUMENT_POSITION_PRECEDING) !==
					0
			) {
				document.head.moveBefore(link, next);
			}
			next = link;
		}
		for (const stylesheet of plan.stylesheets) {
			if (stylesheet.kind === "prepared") {
				updateStylesheet(stylesheet.preparation, "apply");
			}
		}
		for (const link of plan.departing) {
			if (link.hasAttribute(PERSISTENT_ATTR)) {
				continue;
			}
			const preparation = preparations.get(link);
			if (preparation === undefined) {
				link.remove();
				continue;
			}
			updateStylesheet(preparation, "deactivate");
			if (preparation.holdCount === 0) {
				updateStylesheet(preparation, "release");
			}
		}
		for (const preparation of plan.background) {
			releaseBackgroundHold(preparation);
		}
	});
}

/**
 * Applies a page's prepared stylesheets in the commit's synchronous section,
 * so that each stylesheet, which the browser has already parsed, applies in
 * the same task as the destination's DOM change. The destination determines
 * the cascade order. A failed stylesheet contributes no styles. If a required
 * link is missing or still loading, validation fails before any changes.
 */
export function applyStylesheets(
	stylesheets: PageStylesheets,
): Result.Result<void, unknown> {
	const planned = planStylesheets(stylesheets);
	if (Result.isFailure(planned)) {
		return Result.fail(planned.failure);
	}
	return applyStylesheetsPlan(planned.success);
}

function shareLazyStylesheet(index: ManagedLinkIndex, path: string) {
	const active = index.applied.get(path);
	if (active !== undefined) {
		active.setAttribute(PERSISTENT_ATTR, "");
		return { link: active, ready: Promise.resolve(active) };
	}
	const link = index.preloaded.get(path);
	if (link === undefined) {
		return undefined;
	}
	const applyFn = Reflect.get(link, APPLY_PREPARED_STYLESHEET_SYMBOL) as
		| (() => Promise<HTMLLinkElement | undefined>)
		| undefined;
	const ready = readLazyStylesheet(link)?.ready ?? applyFn?.();
	if (ready === undefined) {
		return undefined;
	}
	link.setAttribute(PERSISTENT_ATTR, "");
	return { link, ready };
}

function createLazyLink(path: string) {
	const link = document.createElement(DOCUMENT_PROTOCOL.elements.link);
	link.rel = DOCUMENT_PROTOCOL.linkRelations.stylesheet;
	link.crossOrigin = DOCUMENT_PROTOCOL.assetCrossOrigin;
	link.href = path;
	link.setAttribute(PRELOAD_ATTR, path);
	link.setAttribute(PERSISTENT_ATTR, "");
	return link;
}

// The module owns a single wait across edits. Each request has a fresh
// link, so a late event from a superseded URL cannot finish the new one.
function trackLazyStylesheet(input: {
	readonly link: HTMLLinkElement;
	readonly path: string;
	readonly preparation?: StylesheetPreparation;
	readonly pending?: PromiseWithResolvers<HTMLLinkElement | undefined>;
	readonly reportFailureFn?: (() => void) | undefined;
}): Promise<HTMLLinkElement | undefined> {
	const { link, path, preparation, reportFailureFn } = input;
	const pending =
		input.pending ?? Promise.withResolvers<HTMLLinkElement | undefined>();
	const lazy: LazyStylesheet = {
		ready: pending.promise,
		replaceFn: (target, notifyFn) => {
			detach();
			const existing = shareLazyStylesheet(indexManagedLinks(), target);
			const next = existing?.link ?? createLazyLink(target);
			if (existing !== undefined) {
				if (
					link.compareDocumentPosition(existing.link) &
					Node.DOCUMENT_POSITION_FOLLOWING
				) {
					document.head.moveBefore(existing.link, link);
				}
				pending.resolve(existing.ready);
			} else {
				void trackLazyStylesheet({
					link: next,
					path: target,
					pending,
					reportFailureFn: notifyFn,
				});
				link.before(next);
			}
			if (preparation) {
				link.removeAttribute(PERSISTENT_ATTR);
				releaseStylesheetHold(preparation);
			} else {
				link.remove();
			}
			return next;
		},
	};
	function detach() {
		Reflect.deleteProperty(link, LAZY_STYLESHEET_SYMBOL);
		link.removeEventListener(DOM_EVENT_LOAD, settle);
		link.removeEventListener(DOM_EVENT_ERROR, settle);
	}
	function settle(event: Event) {
		detach();
		const success = event.type === DOM_EVENT_LOAD;
		if (success) {
			link.removeAttribute(PRELOAD_ATTR);
			link.setAttribute(BUNDLE_ATTR, path);
		} else {
			link.remove();
		}
		pending.resolve(success ? link : undefined);
		if (!success) {
			reportFailureFn?.();
		}
	}
	Reflect.set(link, LAZY_STYLESHEET_SYMBOL, lazy);
	if (preparation) {
		void preparation.settledPromise.then(() => {
			if (readLazyStylesheet(link) !== lazy) {
				return;
			}
			detach();
			const owner = resolvePreparationOwner(preparation);
			updateStylesheet(owner, "apply");
			pending.resolve(
				owner.state.kind === "applied" ? owner.link : undefined,
			);
			releaseStylesheetHold(preparation);
		});
	} else {
		link.addEventListener(DOM_EVENT_LOAD, settle);
		link.addEventListener(DOM_EVENT_ERROR, settle);
	}
	return pending.promise;
}

// A module can retry an interrupted or failed edit while the original
// stylesheet still applies. Transfer its position when the retry succeeds.
export function followImportRetries() {
	const links = indexManagedLinks();
	for (const previous of links.allApplied) {
		const requested = readRequestedStylesheet(previous);
		if (requested === undefined) {
			continue;
		}
		const pending = links.preloaded.get(requested);
		const lazy = pending && readLazyStylesheet(pending);
		const owner = preparations.get(previous);
		if (
			lazy &&
			owner?.state.kind === "applied" &&
			(owner.state.replacement === undefined ||
				owner.state.replacement.kind === "failed")
		) {
			followLazyDevSwap(owner, lazy);
		}
	}
}

/**
 * Loads a dynamic JavaScript module together with its stylesheet bundles
 * through the active `NavigationHost` hook (`globalThis[HOST_HOOKS_SYMBOL]`).
 * Waits for every stylesheet to load or fail before invoking `importModuleFn`,
 * without failing the module import on a stylesheet error.
 */
export function loadStyledModule<Module>(
	moduleUrl: string,
	paths: ReadonlyArray<string>,
	importModuleFn: () => Promise<Module>,
): Promise<Module> {
	let preload: HTMLLinkElement | undefined;
	if (moduleUrl !== "") {
		preload = document.createElement(DOCUMENT_PROTOCOL.elements.link);
		preload.rel = DOCUMENT_PROTOCOL.linkRelations.modulePreload;
		preload.href = moduleUrl;
		document.head.append(preload);
	}

	const cssHandoff = readDevCssHandoff();
	const order = [...new Set(cssHandoff?.resolveFn(paths) ?? paths)];
	const linkIndex = indexManagedLinks();
	const ready: Array<Promise<HTMLLinkElement | undefined>> = [];

	for (const [index, path] of order.entries()) {
		const shared = shareLazyStylesheet(linkIndex, path);
		if (shared !== undefined) {
			ready.push(shared.ready);
			continue;
		}
		const place = findInsertionPoint({ order, index, linkIndex });
		const link = createLazyLink(path);
		const loaded = trackLazyStylesheet({ link, path });
		place.parent.insertBefore(link, place.before);
		linkIndex.preloaded.set(path, link);
		ready.push(loaded);
	}

	cssHandoff?.onImportFn();
	return Promise.allSettled(ready)
		.then(() => importModuleFn())
		.finally(() => {
			preload?.remove();
		});
}
