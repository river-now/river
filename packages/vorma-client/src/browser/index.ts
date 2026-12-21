import * as Effect from "effect/Effect";
/**
 * `@vorma/client/browser` provides the browser DOM `NavigationHost`
 * (`createBrowserHost`) backed by `window`, `document`, `history`,
 * `sessionStorage`, managed `<head>` and stylesheet reconciliation, and
 * runtime hooks under `HOST_HOOKS_SYMBOL` on `globalThis` and `document`.
 * Applications importing this entry must declare `effect` 4.2.1 or later.
 */
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { captureFetchTransport } from "primitives-ts/__internal";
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
	followImportRetries,
	listStylesheetBundles,
	loadStyledModule,
	planStylesheets,
	preloadStylesheets,
	prepareStylesheets,
	readDocumentStylesheets,
	takeBootstrapStylesheets,
	updateDevStylesheets,
} from "../dom/stylesheets.ts";
import { installDocumentTheme } from "../dom/theme.ts";
import {
	checkReturnedToDepartedEntry,
	sameHistoryEntry,
} from "../engine/history.ts";
import type {
	BrowserNavigationHost,
	HostDocumentPlan,
	HostHistoryEntry,
	HostHistoryFailure,
	HostUnsettledTraversal,
	HostResidentImmediatePack,
	HostStylesheetSet,
	NavigationHost,
} from "../engine/host.ts";
import { importDynamicModule } from "../engine/modules.ts";
import { checkScopeClosed } from "../engine/runtime.ts";
import { THEME_ENABLED } from "../engine/theme.ts";
import type { RendererNeutralViewDef } from "../engine/views.ts";
import {
	ASSET_REQUEST_PRIORITY,
	DEV_CSS_HANDOFF_SYMBOL,
	DOCUMENT_PROTOCOL,
	DOM_EVENT_PAGEHIDE,
	DOM_EVENT_PAGESHOW,
	DOM_EVENT_POPSTATE,
	SCROLL_EVENT,
	HOST_HOOKS_SYMBOL,
	LINK_INTERACTION_EVENTS,
	POINTER_TYPES,
	TOUCH_PREFETCH_GRACE_MILLIS,
	THEME_CONFIG_ATTR,
	THEME_SCRIPT_SELECTOR,
} from "../protocol/contract.ts";
import { createRandomId } from "../random-id.ts";
import {
	cancelBrowserTraversal,
	returnToBrowserEntry,
	transitionBrowserHostNavState,
	pendingHistoryReturn,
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

type DevCssCallbacks = {
	readonly handoff: object;
	readonly onFailureFn?: () => void;
	/** Publish accepted bundle identities before a synchronous swap transfers them. */
	readonly onAcceptedFn: () => void;
};

/** Browser hosts publish these hooks on `globalThis`. The development runtime
 * also registers them on `document` so that a loader change preserves live handles. */
export type BrowserHostRuntimeHooks = {
	/** Loads a lazy CSS-bearing view module and coordinates its stylesheet links with Vorma's stylesheet manager. */
	readonly loadStyledModule: typeof loadStyledModule;
	/** Triggers in-place page revalidation from the development live-reload script. */
	readonly onDevRevalidate?: (() => void) | undefined;
	/** Follow retry links created by a dynamic import, including a fallback loader. */
	readonly onDevCssImport?: (() => void) | undefined;
	/** The development script supplies its document handoff and reloads if
	 * the host declines the swap. An uncoordinated edit reloads directly. */
	readonly onDevCssLinks?:
		| ((
				replacements?: ReadonlyArray<readonly [string, string]>,
				callbacks?: DevCssCallbacks,
		  ) => boolean)
		| undefined;
};

// Client scopes can overlap and close in either order. When a newer
// override remains, it must restore the nearest *live* predecessor.
function createBrowserOverride<T>(
	readFn: () => T,
	writeFn: (value: T) => void,
) {
	const owners: Array<{ previous: T; value: T }> = [];
	function install(value: T) {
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
	}
	return {
		install,
		get ownerCount() {
			return owners.length;
		},
	};
}

const missingHooks = Symbol();
const browserHooks = createBrowserOverride<unknown>(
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
		if (
			!applied ||
			(value === missingHooks
				? Reflect.has(globalThis, HOST_HOOKS_SYMBOL)
				: Reflect.get(globalThis, HOST_HOOKS_SYMBOL) !== value)
		) {
			throw new Error("The browser cannot update Vorma's runtime hooks.");
		}
	},
);
const { install: setScrollRestoration } =
	createBrowserOverride<ScrollRestoration>(
		() => history.scrollRestoration,
		(mode) => {
			history.scrollRestoration = mode;
		},
	);

type RuntimeClient = Parameters<
	BrowserNavigationHost<HTMLElement>["attachRuntimeHooks"]
>[0];

// Keep pending swaps active until the last development client detaches.
function createDevRuntime() {
	const clients = new Set<
		Pick<RuntimeClient, "onDevRevalidate" | "planDevCssUpdate">
	>();
	const scope = Scope.makeUnsafe("sequential");
	let requestedReload = false;
	function onDevCssLinks(
		pairs?: ReadonlyArray<readonly [string, string]>,
		callbacks?: DevCssCallbacks,
	): boolean {
		if (!pairs?.some(([previous, next]) => previous !== next)) {
			return true;
		}
		// Only the script owns the URL history. A direct host edit has no
		// coordinator to request a fresh document if the client declines the edit.
		if (
			!callbacks?.handoff ||
			callbacks.handoff !==
				Reflect.get(document, DEV_CSS_HANDOFF_SYMBOL) ||
			typeof callbacks.onAcceptedFn !== "function"
		) {
			if (!requestedReload) {
				requestedReload = true;
				window.location.reload();
			}
			return false;
		}
		const client = clients.values().next().value;
		if (requestedReload || !client || browserHooks.ownerCount !== 1) {
			return false;
		}
		const plan = client.planDevCssUpdate(pairs);
		if (
			plan.kind === "declined" ||
			updateDevStylesheets({
				scope,
				pairs,
				onFailureFn: callbacks.onFailureFn,
				onAcceptedFn: callbacks.onAcceptedFn,
			}) === "reload"
		) {
			return false;
		}
		plan.commitFn();
		return true;
	}
	function onDevRevalidate() {
		for (const client of clients) {
			client.onDevRevalidate();
		}
	}
	return { clients, scope, onDevCssLinks, onDevRevalidate };
}

type DevRegistration = {
	runtime: ReturnType<typeof createDevRuntime> | undefined;
	readonly hooks: BrowserHostRuntimeHooks;
};

const devRegistrations = new WeakMap<Document, DevRegistration>();

function createRuntimeHooks(
	owner: Document,
	scope?: Scope.Scope,
): BrowserHostRuntimeHooks {
	// The loader can change independently of the document's live clients.
	function readRuntime() {
		return scope !== undefined && checkScopeClosed(scope)
			? undefined
			: devRegistrations.get(owner)?.runtime;
	}
	return {
		loadStyledModule,
		get onDevRevalidate() {
			return readRuntime()?.onDevRevalidate;
		},
		get onDevCssLinks() {
			return readRuntime()?.onDevCssLinks;
		},
		get onDevCssImport() {
			return readRuntime() === undefined
				? undefined
				: followImportRetries;
		},
	};
}

function registerRuntimeHooks(scope: Scope.Scope, input: RuntimeClient) {
	const owner = document;
	const release = browserHooks.install(createRuntimeHooks(owner, scope));
	Effect.runSync(Scope.addFinalizer(scope, Effect.sync(release)));
	if (!input.devMode) {
		return undefined;
	}
	const registration = devRegistrations.get(owner) ?? {
		hooks: createRuntimeHooks(owner),
		runtime: undefined,
	};
	const { hooks } = registration;
	const previous = Reflect.get(owner, HOST_HOOKS_SYMBOL);
	if (previous !== hooks) {
		if (
			previous !== undefined ||
			!Reflect.set(owner, HOST_HOOKS_SYMBOL, hooks) ||
			Reflect.get(owner, HOST_HOOKS_SYMBOL) !== hooks
		) {
			release();
			throw new Error(
				"The document cannot register Vorma's development hooks.",
			);
		}
	}
	const runtime = registration.runtime ?? createDevRuntime();
	registration.runtime = runtime;
	devRegistrations.set(owner, registration);
	const client = {
		onDevRevalidate: input.onDevRevalidate,
		planDevCssUpdate: input.planDevCssUpdate,
	};
	runtime.clients.add(client);
	Effect.runSync(
		Scope.addFinalizer(
			scope,
			Effect.suspend(() => {
				runtime.clients.delete(client);
				if (runtime.clients.size > 0) {
					return Effect.void;
				}
				// Retire the scope even if a replacement owns the property or
				// the browser keeps it. A retained getter consults the next runtime.
				registration.runtime = undefined;
				if (
					Reflect.get(owner, HOST_HOOKS_SYMBOL) !== hooks ||
					Reflect.deleteProperty(owner, HOST_HOOKS_SYMBOL)
				) {
					devRegistrations.delete(owner);
				}
				return Scope.close(runtime.scope, Exit.void);
			}),
		),
	);
	return runtime;
}

/** Options accepted by `createBrowserHost`. */
export type BrowserHostOptions = {
	/** Optional explicit mount root element; defaults to `#vorma-root`. */
	readonly rootElement?: HTMLElement;
	/** The host uses the browser's Fetch implementation by default. A custom transport
	 * must honor cache-only requests without using the network. */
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

function* collectReferencedStylesheets(
	bootstrapStylesheets: ReadonlyArray<string> = [],
	packs: ReadonlyArray<HostResidentImmediatePack> = [],
) {
	yield* bootstrapStylesheets;
	for (const pack of packs) {
		for (const route of pack.routes) {
			yield* route.cssBundles ?? [];
			yield* route.errorView?.cssBundles ?? [];
		}
	}
}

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
	HostHistoryFailure
> {
	const read = readBrowserHistoryEntry();
	if (Result.isFailure(read)) {
		return Result.fail(read.failure);
	}
	const entry = read.success;
	if (
		historyEntry.expected !== undefined &&
		!sameHistoryEntry({ expected: historyEntry.expected, observed: entry })
	) {
		return Result.fail({
			cause: new Error("The history entry changed before the write."),
		});
	}
	if (historyEntry.kind === "write") {
		return writeBrowserHistoryEntry({
			href,
			placement: historyEntry.placement,
			userState: historyState,
			entryKey: createRandomId(),
		});
	}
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
 * reads the supplied settings once. The host accesses the DOM only at boot
 * or when the caller uses a DOM operation.
 *
 * `@vorma/client/react` and `@vorma/client/effect-ui` call `createBrowserHost`
 * automatically when `options.host` is omitted. Call this directly when wiring
 * a custom renderer through `@vorma/client/ui-adapter` or when customizing
 * `fetchFn`, `resolveResidentView`, or `residentImmediatePacks` on the web.
 */
export function createBrowserHost(
	options?: BrowserHostOptions,
): BrowserNavigationHost<HTMLElement> {
	const {
		rootElement,
		loadModuleFn,
		resolveResidentView,
		residentImmediatePacks,
	} = options ?? {};
	const fetchFn = captureFetchTransport(options)?.fetchFn;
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
				rootElement ??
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
			const previous = navState;
			const written = writeHistoryEntry(input);
			if (
				Result.isSuccess(written) &&
				navState === previous &&
				(previous.kind === "interrupted-write" ||
					previous.kind === "refused-load")
			) {
				navState = transitionBrowserHostNavState(previous, {
					kind: "clear",
				});
			}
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

		leaveDocument: ({ load, unsettledTraversal }) => {
			const handoff = navState;
			if (handoff.kind === "returning-history") {
				return Result.fail({
					cause: new Error(
						"History has not returned to the mounted entry.",
					),
				});
			}
			const pending =
				unsettledTraversal === undefined
					? undefined
					: pendingHistoryReturn(handoff, unsettledTraversal);
			const prior = pending ?? unsettledTraversal;
			if (
				prior !== undefined &&
				(pending !== undefined || prior.placement !== undefined)
			) {
				const current = readBrowserHistoryEntry();
				if (Result.isFailure(current)) {
					return Result.fail({ cause: current.failure });
				}
				if (
					!sameHistoryEntry({
						expected: prior.arrived,
						observed: current.success,
					})
				) {
					return Result.fail({
						cause: new Error("The pending history entry changed."),
					});
				}
			}
			const result = loadDocument(
				load,
				({ placement, departed, arrived }) => {
					if (navState !== handoff) {
						return { kind: "superseded" };
					}
					// The core requests one rollback for the whole movement.
					// A push changes the distance. Restoring a replacement can
					// change the state revision at the original position.
					if (unsettledTraversal !== undefined) {
						if (
							(pending !== undefined ||
								unsettledTraversal.placement !== undefined) &&
							!sameHistoryEntry({
								expected: (pending ?? unsettledTraversal)
									.arrived,
								observed: departed,
							})
						) {
							return { kind: "superseded" };
						}
						navState = transitionBrowserHostNavState(navState, {
							kind: "interrupt-write",
							traversal: unsettledTraversal,
							arrived,
							placement,
						});
						return { kind: "deferred" };
					}
					if (placement === "replace") {
						return { kind: "settled" };
					}
					return returnToBrowserEntry({
						departed,
						distance: -1,
						getStateFn: () => navState,
						setStateFn: (next) => {
							navState = next;
						},
					});
				},
			);
			// If unloading is blocked, a later link must inherit the whole
			// movement, including a push that discarded the forward branch.
			function combineMovement(
				movement: HostUnsettledTraversal,
			): HostUnsettledTraversal {
				return prior === undefined
					? movement
					: {
							departed: prior.departed,
							arrived: movement.arrived,
							placement:
								prior.placement === "push"
									? "push"
									: movement.placement,
						};
			}
			if (Result.isSuccess(result)) {
				return result.success === undefined
					? result
					: Result.succeed(combineMovement(result.success));
			}
			const { cause, unrestored } = result.failure;
			if (unrestored !== undefined && !("arrived" in unrestored)) {
				return prior?.placement === "push"
					? Result.fail({
							cause,
							unrestored: { ...unrestored, placement: "push" },
						})
					: result;
			}
			const traversal =
				unrestored === undefined
					? undefined
					: combineMovement(unrestored);
			const refused = unsettledTraversal ?? traversal;
			if (refused !== undefined && navState === handoff) {
				navState = transitionBrowserHostNavState(navState, {
					kind: "refuse-load",
					traversal: refused,
				});
			}
			return traversal === undefined
				? result
				: Result.fail({ cause, unrestored: traversal });
		},

		reloadDocument: () => {
			if (navState.kind === "returning-history") {
				return Result.fail(
					new Error("History has not returned to the mounted entry."),
				);
			}
			return Result.try(() => {
				window.location.reload();
			});
		},

		checkReturningHistory: () => navState.kind === "returning-history",

		fetch: (request) => {
			return fetchFn !== undefined
				? fetchFn(request)
				: globalThis.fetch(request);
		},

		loadModule: (url) => {
			return loadModuleFn !== undefined
				? loadModuleFn.call(options, url)
				: importDynamicModule(url);
		},

		...(resolveResidentView === undefined
			? {}
			: { resolveResidentView: resolveResidentView.bind(options) }),
		...(residentImmediatePacks === undefined
			? {}
			: { residentImmediatePacks }),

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
			preloadModules(assets.moduleUrls, ASSET_REQUEST_PRIORITY.low);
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
				loadModuleFn === undefined ? background?.importUrl : undefined;
			preloadModules(
				entry === undefined ? urls : [entry, ...urls],
				background?.priority ?? ASSET_REQUEST_PRIORITY.auto,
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
							.querySelector(THEME_SCRIPT_SELECTOR)
							?.getAttribute(THEME_CONFIG_ATTR);
						return config === undefined || config === null
							? Effect.void
							: installDocumentTheme({ ...input, config });
					},
				}
			: {}),

		attachRuntimeHooks: (input) => {
			return Effect.gen(function* () {
				const scope = yield* Effect.scope;
				if (checkScopeClosed(scope)) {
					return undefined;
				}
				// Keep publication, registration, and bootstrap transfer in one
				// task so that each pending link has exactly one active listener.
				const runtime = registerRuntimeHooks(scope, input);
				if (runtime === undefined) {
					return undefined;
				}
				const handoff = takeBootstrapStylesheets({
					scope: runtime.scope,
					hasLiveHost: runtime.clients.size > 1,
					referencedBundles: collectReferencedStylesheets(
						input.bootstrapStylesheets,
						residentImmediatePacks,
					),
				});
				if (handoff === undefined) {
					return undefined;
				}
				return {
					...handoff,
					stylesheets: wrapBrowserStylesheets(handoff.stylesheets),
				};
			});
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
						navState = transitionBrowserHostNavState(navState, {
							kind: "clear",
						});
						handlers.onTraversal();
					}
					function handleBrowserPageshow(
						event: PageTransitionEvent,
					): void {
						if (event.persisted) {
							navState = transitionBrowserHostNavState(navState, {
								kind: "clear",
							});
							handlers.onTraversal();
						}
					}
					function handleBrowserPagehide(): void {
						handlers.onPageHide();
					}
					const restoreScrollRestoration = setScrollRestoration(
						DOCUMENT_PROTOCOL.manualScrollRestoration,
					);
					window.addEventListener(
						DOM_EVENT_POPSTATE,
						handleBrowserPopstate,
					);
					window.addEventListener(
						DOM_EVENT_PAGESHOW,
						handleBrowserPageshow,
					);
					window.addEventListener(
						DOM_EVENT_PAGEHIDE,
						handleBrowserPagehide,
					);
					return {
						handleBrowserPopstate,
						handleBrowserPageshow,
						handleBrowserPagehide,
						restoreScrollRestoration,
					};
				}),
				({
					handleBrowserPopstate,
					handleBrowserPageshow,
					handleBrowserPagehide,
					restoreScrollRestoration,
				}) => {
					return Effect.sync(() => {
						window.removeEventListener(
							DOM_EVENT_POPSTATE,
							handleBrowserPopstate,
						);
						window.removeEventListener(
							DOM_EVENT_PAGESHOW,
							handleBrowserPageshow,
						);
						window.removeEventListener(
							DOM_EVENT_PAGEHIDE,
							handleBrowserPagehide,
						);
						restoreScrollRestoration();
						stopScrollRestoration();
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
						if (
							visibilityState ===
							DOCUMENT_PROTOCOL.visibility.visible
						) {
							handlers.onFocusRevalidate();
						}
					},
					onErrorFn: handlers.onError,
				}),
			]).pipe(Effect.asVoid);
		},

		attachTouchCancelGuard: (onCancelFn) => {
			const events = LINK_INTERACTION_EVENTS;
			const guard = new AbortController();
			const options = {
				passive: true,
				capture: true,
				signal: guard.signal,
			};
			type Gesture =
				| { readonly kind: "contact" }
				| { readonly kind: "awaiting-click"; readonly task: number };
			let gesture: Gesture = { kind: "contact" };

			// Browsers can dispatch a tap's click in a later task. A drag
			// or a prevented touch can end without a click or a cancel event.
			// Expiry releases only the prefetch. It never activates a link.
			function finishContact(): void {
				if (gesture.kind === "contact") {
					gesture = {
						kind: "awaiting-click",
						task: window.setTimeout(
							onCancelFn,
							TOUCH_PREFETCH_GRACE_MILLIS,
						),
					};
				}
			}
			function startContact(): void {
				if (gesture.kind === "awaiting-click") {
					onCancelFn();
				}
			}
			window.addEventListener(SCROLL_EVENT, onCancelFn, options);
			window.addEventListener(DOM_EVENT_PAGEHIDE, onCancelFn, options);
			window.addEventListener(events.touchCancel, onCancelFn, options);
			window.addEventListener(events.touchEnd, finishContact, options);
			window.addEventListener(events.touchStart, startContact, options);
			window.addEventListener(
				events.pointerDown,
				(event) => {
					if (event.pointerType === POINTER_TYPES.touch) {
						startContact();
					}
				},
				options,
			);
			window.addEventListener(
				events.pointerUp,
				(event) => {
					if (event.pointerType === POINTER_TYPES.touch) {
						finishContact();
					}
				},
				options,
			);
			window.addEventListener(
				events.pointerCancel,
				(event) => {
					if (
						event.pointerType !== POINTER_TYPES.mouse &&
						event.pointerType !== POINTER_TYPES.pen
					) {
						onCancelFn();
					}
				},
				options,
			);
			return () => {
				guard.abort();
				if (gesture.kind === "awaiting-click") {
					window.clearTimeout(gesture.task);
				}
			};
		},
	};
}
