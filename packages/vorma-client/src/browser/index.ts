/**
 * `@vorma/client/browser` provides the browser DOM `NavigationHost`
 * (`createBrowserHost`) backed by `window`, `document`, `history`,
 * `sessionStorage`, managed `<head>` and stylesheet reconciliation, and
 * `globalThis[Symbol.for("@vorma/client/hostHooks")]` runtime hooks.
 * Applications importing this entry must declare `effect` 4.2.1 or later.
 */

import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import { onWindowFocus } from "primitives-ts/browser/focus";
import { onDocumentVisibilityChange } from "primitives-ts/browser/visibility";
import {
	applyDocumentAttrsPlan,
	planDocumentAttrs,
} from "../dom/document-attrs.ts";
import { moveFocusAfterScroll } from "../dom/focus.ts";
import { applyHeadPlan, planHead, readDocumentHead } from "../dom/head.ts";
import {
	loadDocument,
	traverseHistory,
	readBrowserHistoryEntry,
	recallScroll,
	rememberScroll,
	writeBrowserHistoryEntry,
} from "../dom/history.ts";
import { preloadModules } from "../dom/module-preload.ts";
import { startScrollRestoration } from "../dom/scroll-restoration.ts";
import type { ScrollRestorationState } from "../dom/scroll-restoration.ts";
import { applyScroll, readScrollPosition } from "../dom/scroll.ts";
import type { PageStylesheets } from "../dom/stylesheets.ts";
import {
	applyStylesheetsPlan,
	listStylesheetBundles,
	loadStyledModule,
	planStylesheets,
	preloadStylesheets,
	prepareStylesheets,
	readDocumentStylesheets,
	replaceDevStylesheet,
} from "../dom/stylesheets.ts";
import { installDocumentTheme } from "../dom/theme.ts";
import type {
	HostDocumentPlan,
	HostHistoryEntry,
	HostResidentImmediatePack,
	HostStylesheetSet,
	NavigationHost,
} from "../engine/host.ts";
import { importDynamicModule } from "../engine/modules.ts";
import { THEME_ENABLED } from "../engine/theme.ts";
import type { RendererNeutralViewDef } from "../engine/views.ts";
import {
	DOCUMENT_PROTOCOL,
	HOST_HOOKS_SYMBOL,
	THEME_CONFIG_ATTR,
} from "../protocol/contract.ts";
import { createRandomId } from "../random-id.ts";
import {
	cancelBrowserTraversal,
	checkReturnedToDepartedEntry,
	transitionBrowserHostNavState,
} from "./history-return.ts";
import type {
	BrowserHostNavEvent,
	BrowserHostNavState,
} from "./history-return.ts";

export {
	transitionBrowserHostNavState,
	type BrowserHostNavEvent,
	type BrowserHostNavState,
};

/** Global hooks registered by an active browser `NavigationHost` under `HOST_HOOKS_SYMBOL`. */
export type BrowserHostRuntimeHooks = {
	/** Loads a lazy CSS-bearing view module and coordinates its stylesheet links with Vorma's stylesheet manager. */
	readonly loadStyledModule: typeof loadStyledModule;
	/** Triggers in-place page revalidation from the development live-reload script. */
	readonly onDevRevalidate?: () => void;
	/** Retains layout styles when the development script replaces a loaded link. */
	readonly onDevStylesheetReplaced?: typeof replaceDevStylesheet;
	/** Retires stale cached page outputs after the development script swaps plain CSS links. */
	readonly onDevCssLinks?: (
		replacements?: ReadonlyArray<readonly [string, string]>,
	) => void;
};

// Client scopes can overlap and close in either order. When a newer
// override remains, it must restore the nearest *live* predecessor.
function browserOverride<T>(readFn: () => T, writeFn: (value: T) => void) {
	const owners: Array<{ previous: T; value: T }> = [];
	return (value: T) => {
		const owner = { previous: readFn(), value };
		writeFn(value);
		owners.push(owner);
		return () => {
			const position = owners.indexOf(owner);
			if (position === -1) {
				return;
			}
			owners.splice(position, 1);
			const next = owners[position];
			if (next !== undefined) {
				if (next.previous === owner.value) {
					next.previous = owner.previous;
				}
			} else if (readFn() === owner.value) {
				writeFn(owner.previous);
			}
		};
	};
}

const missingHooks = Symbol();
const installHooks = browserOverride<unknown>(
	() => {
		return Reflect.has(globalThis, HOST_HOOKS_SYMBOL)
			? Reflect.get(globalThis, HOST_HOOKS_SYMBOL)
			: missingHooks;
	},
	(value) => {
		const applied =
			value === missingHooks
				? Reflect.deleteProperty(globalThis, HOST_HOOKS_SYMBOL)
				: Reflect.set(globalThis, HOST_HOOKS_SYMBOL, value);
		if (!applied) {
			throw new Error("The browser cannot update Vorma's runtime hooks.");
		}
	},
);
const setScrollRestoration = browserOverride<ScrollRestoration>(
	() => history.scrollRestoration,
	(mode) => {
		history.scrollRestoration = mode;
	},
);

/** Options accepted by `createBrowserHost`. */
export type BrowserHostOptions = {
	/** Optional explicit mount root element; defaults to `#vorma-root`. */
	readonly rootElement?: HTMLElement;
	/** Optional custom HTTP fetch function; defaults to `globalThis.fetch`. */
	readonly fetchFn?: (request: Request) => Promise<Response>;
	/** Optional custom dynamic module loader; defaults to native `import(url)`. */
	readonly loadModuleFn?: (url: string) => Promise<unknown>;
	/**
	 * Optional resident view resolver consulted before dynamic `import(url)`.
	 * Useful in bundled desktop, mobile, or WebView builds where view modules
	 * are already compiled into the client bundle.
	 */
	readonly resolveResidentView?: (input: {
		readonly pattern: string;
		readonly url: string | null;
	}) => RendererNeutralViewDef | undefined;
	/**
	 * Optional host-supplied resident immediate packs for bundled local routes
	 * (for example in installed Electron or mobile WebView clients). The
	 * client can resolve routes locally according to each route's policy
	 * once the pack's stylesheets are ready.
	 */
	readonly residentImmediatePacks?: ReadonlyArray<HostResidentImmediatePack>;
};

const ELEMENT_IDS = DOCUMENT_PROTOCOL.elementIds;

const browserStylesheetsByHandle = new WeakMap<
	HostStylesheetSet[number],
	PageStylesheets[number]
>();

function wrapBrowserStylesheets(
	stylesheets: PageStylesheets,
): HostStylesheetSet {
	return listStylesheetBundles(stylesheets).map((bundle, index) => {
		const handle = { bundle };
		browserStylesheetsByHandle.set(handle, stylesheets[index]!);
		return handle;
	});
}

/** Writes, adopts, boots, or keeps the browser history entry for a commit. */
function writeHistoryEntry({
	href,
	historyState,
	historyEntry,
}: Parameters<NavigationHost["writeHistoryEntry"]>[0]): Result.Result<
	HostHistoryEntry,
	unknown
> {
	if (historyEntry.kind === "keep") {
		return Result.succeed(historyEntry.entry);
	}
	if (historyEntry.kind === "write") {
		return writeBrowserHistoryEntry({
			href,
			placement: historyEntry.placement,
			userState: historyState,
			entryKey: createRandomId(),
		});
	}
	const read = readBrowserHistoryEntry();
	if (Result.isFailure(read)) {
		return Result.fail(read.failure);
	}
	const entry = read.success;
	if (historyEntry.kind === "boot") {
		return writeBrowserHistoryEntry({
			href: entry.href,
			placement: "replace-in-new-epoch",
			userState: entry.userState,
			entryKey: entry.entryKey ?? createRandomId(),
		});
	}
	return entry.entryKey === undefined
		? writeBrowserHistoryEntry({
				href: entry.href,
				placement: "replace",
				userState: entry.userState,
				entryKey: createRandomId(),
			})
		: Result.succeed<HostHistoryEntry>(entry);
}

/**
 * Creates a lazy browser `NavigationHost<HTMLElement>`. Calling this function
 * touches no DOM globals until a client boots against it.
 *
 * `@vorma/client/react` and `@vorma/client/effect-ui` call `createBrowserHost`
 * automatically when `options.host` is omitted. Call this directly when wiring
 * a custom renderer through `@vorma/client/ui-adapter` or when customizing
 * `fetchFn`, `resolveResidentView`, or `residentImmediatePacks` on the web.
 */
export function createBrowserHost(
	options?: BrowserHostOptions,
): NavigationHost<HTMLElement> {
	let navState: BrowserHostNavState = { kind: "idle" };
	let scrollRestoration: ScrollRestorationState = { kind: "idle" };
	function stopScrollRestoration(): void {
		if (scrollRestoration.kind === "pending") {
			scrollRestoration.stopFn();
		}
	}

	return {
		resolveMountTarget: (override) => {
			const element =
				override ??
				options?.rootElement ??
				document.getElementById(ELEMENT_IDS.root);
			if (element === null) {
				return Result.fail({
					msg: "The document has no root element.",
					cause: new Error(
						`The document has no element with the id ${ELEMENT_IDS.root}.`,
					),
				});
			}
			return Result.succeed(element);
		},

		readBootstrapData: () => {
			const dataElement = document.getElementById(ELEMENT_IDS.data);
			if (dataElement === null) {
				return {
					kind: "missing",
					msg: "The document has no bootstrap data.",
					cause: new Error(
						`The document has no element with the id ${ELEMENT_IDS.data}.`,
					),
				};
			}
			return {
				kind: "raw-json",
				text: dataElement.textContent ?? "",
				disposeFn: () => {
					dataElement.remove();
				},
			};
		},

		getCurrentHref: () => window.location.href,

		readHistoryEntry: () => readBrowserHistoryEntry(),

		writeHistoryEntry: (input) => {
			const written = writeHistoryEntry(input);
			// A pending restoration belongs to the entry that it restores.
			if (
				Result.isSuccess(written) &&
				scrollRestoration.kind === "pending" &&
				written.success.entryKey !== scrollRestoration.entryKey
			) {
				stopScrollRestoration();
			}
			return written;
		},

		traverseHistory: (delta) => traverseHistory(delta),

		cancelTraversal: (traversal) => {
			return cancelBrowserTraversal({
				traversal,
				getStateFn: () => navState,
				setStateFn: (next) => {
					navState = next;
				},
			});
		},

		leaveDocument: ({ load, pendingNav, unsettledTraversal }) => {
			const previousNavState = navState;
			if (pendingNav !== undefined && unsettledTraversal !== undefined) {
				navState = transitionBrowserHostNavState(navState, {
					kind: "leave-document",
					nav: pendingNav,
					unsettledTraversal,
				});
			}
			const left = loadDocument(load);
			if (Result.isFailure(left)) {
				navState = previousNavState;
			}
			return left;
		},

		reloadDocument: () => {
			return Result.try(() => {
				window.location.reload();
			});
		},

		clearPendingHostState: () => {
			navState = transitionBrowserHostNavState(navState, {
				kind: "clear",
			});
		},

		checkReturningHistory: () => navState.kind === "returning-history",

		getLeavingNav: () =>
			navState.kind === "leaving-document" ? navState.nav : undefined,

		getLeavingTraversal: () => {
			return navState.kind === "leaving-document"
				? navState.unsettledTraversal
				: undefined;
		},

		fetch: (request) => {
			return options?.fetchFn !== undefined
				? options.fetchFn(request)
				: globalThis.fetch(request);
		},

		loadModule: (url) => {
			return options?.loadModuleFn !== undefined
				? options.loadModuleFn(url)
				: importDynamicModule(url);
		},

		...(options?.resolveResidentView === undefined
			? {}
			: { resolveResidentView: options.resolveResidentView }),
		...(options?.residentImmediatePacks === undefined
			? {}
			: { residentImmediatePacks: options.residentImmediatePacks }),

		readInitialHead: () => readDocumentHead(),

		readInitialStylesheets: () => {
			return wrapBrowserStylesheets(readDocumentStylesheets());
		},

		prepareStylesheets: (bundles, priority) => {
			return Effect.map(
				prepareStylesheets(bundles, priority),
				(prepared) => {
					return {
						stylesheets: wrapBrowserStylesheets(
							prepared.stylesheets,
						),
						ready: prepared.ready,
					};
				},
			);
		},

		preloadAssets: (assets) => {
			preloadModules(assets.moduleUrls, "low");
			preloadStylesheets(assets.cssBundles);
		},
		// A new task after the frame lets page effects and animation frame
		// callbacks start requests before the pack can fill the connection pool.
		yieldToPage: Effect.callback<void>((resume) => {
			let cancel: () => void;
			const frame = window.requestAnimationFrame(() => {
				const task = window.setTimeout(() => resume(Effect.void), 0);
				cancel = () => window.clearTimeout(task);
			});
			cancel = () => window.cancelAnimationFrame(frame);
			return Effect.sync(() => cancel());
		}),
		preloadModules: (urls, background) => {
			const entry =
				options?.loadModuleFn === undefined
					? background?.importUrl
					: undefined;
			preloadModules(
				entry === undefined ? urls : [entry, ...urls],
				background?.priority ?? "auto",
			);
		},

		planDocumentUpdate: ({
			head,
			previousDocumentAttrs,
			nextDocumentAttrs,
			stylesheets,
			stylesheetsOnly,
		}) => {
			const concreteStylesheets: Array<PageStylesheets[number]> = [];
			for (const handle of stylesheets) {
				const sheet = browserStylesheetsByHandle.get(handle);
				if (sheet === undefined) {
					return Result.fail(
						new Error(
							`Unknown stylesheet handle for ${handle.bundle}.`,
						),
					);
				}
				concreteStylesheets.push(sheet);
			}
			const stylesheetsPlan = planStylesheets(concreteStylesheets);
			if (Result.isFailure(stylesheetsPlan)) {
				return Result.fail(
					new Error(
						`The document has no prepared stylesheet for ${stylesheetsPlan.failure.bundles.map((bundle) => JSON.stringify(bundle)).join(", ")}.`,
						{ cause: stylesheetsPlan.failure },
					),
				);
			}
			if (stylesheetsOnly) {
				return Result.succeed({
					applyFn: () =>
						applyStylesheetsPlan(stylesheetsPlan.success),
				});
			}
			const headPlan = planHead(head);
			if (Result.isFailure(headPlan)) {
				return Result.fail(headPlan.failure);
			}
			const attrsPlan = planDocumentAttrs({
				previous: previousDocumentAttrs,
				next: nextDocumentAttrs,
			});
			if (Result.isFailure(attrsPlan)) {
				return Result.fail(attrsPlan.failure);
			}
			const plan: HostDocumentPlan = {
				applyFn: () => {
					const appliedHead = applyHeadPlan(headPlan.success);
					if (Result.isFailure(appliedHead)) {
						return Result.fail(appliedHead.failure);
					}
					const appliedAttrs = applyDocumentAttrsPlan(
						attrsPlan.success,
					);
					if (Result.isFailure(appliedAttrs)) {
						return Result.fail(appliedAttrs.failure);
					}
					// Apply parsed stylesheets synchronously in the same task as DOM updates.
					return applyStylesheetsPlan(stylesheetsPlan.success);
				},
			};
			return Result.succeed(plan);
		},

		applyDocumentUpdate: (plan) => plan.applyFn(),

		readScrollPosition: () => readScrollPosition(),

		rememberScroll: (key, position) => {
			rememberScroll(key, position);
		},

		recallScroll: (key) => recallScroll(key),

		applyScrollAndFocus: ({ target, moveFocus }) => {
			stopScrollRestoration();
			const applied = applyScroll(target);
			if (Result.isFailure(applied)) {
				return Result.fail(applied.failure);
			}
			if (!("hash" in target)) {
				const entry = readBrowserHistoryEntry();
				const restoration = startScrollRestoration({
					target,
					entryKey: Result.isSuccess(entry)
						? entry.success.entryKey
						: undefined,
					onStopFn: () => {
						if (scrollRestoration === restoration) {
							scrollRestoration = { kind: "idle" };
						}
					},
				});
				scrollRestoration = restoration;
			}
			if (moveFocus) {
				const focused = moveFocusAfterScroll(applied.success);
				if (Result.isFailure(focused)) {
					return Result.fail(focused.failure);
				}
			}
			return Result.succeed(undefined);
		},

		...(THEME_ENABLED
			? {
					installTheme: (input) => {
						const config = document.head
							.querySelector(`script[${THEME_CONFIG_ATTR}]`)
							?.getAttribute(THEME_CONFIG_ATTR);
						return config === undefined || config === null
							? Effect.void
							: installDocumentTheme({ ...input, config });
					},
				}
			: {}),

		attachRuntimeHooks: ({ devMode, onDevRevalidate, onDevCssLinks }) => {
			return Effect.acquireRelease(
				Effect.sync(() => {
					const hooks: BrowserHostRuntimeHooks = {
						loadStyledModule,
						...(devMode
							? {
									onDevRevalidate,
									onDevCssLinks,
									onDevStylesheetReplaced:
										replaceDevStylesheet,
								}
							: {}),
					};
					return installHooks(hooks);
				}),
				(release) => Effect.sync(release),
			).pipe(Effect.asVoid);
		},

		attachListeners: ({ handlers, enableFocusRevalidation }) => {
			const coreListeners = Effect.acquireRelease(
				Effect.sync(() => {
					function handleBrowserPopstate(): void {
						if (navState.kind === "returning-history") {
							const returning = navState;
							navState = transitionBrowserHostNavState(navState, {
								kind: "clear",
							});
							const position = readBrowserHistoryEntry();
							if (
								Result.isSuccess(position) &&
								checkReturnedToDepartedEntry({
									departed: returning.departed,
									arrived: position.success,
								})
							) {
								if (returning.phase === "awaiting-popstate") {
									handlers.onTraversalReturnSettled();
								}
								return;
							}
						}
						handlers.onTraversal();
					}
					function handleBrowserPageshow(
						event: PageTransitionEvent,
					): void {
						if (event.persisted) {
							handlers.onPageShowPersisted({
								currentHref: window.location.href,
							});
						}
					}
					function handleBrowserPagehide(): void {
						handlers.onPageHide();
					}
					function handleTouchStart(): void {
						handlers.onPointerModalityChange("touch");
					}
					function handlePointerInput(event: PointerEvent): void {
						if (event.pointerType === "touch") {
							handlers.onPointerModalityChange("touch");
						} else if (
							event.pointerType === "mouse" ||
							event.pointerType === "pen"
						) {
							handlers.onPointerModalityChange("other");
						}
					}
					const restoreScrollRestoration =
						setScrollRestoration("manual");
					window.addEventListener("popstate", handleBrowserPopstate);
					window.addEventListener("pageshow", handleBrowserPageshow);
					window.addEventListener("pagehide", handleBrowserPagehide);
					window.addEventListener("touchstart", handleTouchStart, {
						passive: true,
					});
					window.addEventListener("pointerdown", handlePointerInput);
					window.addEventListener("pointermove", handlePointerInput);
					return {
						handleBrowserPopstate,
						handleBrowserPageshow,
						handleBrowserPagehide,
						handleTouchStart,
						handlePointerInput,
						restoreScrollRestoration,
					};
				}),
				({
					handleBrowserPopstate,
					handleBrowserPageshow,
					handleBrowserPagehide,
					handleTouchStart,
					handlePointerInput,
					restoreScrollRestoration,
				}) => {
					return Effect.sync(() => {
						window.removeEventListener(
							"popstate",
							handleBrowserPopstate,
						);
						window.removeEventListener(
							"pageshow",
							handleBrowserPageshow,
						);
						window.removeEventListener(
							"pagehide",
							handleBrowserPagehide,
						);
						window.removeEventListener(
							"touchstart",
							handleTouchStart,
						);
						window.removeEventListener(
							"pointerdown",
							handlePointerInput,
						);
						window.removeEventListener(
							"pointermove",
							handlePointerInput,
						);
						restoreScrollRestoration();
						stopScrollRestoration();
						handlers.onPointerModalityChange("other");
						navState = { kind: "idle" };
					});
				},
			).pipe(Effect.asVoid);

			if (!enableFocusRevalidation) {
				return coreListeners;
			}
			return Effect.all([
				coreListeners,
				onWindowFocus({
					window,
					onFocusFn: handlers.onFocusRevalidate,
					onErrorFn: handlers.onError,
				}),
				onDocumentVisibilityChange({
					document,
					onVisibilityChangeFn: (visibilityState) => {
						if (visibilityState === "visible") {
							handlers.onFocusRevalidate();
						}
					},
					onErrorFn: handlers.onError,
				}),
			]).pipe(Effect.asVoid);
		},

		attachTouchCancelGuard: (onCancelFn) => {
			window.addEventListener("scroll", onCancelFn, {
				passive: true,
				capture: true,
			});
			window.addEventListener("pointercancel", onCancelFn, {
				passive: true,
			});
			window.addEventListener("touchcancel", onCancelFn, {
				passive: true,
			});
			return () => {
				window.removeEventListener("scroll", onCancelFn, {
					capture: true,
				});
				window.removeEventListener("pointercancel", onCancelFn);
				window.removeEventListener("touchcancel", onCancelFn);
			};
		},
	};
}
