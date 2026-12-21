import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as Queue from "effect/Queue";
import * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import { coreStateAtom } from "../engine/atoms.ts";
import type { CommittedFrame, CoreState } from "../engine/core-state.ts";
import { getClientBinding } from "../engine/ctx.ts";
import type { ClientCtx } from "../engine/ctx.ts";
import type { NavError } from "../engine/errors.ts";
import type {
	AppContract,
	LayerDataState,
	TransitionMode,
} from "../engine/generated-types.ts";
import { getCoreState } from "../engine/state.ts";
import type {
	BuildSkew,
	CommitReason,
	NavResult,
	NavSource,
	PageError,
	RevalidationFailureReason,
	RevalidationResult,
	RevalidationState,
	VormaClientService,
} from "../engine/types.ts";
import { TRANSITION_MODE_PROTOCOL } from "../protocol/contract.ts";

/** Failure metadata safe to inspect without observing a payload or cause. */
export type FailureInspection = {
	/** Framework classification of the failure. */
	readonly kind: PageError["kind"];
	/** HTTP status, omitted if the reported value is outside the HTTP status range. */
	readonly status?: number;
};

/** State of one loader on a mounted layer. Only immediate loaders can be idle,
 * remain pending, or fail in place. */
export type LoaderInspection =
	| {
			/** No loader, awaiting retry, loading, settled, or refreshing a retained output. */
			readonly phase:
				| "none"
				| "idle"
				| "pending"
				| "ready"
				| "revalidating";
	  }
	| {
			/** The view remains mounted with an in-place loader error. */
			readonly phase: "error";
			/** Redacted failure data. */
			readonly failure: FailureInspection;
	  };

/** A rendered layer in the order seen by its UI adapter. */
export type LayerInspection = {
	/** Declared route pattern, including parameter placeholders. */
	readonly pattern: string;
	/** Determines how the engine represents loader state. */
	readonly transitionMode: TransitionMode;
	/** Status of the Rust loader. */
	readonly serverLoader: LoaderInspection;
	/** Status of the view's client loader. */
	readonly clientLoader: LoaderInspection;
};

/** The page that the renderer committed. */
export type PageInspection = {
	/** Operation that committed this page. */
	readonly commitReason: CommitReason;
	/** Mounted positions, from the outermost layout through the last successful view. */
	readonly layers: ReadonlyArray<LayerInspection>;
	/** The failure boundary, excluding any failed or suppressed layers. */
	readonly failure?: FailureInspection & {
		/** Zero-based position of the first failed layer. */
		readonly positionIndex: number;
	};
};

type NavOutcome =
	| { readonly kind: NavResult["kind"] | "interrupted" | "defect" }
	| { readonly kind: "failed"; readonly stage: NavError["stage"] };
type RevalidationOutcome =
	| { readonly kind: RevalidationResult["kind"] | "interrupted" | "defect" }
	| { readonly kind: "failed"; readonly reason: RevalidationFailureReason };
type EndpointCounts = {
	/** Calls in request preparation. */
	readonly preparing: number;
	/** Calls dispatched and awaiting settlement. */
	readonly sent: number;
};

/**
 * A point-in-time JSON projection of the client. Declared patterns are public.
 * The projection excludes destinations, parameters, history, outputs, error
 * messages, causes, headers, call IDs, and executable capabilities.
 */
export type ClientInspection = (
	| {
			/** The first frame has committed. */
			readonly lifecycle: "ready";
			/** The active renderer-neutral frame. */
			readonly page: PageInspection;
	  }
	| {
			/** There is no active frame before boot or after shutdown starts. */
			readonly lifecycle: "pre-boot" | "booting" | "disposed";
			/** No committed page is exposed outside the ready lifecycle. */
			readonly page?: never;
	  }
) & {
	/** Pending navigation and its most recently recorded settlement, if any. */
	readonly nav: (
		| { readonly phase: "idle" }
		| { readonly phase: "pending"; readonly source: NavSource }
	) & { readonly lastResult?: NavOutcome };
	/** Scheduled, active, or suspended revalidation and its most recent settlement. */
	readonly revalidation: {
		/** Current revalidation demand. */
		readonly phase: RevalidationState["phase"];
		/** Last completed revalidation, including which subsystem failed. */
		readonly lastResult?: RevalidationOutcome;
	};
	/** Concurrent engine-reported work counts and the visible indicator after its timing rules. */
	readonly work: {
		/** Destinations being prefetched. */
		readonly prefetches: number;
		/** Active query calls, even those excluded from the indicator. */
		readonly queries: EndpointCounts;
		/** Active mutation calls, even those excluded from the indicator. */
		readonly mutations: EndpointCounts;
		/** Active trackWork registrations, available while the client's service context is mounted. */
		readonly trackedEffects?: number;
		/** Global work indicator after the configured timing and exclusion policies. */
		readonly workIndicatorActive: boolean;
	};
	/** Latest page compatibility refusal, with no deployment identifiers. */
	readonly buildSkew?: {
		/** Which operation encountered an incompatible server. */
		readonly requestKind: BuildSkew["requestKind"];
		/** HTTP status, omitted outside the HTTP range. */
		readonly status?: number;
	};
};

function inspectStatus(status: number): { readonly status?: number } {
	return Number.isInteger(status) && status >= 100 && status <= 599
		? { status }
		: {};
}

function inspectFailure(error: PageError): FailureInspection {
	return { kind: error.kind, ...inspectStatus(error.status) };
}

function inspectLoader(input: {
	readonly present: boolean;
	readonly mode: TransitionMode;
	readonly stateFn: () => unknown;
}): LoaderInspection {
	if (!input.present) {
		return { phase: "none" };
	}
	// In blocking mode even undefined, or a value that looks exactly like an
	// immediate envelope, is an opaque successful result. Never read that value.
	if (input.mode === TRANSITION_MODE_PROTOCOL.blocking) {
		return { phase: "ready" };
	}
	const state = input.stateFn() as LayerDataState<unknown>;
	switch (state.kind) {
		case "idle":
			return { phase: "idle" };
		case "pending":
			return { phase: "pending" };
		case "ready":
			return { phase: state.revalidating ? "revalidating" : "ready" };
		case "error":
			return { phase: "error", failure: inspectFailure(state.error) };
	}
}

function inspectPage(frame: CommittedFrame): PageInspection {
	return {
		commitReason: frame.commitReason,
		layers: frame.entries.map((entry, index) => {
			const record = frame.records[index]!;
			return {
				pattern: record.pattern,
				transitionMode: record.transitionMode,
				serverLoader: inspectLoader({
					present: record.hasServerLoader,
					mode: record.transitionMode,
					stateFn: () => entry.match.serverOutput,
				}),
				clientLoader: inspectLoader({
					present: entry.hasClientLoader,
					mode: record.transitionMode,
					stateFn: () => entry.match.clientOutput,
				}),
			};
		}),
		...(frame.error === undefined
			? {}
			: {
					failure: {
						positionIndex: frame.error.positionIndex,
						...inspectFailure(frame.error.error),
					},
				}),
	};
}

function inspectNav(core: CoreState): ClientInspection["nav"] {
	const pending =
		core.nav === undefined
			? ({ phase: "idle" } as const)
			: ({ phase: "pending", source: core.nav.source } as const);
	const result = core.lastNavResult;
	if (result === undefined) {
		return pending;
	}
	if (Exit.isSuccess(result)) {
		return { ...pending, lastResult: { kind: result.value.kind } };
	}
	const failure = Cause.findError(result.cause);
	return {
		...pending,
		lastResult: Result.isSuccess(failure)
			? { kind: "failed", stage: failure.success.stage }
			: {
					kind: Cause.hasInterruptsOnly(result.cause)
						? "interrupted"
						: "defect",
				},
	};
}

function inspectRevalidation(
	state: RevalidationState,
): ClientInspection["revalidation"] {
	const { phase, lastResult } = state;
	if (Option.isNone(lastResult)) {
		return { phase };
	}
	const result = lastResult.value;
	if (Exit.isSuccess(result)) {
		return { phase, lastResult: { kind: result.value.kind } };
	}
	const failure = Cause.findError(result.cause);
	return {
		phase,
		lastResult: Result.isSuccess(failure)
			? { kind: "failed", reason: failure.success.reason }
			: {
					kind: Cause.hasInterruptsOnly(result.cause)
						? "interrupted"
						: "defect",
				},
	};
}

type InspectionSource = {
	readonly core: CoreState;
	readonly tracker?: ClientCtx["applicationActivity"];
};

function snapshot(source: InspectionSource | undefined): ClientInspection {
	const core = source?.core;
	const queries = { preparing: 0, sent: 0 };
	const mutations = { preparing: 0, sent: 0 };
	if (core === undefined || core.lifecycle === "disposed") {
		return {
			lifecycle: "disposed",
			nav: { phase: "idle" },
			revalidation: { phase: "idle" },
			work: {
				prefetches: 0,
				queries,
				mutations,
				workIndicatorActive: false,
			},
		};
	}
	for (const call of core.apiEndpointCalls) {
		const counts = call.kind === "query" ? queries : mutations;
		counts[call.phase] += 1;
	}
	return {
		...(core.lifecycle === "ready"
			? { lifecycle: core.lifecycle, page: inspectPage(core.frame) }
			: { lifecycle: core.lifecycle }),
		nav: inspectNav(core),
		revalidation: inspectRevalidation(core.revalidation),
		work: {
			prefetches: core.prefetches.length,
			...(source?.tracker === undefined
				? {}
				: { trackedEffects: source.tracker.getActiveCount() }),
			queries,
			mutations,
			workIndicatorActive: core.workIndicatorActive,
		},
		...(core.buildSkew === undefined
			? {}
			: {
					buildSkew: {
						requestKind: core.buildSkew.requestKind,
						...inspectStatus(core.buildSkew.status),
					},
				}),
	};
}

function readSource<App extends AppContract>(
	client: VormaClientService<App>,
): InspectionSource | undefined {
	const binding = getClientBinding(client);
	if (binding === undefined) {
		return undefined;
	}
	const core = getCoreState(binding.ctx);
	return core.lifecycle === "pre-boot" || core.lifecycle === "disposed"
		? { core }
		: { core, tracker: binding.ctx.applicationActivity };
}

/**
 * Read an explicit client's current inspection state. Vorma owns the state
 * atom throughout the client's lifetime and releases it with its registry.
 * No application callback, network operation, or subscription is started.
 */
export function inspectClient<App extends AppContract>(
	client: VormaClientService<App>,
): ClientInspection {
	return snapshot(readSource(client));
}

/** Observation stopped because a consumer fell behind the buffered state changes. */
export type ClientInspectionOverflow = {
	/** Start a new observation to obtain the current snapshot. */
	readonly _tag: "ClientInspectionOverflow";
};

function subscribeToInspections<App extends AppContract>(
	client: VormaClientService<App>,
	queue: Queue.Enqueue<
		ClientInspection,
		ClientInspectionOverflow | Cause.Done
	>,
): () => void {
	const { registry } = client;
	const source = readSource(client);
	if (source === undefined || source.core.lifecycle === "disposed") {
		Queue.offerUnsafe(queue, snapshot(undefined));
		Queue.endUnsafe(queue);
		return () => undefined;
	}
	function unsubscribe(): void {
		if (registration.kind === "closed") {
			return;
		}
		const { stopCore, stopTracker } = registration;
		registration = { kind: "closed" };
		stopCore();
		stopTracker?.();
	}
	function publish(): void {
		if (registration.kind === "closed") {
			return;
		}
		const source = readSource(client);
		if (
			source?.tracker !== undefined &&
			registration.stopTracker === undefined
		) {
			registration.stopTracker = source.tracker.subscribe(publish);
		}
		const inspection = snapshot(source);
		if (!Queue.offerUnsafe(queue, inspection)) {
			unsubscribe();
			Queue.failCauseUnsafe(
				queue,
				Cause.fail<ClientInspectionOverflow>({
					_tag: "ClientInspectionOverflow",
				}),
			);
		} else if (inspection.lifecycle === "disposed") {
			unsubscribe();
			Queue.endUnsafe(queue);
		}
	}
	// Register first. A consumer reacting to the initial publication cannot
	// start a navigation in the interval between reading and subscribing.
	let registration:
		| {
				readonly kind: "active";
				readonly stopCore: () => void;
				stopTracker?: () => void;
		  }
		| { readonly kind: "closed" } = {
		kind: "active",
		stopCore: registry.subscribe(coreStateAtom, publish),
	};
	publish();
	return unsubscribe;
}

/**
 * Emit the current snapshot, then a snapshot for each published client state
 * and change to the mounted trackWork count. Different publications can
 * have identical projections. The stream ends after disposal. Interrupting
 * consumption removes its subscription. A consumer that falls behind by more
 * than 64 queued snapshots receives `ClientInspectionOverflow` after draining
 * them. Restart observation to get a new current snapshot.
 */
export function observeClientInspections<App extends AppContract>(
	client: VormaClientService<App>,
): Stream.Stream<ClientInspection, ClientInspectionOverflow> {
	return Stream.callback<ClientInspection, ClientInspectionOverflow>(
		(queue) => {
			return Effect.acquireRelease(
				Effect.sync(() => subscribeToInspections(client, queue)),
				(unsubscribe) => Effect.sync(unsubscribe),
			);
		},
		{ bufferSize: 64 },
	);
}
