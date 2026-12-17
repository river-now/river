import * as Effect from "effect/Effect";
import type * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import type {
	AssetRequestPriority,
	ASSET_REQUEST_PRIORITY,
} from "../protocol/contract.ts";
import type {
	AssetPreloadPayload,
	BootstrapPayload,
	DocumentAttrs,
	HeadItem,
	ImmediatePackRoute,
} from "../protocol/wire.ts";
import type { ActiveTheme, ThemeStorageError } from "./theme.ts";
import type { PendingNav } from "./types.ts";
import type { RendererNeutralViewDef } from "./views.ts";

/*
Platform-neutral host contract for `@vorma/client`. Core navigation, caching,
preparation, revalidation, and commit code depends exclusively on this boundary
and never touches browser DOM globals directly.
*/

/** History.go converts its delta to a signed Web IDL long, wrapping overflow. */
export function checkHistoryDelta(delta: number): boolean {
	return Number.isInteger(delta) && delta >= -(2 ** 31) && delta < 2 ** 31;
}

/** Where a history entry sits among entries written by Vorma in one epoch. */
export type HostHistoryPosition = {
	/** Identifier of the history epoch written by the host. */
	readonly epoch: string;
	/** Zero-based position index within `epoch`. */
	readonly index: number;
};

/** Platform-neutral snapshot of one history entry. */
export type HostHistoryEntry = {
	/** Absolute URL string of the history entry. */
	readonly href: string;
	/** Application history state associated with the entry. */
	readonly userState: unknown;
	/** Stable host history entry key, or `undefined` when not yet assigned. */
	readonly entryKey: string | undefined;
	/** Position within the host's history epoch, or `undefined` when untracked. */
	readonly position: HostHistoryPosition | undefined;
	/** Monotonic platform history index when available (for example, the browser Navigation API index). */
	readonly navigationIndex: number | undefined;
};

/** How a commit writes or adopts a history entry on the host. */
export type HostHistoryWrite =
	/** Adds a new entry or replaces the current entry. */
	| {
			readonly kind: "write";
			/** Whether to push a new entry or replace the current entry. */
			readonly placement: "push" | "replace";
	  }
	/** Adopts the current host entry and initializes Vorma fields when absent. */
	| { readonly kind: "adopt" }
	/** Adopts the initial boot entry, keeping its key and starting a fresh position epoch. */
	| { readonly kind: "boot" }
	/** Keeps an already-known entry without modifying host history. */
	| {
			readonly kind: "keep";
			/** Previously read host history entry preserved verbatim. */
			readonly entry: HostHistoryEntry;
	  };

/** Viewport scroll offset in logical pixels. */
export type HostScrollPosition = {
	/** Horizontal scroll offset in logical pixels. */
	readonly x: number;
	/** Vertical scroll offset in logical pixels. */
	readonly y: number;
};

/** Target scroll requested by a committed frame. */
export type HostScrollTarget =
	| HostScrollPosition
	| {
			/** Fragment identifier (including leading `#`) to scroll into view. */
			readonly hash: string;
			/** Scrolls to the top of the viewport when no matching element exists. */
			readonly scrollToTopIfMissing?: boolean;
	  };

/** Full document load request handed off to the host outside SPA navigation. */
export type HostDocumentLoad =
	/** Pushes a full document navigation to `href`. */
	| {
			readonly kind: "push";
			/** Target URL for the full document load. */
			readonly href: string;
	  }
	/** Replaces the current document with `href`. */
	| {
			readonly kind: "replace";
			/** Target URL replacing the current document. */
			readonly href: string;
	  }
	/** Reloads the current document URL. */
	| { readonly kind: "reload" };

/** Initial bootstrap data supplied by the host at client boot. */
export type HostBootstrapData =
	/** Already-validated bootstrap payload object. */
	| {
			readonly kind: "parsed";
			/** Validated Vorma bootstrap payload. */
			readonly payload: BootstrapPayload;
			/** Optional cleanup run after boot commits. */
			readonly disposeFn?: () => void;
	  }
	/** Raw JSON bootstrap text parsed and validated during boot. */
	| {
			readonly kind: "raw-json";
			/** Serialized JSON bootstrap payload text. */
			readonly text: string;
			/** Optional cleanup run after boot commits (for example, removing `#vorma-data-json`). */
			readonly disposeFn?: () => void;
	  }
	/** Missing bootstrap payload failure details. */
	| {
			readonly kind: "missing";
			/** Human-readable error message explaining the missing bootstrap payload. */
			readonly msg: string;
			/** Underlying cause describing why bootstrap data could not be read. */
			readonly cause: unknown;
	  };

/** Hosts return one opaque handle per URL. A commit can combine handles from
 * the mounted layouts and a resident pack in the destination's cascade order. */
export type HostStylesheetSet = ReadonlyArray<{ readonly bundle: string }>;

/** A page without managed view styles. */
export const EMPTY_HOST_STYLESHEETS: HostStylesheetSet = [];

/** Pre-validated document update ready to apply atomically after history is written. */
export type HostDocumentPlan = {
	/** Applies the pre-validated head, attribute, and stylesheet mutations on the host. */
	readonly applyFn: () => Result.Result<void, unknown>;
};

/** Pointer input modality tracked per client for link prefetch heuristics. */
export type HostPointerModality = "touch" | "other";

/** Departed and arrived entries of a host traversal that has not yet settled. */
export type HostUnsettledTraversal = {
	/** History entry that the committed page occupied before traversal. */
	readonly departed: HostHistoryEntry;
	/** History entry that the host moved to during traversal. */
	readonly arrived: HostHistoryEntry;
};

/** Outcome of rolling back or replacing history after a cancelled traversal. */
export type CancelTraversalResult =
	/** History returned immediately to the departed entry. */
	| { readonly kind: "settled" }
	/** History rollback is in progress asynchronously (for example, awaiting browser `popstate`). */
	| { readonly kind: "returning" }
	/** History could not step back cleanly, so the host replaced the current entry in a new epoch. */
	| {
			readonly kind: "replaced";
			/** Replacement history entry written in a fresh epoch. */
			readonly entry: HostHistoryEntry;
	  }
	/** The host refused the rollback or replacement. */
	| {
			readonly kind: "failed";
			/** Underlying error returned when rolling back or replacing host history failed. */
			readonly cause: unknown;
	  };

/** Callbacks delivered by a `NavigationHost` to the running core engine. */
export type HostEventHandlers = {
	/** Fired when the host completes a history traversal (such as browser `popstate`). */
	readonly onTraversal: () => void;
	/** Fired when an asynchronous cancelled-traversal rollback returns to the departed entry. */
	readonly onTraversalReturnSettled: () => void;
	/** Fired when a document is restored from a host back-forward cache. */
	readonly onPageShowPersisted: (input: {
		readonly currentHref: string;
	}) => void;
	/** Fired when the page hides so the engine can persist current scroll position. */
	readonly onPageHide: () => void;
	/** Fired when host focus or visibility signals request stale-page revalidation. */
	readonly onFocusRevalidate: () => void;
	/** Fired when pointer modality changes between touch and non-touch input. */
	readonly onPointerModalityChange: (modality: HostPointerModality) => void;
	/** Fired when an internal host listener fails. */
	readonly onError: (cause: unknown) => void;
};

/**
 * Bundled immediate transition pack supplied directly by a native, desktop, or
 * in-memory `NavigationHost`.
 *
 * Installed clients (such as Electron, Expo, or GPUI hosts) can supply resident
 * packs through `NavigationHost.residentImmediatePacks` to avoid downloading a
 * browser bundle before the first visit. Supply the compiler's route guards, search
 * policy and middleware checks for the selected members.
 */
export type HostResidentImmediatePack = {
	/** Unique pack identifier. */
	readonly id: string;
	/** Shell layout route pattern enclosing this pack's routes. */
	readonly shellPattern: string;
	/** Immediate routes served by this resident pack. */
	readonly routes: ReadonlyArray<ImmediatePackRoute>;
	/** Pattern-keyed resident view definitions bundled with the host. */
	readonly views: Readonly<Record<string, RendererNeutralViewDef>>;
};

/**
 * Platform boundary implemented by browser (`@vorma/client/browser`),
 * in-memory test (`@vorma/client/testing`), and custom native or desktop hosts
 * (such as Expo, Electron, or GPUI).
 *
 * The core `@vorma/client` engine never touches browser DOM globals directly;
 * all history, HTTP transport, module loading, `<head>`/stylesheet updates,
 * scroll/focus management, and lifecycle signals flow through this contract.
 */
export type NavigationHost<MountTarget = unknown> =
	NavigationServices<MountTarget> &
		(
			| BrowserDelivery
			| {
					/** All rendering code is local. Server assets and document metadata are never applied. */
					readonly moduleDelivery: "bundled";
					/** Resolve an independent error component locally by its disclosed route pattern. */
					readonly resolveResidentErrorView?: (
						pattern: string,
					) => unknown;
			  }
		);

type NavigationServices<MountTarget> = {
	/** Resolves the mount target used by `UiAdapter.mountRoot`. */
	readonly resolveMountTarget: (
		override?: MountTarget,
	) => Result.Result<
		MountTarget,
		{ readonly msg: string; readonly cause: unknown }
	>;
	/** Reads initial bootstrap payload data for client boot. */
	readonly readBootstrapData: () => HostBootstrapData;

	/** Returns the host's current absolute URL string. */
	readonly getCurrentHref: () => string;
	/** Reads the current history entry metadata from the host. */
	readonly readHistoryEntry: () => Result.Result<HostHistoryEntry, unknown>;
	/** Writes, adopts, boots, or keeps a history entry for a commit. */
	readonly writeHistoryEntry: (input: {
		readonly href: string;
		readonly historyState: unknown;
		readonly historyEntry: HostHistoryWrite;
	}) => Result.Result<HostHistoryEntry, unknown>;
	/** Moves history by a nonzero integer delta. */
	readonly traverseHistory: (delta: number) => Result.Result<void, unknown>;
	/** Restores host history after a traversal is cancelled or a superseding navigation fails. */
	readonly cancelTraversal: (
		traversal: HostUnsettledTraversal,
	) => CancelTraversalResult;
	/** Hands navigation off to a full document load (cross-origin, build skew, or non-Vorma response). */
	readonly leaveDocument: (input: {
		readonly load: HostDocumentLoad;
		readonly pendingNav?: PendingNav | undefined;
		readonly unsettledTraversal?: HostUnsettledTraversal | undefined;
	}) => Result.Result<void, unknown>;
	/** Reloads the current document after an unrecoverable client commit or traversal failure. */
	readonly reloadDocument: () => Result.Result<void, unknown>;
	/** Clears any host-tracked rollback or document-leaving transition state. */
	readonly clearPendingHostState: () => void;
	/** Reports whether the host is awaiting an asynchronous traversal rollback. */
	readonly checkReturningHistory: () => boolean;
	/** Returns the pending document-leave navigation slice when leaving from an unsettled traversal. */
	readonly getLeavingNav: () => PendingNav | undefined;
	/** Returns the unsettled traversal preserved across a pending document leave, if any. */
	readonly getLeavingTraversal: () => HostUnsettledTraversal | undefined;

	/** Executes an HTTP request on behalf of Vorma page and endpoint transport. */
	readonly fetch: (request: Request) => Promise<Response>;
	/** Optional resident/bundled view lookup consulted before dynamic module loading. */
	readonly resolveResidentView?: (input: {
		readonly pattern: string;
		readonly url: string | null;
	}) => RendererNeutralViewDef | undefined;
	/** Optional host-supplied resident immediate packs for bundled native, desktop, or in-memory clients. */
	readonly residentImmediatePacks?: ReadonlyArray<HostResidentImmediatePack>;

	/** Reads the current viewport scroll position. */
	readonly readScrollPosition: () => HostScrollPosition;
	/** Saves the scroll position associated with a history entry key. */
	readonly rememberScroll: (
		key: string,
		position: HostScrollPosition,
	) => void;
	/** Recalls the saved scroll position for a history entry key, if any. */
	readonly recallScroll: (key: string) => HostScrollPosition | undefined;
	/** Applies post-commit scroll and optional accessible focus reset for a committed frame. */
	readonly applyScrollAndFocus: (input: {
		readonly target: HostScrollTarget;
		readonly moveFocus: boolean;
	}) => Result.Result<void, unknown>;
	/** Installs document theme listeners when the server enabled theme management. */
	readonly installTheme?: (input: {
		readonly onChangeFn: (theme: ActiveTheme | undefined) => void;
		readonly onStorageErrorFn: (error: ThemeStorageError) => void;
	}) => Effect.Effect<void, unknown, Scope.Scope>;
	/** Attaches scoped host navigation, lifecycle, focus/visibility, and pointer modality listeners. */
	readonly attachListeners: (input: {
		readonly handlers: HostEventHandlers;
		readonly enableFocusRevalidation: boolean;
	}) => Effect.Effect<void, never, Scope.Scope>;
	/** Optional transient touch-scroll/cancel guard for link prefetch intent; returns a detach function. */
	readonly attachTouchCancelGuard?: (onCancelFn: () => void) => () => void;
};

/** Pre-boot development CSS and the document handles captured at host attachment. */
type DevStylesheetHandoff = {
	readonly stylesheets: HostStylesheetSet;
	readonly applied: ReadonlyMap<string, string>;
	readonly latest: ReadonlyMap<string, string>;
};

type BrowserDelivery = {
	/** Browser delivery is the default. The server supplies public module and stylesheet URLs. */
	readonly moduleDelivery?: "browser";
	/** Loads a view module by URL. */
	readonly loadModule: (url: string) => Promise<unknown>;
	/** Reads initial managed head items already present at boot. */
	readonly readInitialHead: () => Result.Result<
		ReadonlyArray<HeadItem>,
		{ readonly msg: string }
	>;
	/** Reads initial managed stylesheets already applied at boot. */
	readonly readInitialStylesheets: () => HostStylesheetSet;
	/** Prepares managed stylesheets inside a `Scope`; never fails navigation on stylesheet error. */
	readonly prepareStylesheets: (
		bundles: ReadonlyArray<string>,
		priority?: AssetRequestPriority,
	) => Effect.Effect<
		{
			readonly stylesheets: HostStylesheetSet;
			readonly ready: Effect.Effect<void>;
		},
		never,
		Scope.Scope
	>;
	/** Yield to the visible page before starting background downloads. */
	readonly yieldToPage?: Effect.Effect<void>;
	/** A background import can also hint its entry when the host controls the import. */
	readonly preloadModules: (
		urls: ReadonlyArray<string>,
		background?: {
			readonly priority: typeof ASSET_REQUEST_PRIORITY.low;
			readonly importUrl?: string;
		},
	) => void;
	/**
	 * Starts low-priority downloads of a page's modules and stylesheets that a
	 * later navigation reuses, without evaluating the modules or applying the
	 * stylesheets.
	 */
	readonly preloadAssets: (assets: AssetPreloadPayload) => void;
	/** Validates and plans head, document attribute, and stylesheet updates without mutating presentation state. */
	readonly planDocumentUpdate: (input: {
		/** A local transition retains the current head and document attributes. */
		readonly stylesheetsOnly?: boolean;
		readonly head: ReadonlyArray<HeadItem>;
		readonly previousDocumentAttrs: DocumentAttrs;
		readonly nextDocumentAttrs: DocumentAttrs;
		readonly stylesheets: HostStylesheetSet;
	}) => Result.Result<HostDocumentPlan, unknown>;
	/** Applies a previously validated document update plan. */
	readonly applyDocumentUpdate: (
		plan: HostDocumentPlan,
	) => Result.Result<void, unknown>;

	/** Installs runtime hooks in the client scope. Documents with pre-boot CSS edits return their applied and latest bundle URLs. */
	readonly attachRuntimeHooks: (input: {
		readonly devMode: boolean;
		/** Original URLs referenced by this boot, including packs and error views. */
		readonly bootstrapStylesheets?: ReadonlyArray<string> | undefined;
		readonly onDevRevalidate: () => void;
		/** Check readiness before accepting a live edit. Reload if the edit
		 * is declined. Otherwise start managed swaps and commit the new
		 * references synchronously in the same task. */
		readonly planDevCssUpdate: (
			replacements?: ReadonlyArray<readonly [string, string]>,
		) =>
			| { readonly kind: "declined" }
			| { readonly kind: "ready"; readonly commitFn: () => void };
	}) => Effect.Effect<void | DevStylesheetHandoff, never, Scope.Scope>;
};

/** A host that accepts the server's browser document and public assets. */
export type BrowserNavigationHost<MountTarget> =
	NavigationServices<MountTarget> & BrowserDelivery;

export function preparePageAssets<MountTarget>(
	host: NavigationHost<MountTarget>,
	assets: {
		readonly cssBundles: ReadonlyArray<string>;
		readonly modulePreloadUrls?: ReadonlyArray<string>;
	},
) {
	if (host.moduleDelivery === "bundled") {
		return Effect.succeed({
			stylesheets: EMPTY_HOST_STYLESHEETS,
			ready: Effect.void,
		});
	}
	return Effect.map(
		host.prepareStylesheets(assets.cssBundles),
		(prepared) => {
			if (assets.modulePreloadUrls !== undefined) {
				host.preloadModules(assets.modulePreloadUrls);
			}
			return prepared;
		},
	);
}
