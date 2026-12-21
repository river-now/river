import type * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import type { SearchObjectShape } from "../protocol/search.ts";
import type { NavError } from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import type {
	HostStylesheetSet,
	HostHistoryPosition,
	HostScrollTarget,
} from "./host.ts";
import type { LayerResources } from "./layer-resources.ts";
import type { PreparedPage } from "./prepare.ts";
import type {
	ActiveApiEndpointCall,
	BuildSkew,
	CommitReason,
	NavResult,
	PageError,
	PendingNav,
	RevalidationState,
} from "./types.ts";
import type { RuntimeViewDef } from "./views.ts";

export type Lifecycle = "pre-boot" | "booting" | "ready" | "disposed";

/** One matched position of a committed page, with the data and Effect `Scope` that its view reads. */
export type RouteEntry = {
	/** The public form of this entry, which keeps its identity while the entry's values are unchanged. */
	readonly match: AnyPatternMatch<RuntimeApp>;
	/** The view's client definition; undefined for a view without one. */
	readonly view: RuntimeViewDef | undefined;
	/** A pending or settled client loader owns this output slot, even when the result is undefined. */
	readonly hasClientLoader: boolean;
	/** Route-scoped Effect `Scope` and `retainResource` ownership for this mounted layer. */
	readonly layerResources: LayerResources;
};

/** A page's failure and the first position that cannot render. */
export type FrameError = {
	/** The route's loaded component and styles. An absent presentation selects the application fallback. */
	readonly presentation?: {
		readonly component: unknown;
		readonly stylesheets: HostStylesheetSet;
	};
	/** Zero-based index of the first route position that failed. */
	readonly positionIndex: number;
	/** Route pattern at `positionIndex`, or `undefined` when unavailable. */
	readonly pattern: string | undefined;
	/** Structured page error value rendered by the active error component. */
	readonly error: PageError;
};

/** The committed page: what the screen shows and what the public page state describes. */
export type CoreFrame = Pick<
	PreparedPage,
	| "entries"
	| "error"
	| "head"
	| "documentAttrs"
	| "stylesheets"
	| "preparedAtMillis"
	| "readSequence"
	| "records"
	| "serverFailure"
> & {
	/** Advances with each frame, so that a late render failure can be matched to the frame that failed. */
	readonly revision: number;
	readonly href: string;
	readonly historyState: unknown;
	readonly historyStateRevision: string | undefined;
	/** The history entry's key; undefined when the entry predates the client. */
	readonly entryKey: string | undefined;
	/** The history entry's position; undefined when Vorma did not write the entry. */
	readonly entryPosition: HostHistoryPosition | undefined;
	/** The history entry's index in the host's history sequence; undefined when unavailable. */
	readonly entryNavigationIndex: number | undefined;
	readonly commitReason: CommitReason;
	/** Explicitly declared client-only search parameter shapes active on this frame. */
	readonly clientOnlySearchShapes: ReadonlyArray<SearchObjectShape>;
	/**
	 * The scroll that the renderer applies once when the destination exists;
	 * The presentation transition records whether it was applied.
	 * For a frame that a navigation committed, the host resets focus with it
	 * when commit confirmation runs (`confirmFrameCommit`).
	 */
	readonly scrollIntent: HostScrollTarget | undefined;
};

/** The engine keeps the prepared read's identity when it commits the page. */
export type CommittedFrame = CoreFrame &
	PreparedPage & { readonly releaseOutputs: () => void };

/** The internal state record stored in `coreStateAtom`. Public atoms derive from it. */
export type CoreSlices = {
	readonly nav: PendingNav | undefined;
	readonly lastNavResult: Exit.Exit<NavResult, NavError> | undefined;
	readonly revalidation: RevalidationState;
	readonly hasDeferredMutationRefresh: boolean;
	readonly prefetches: ReadonlyArray<{ readonly href: string }>;
	readonly apiEndpointCalls: ReadonlyArray<ActiveApiEndpointCall>;
	readonly workIndicatorActive: boolean;
	readonly buildSkew: BuildSkew | undefined;
};

export type CoreState = CoreSlices &
	(
		| {
				readonly lifecycle: "pre-boot" | "booting";
				readonly frame: undefined;
		  }
		| {
				readonly lifecycle: "ready";
				readonly frame: CommittedFrame;
		  }
		| {
				readonly lifecycle: "disposed";
				readonly frame: CommittedFrame | undefined;
		  }
	);

export const INITIAL_CORE_STATE: CoreState = {
	lifecycle: "pre-boot",
	frame: undefined,
	nav: undefined,
	lastNavResult: undefined,
	hasDeferredMutationRefresh: false,
	revalidation: {
		phase: "idle",
		lastResult: Option.none(),
	},
	prefetches: [],
	apiEndpointCalls: [],
	workIndicatorActive: false,
	buildSkew: undefined,
};
