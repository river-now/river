import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import type { RedirectStatus } from "../protocol/contract.ts";
import { TRANSITION_MODE_PROTOCOL } from "../protocol/contract.ts";
import type {
	DocumentAttrs,
	HeadItem,
	ImmediatePack,
	PagePayload,
	PageServerFailure,
	RouteRecord,
} from "../protocol/wire.ts";
import type {
	Confirmation,
	ClientLoaderOutcome,
	RunningClientLoader,
} from "./client-loaders.ts";
import {
	createConfirmation,
	reportClientLoaderFailure,
	startClientLoader,
	summarizeMatches,
} from "./client-loaders.ts";
import type { FrameError, RouteEntry } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { prepareErrorView } from "./error-view.ts";
import { reportFailure } from "./events.ts";
import { getFreshnessDemand } from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import { sameHistoryState, sameClientLoaderLocation } from "./history.ts";
import type { HostStylesheetSet } from "./host.ts";
import { preparePageAssets } from "./host.ts";
import type { LayerResources } from "./layer-resources.ts";
import { createLayerResources } from "./layer-resources.ts";
import type { ModuleLoadError } from "./modules.ts";
import { loadView, selectModuleLoader, validateView } from "./modules.ts";
import { toBrowserPageError, toServerPageError } from "./page-error.ts";
import type { PagePreparation } from "./page-preparation.ts";
import { readPage } from "./read-page.ts";
import type { PageRead } from "./read-page.ts";
import type {
	CachedLayerData,
	RouteCacheWrite,
	RouteTimeMillis,
} from "./route-cache.ts";
import {
	createRouteCacheWrite,
	createClientLoaderInputCheck,
	findCachedLayer,
	beginRouteCacheWrite,
	prepareRouteRetirement,
	retireRouteReads,
	recordPagePreparationTimeMillis,
} from "./route-cache.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { readDestination } from "./targets.ts";
import { installClientEvent } from "./transitions.ts";
import type { BuildSkew, LayerDataState } from "./types.ts";
import type { RuntimeViewDef } from "./views.ts";

/*
Preparation: everything that a page needs before it can replace the committed
page. A preparation reads the page (or takes it from bootstrap data), loads its
modules, runs its client loaders, and prepares its stylesheets through the
active `NavigationHost` without mutating history or committed state.
*/

export type PreparedPage = {
	readonly kind: "prepared";
	readonly coherence?: PagePayload["coherence"];
	/** Asset snapshot selected by the server, independent of the running entry. */
	readonly assetBuildId: string;
	/** The page's path and search. A committed frame reflects any local URL edits. */
	readonly destination: string;
	/** Only successful positions own layers. The error, when present, follows this prefix. */
	readonly entries: ReadonlyArray<RouteEntry>;
	readonly error: FrameError | undefined;
	readonly head: ReadonlyArray<HeadItem>;
	readonly documentAttrs: DocumentAttrs;
	/** The page's managed stylesheets, which the commit applies. */
	readonly stylesheets: HostStylesheetSet;
	readonly cacheWrite: RouteCacheWrite;
	/** Orders the read against demands. */
	readonly readSequence: number;
	readonly generation: ClientCtx["generation"];
	/**
	 * The time when the first preparation of this answer completed. An immediate
	 * server reconciliation can finish before individual client loaders settle.
	 * Repeating client work preserves the original preparation time.
	 */
	readonly preparedAtMillis: RouteTimeMillis;
	/** Local URL and history updates leave the original client loader inputs intact. */
	readonly clientLoaderLocation: {
		readonly href: string;
		readonly historyState: unknown;
	};
	/** The records, so that the client loaders can run again over the same server answer. */
	readonly records: ReadonlyArray<RouteRecord>;
	/** Set by a server-confirmed read. A local pack is never proof of a server match. */
	readonly guaranteedPrefixLength?: number | undefined;
	readonly serverFailure: PageServerFailure | undefined;
	/** Authorized immediate transition packs returned for this route chain. */
	readonly immediatePacks: ReadonlyArray<ImmediatePack>;
	/** A reused layer keeps its original preparation time across visits. */
	readonly reusedLayerPreparedAtMillis?:
		| ReadonlyMap<number, RouteTimeMillis>
		| undefined;
};

/** Vorma can use the matched patterns to cancel an obsolete navigation even
 * when it must discard the prefetched page and every output. */
type InvalidatedPrefetch = {
	readonly kind: "invalidated-prefetch";
	readonly patterns: ReadonlySet<string>;
};

export type PreparationOutcome =
	| InvalidatedPrefetch
	| PreparedPage
	| {
			readonly kind: "redirect";
			readonly location: string;
			readonly baseUrl: URL;
			readonly status: RedirectStatus;
	  }
	| { readonly kind: "build-skew"; readonly skew: BuildSkew }
	/** The response is not Vorma's. */
	| { readonly kind: "document" }
	| {
			readonly kind: "failure";
			readonly stage: "request" | "modules";
			readonly cause: unknown;
	  }
	| { readonly kind: "aborted" };

type ClientLoaderTarget = { readonly url: URL; readonly historyState: unknown };
type SharedRead = {
	readonly plan: PagePreparation;
	readonly scope: Scope.Closeable;
	readonly destination: string;
	readonly generation: ClientCtx["generation"];
	readonly readSequence: number;
	readonly cacheWrite: RouteCacheWrite;
	readonly read: Effect.Effect<PageRead | InvalidatedPrefetch>;
};

/** A preparation in flight, with the Effect `Scope` that owns its work. */
export type Preparation = SharedRead & {
	/** Request a complete page for these inputs, including any error view. */
	readonly forFullPage: (target: ClientLoaderTarget) => Preparation;
	readonly outcome: Effect.Effect<PreparationOutcome>;
	/** Resolves true when the page, its modules, and its client loader starts exist, and false if the preparation ends without them. */
	readonly ready: Effect.Effect<boolean>;
};

/** An immediate commit can take the read and each client loader independently. */
export type PrefetchWork = {
	readonly cacheWrite: RouteCacheWrite;
	readonly assemblyScope: Scope.Closeable;
	readonly pageRequested: Deferred.Deferred<void>;
	readonly confirmation: Confirmation;
	readonly clientLoaders: Map<number, RunningClientLoader>;
};

export function createPrefetchWork(
	destination: string,
	readSequence: number,
): PrefetchWork {
	return {
		assemblyScope: Scope.makeUnsafe("sequential"),
		pageRequested: Deferred.makeUnsafe(),
		cacheWrite: createRouteCacheWrite(destination, readSequence),
		confirmation: createConfirmation(),
		clientLoaders: new Map(),
	};
}

type PrepareInput = ClientLoaderTarget & {
	readonly plan: PagePreparation;
	readonly prefetch?: PrefetchWork;
};

/** Blocking reads, prefetch adoption and immediate reconciliation carry the
 * same decision through transport, response restrictions and route selection. */
export function readPreparedPage(
	ctx: ClientCtx,
	input: {
		readonly plan: PagePreparation;
		readonly url: URL;
		readonly cacheWrite: RouteCacheWrite;
	},
): Effect.Effect<PageRead | InvalidatedPrefetch> {
	const { plan, url, cacheWrite } = input;
	return Effect.flatMap(
		readPage(ctx, {
			url,
			requestKind: plan.requestKind,
			bypassCache: plan.source === "server",
		}).pipe(
			Effect.catchDefect((cause) =>
				Effect.succeed({ kind: "failure", cause } as const),
			),
		),
		(result): Effect.Effect<PageRead | InvalidatedPrefetch> => {
			if (result.kind !== "payload" && result.kind !== "redirect") {
				return Effect.succeed(result);
			}
			const patterns =
				result.kind === "payload"
					? result.payload.routes.map((record) => record.pattern)
					: undefined;
			const decision = installClientEvent(ctx, {
				kind: "page-response",
				response: {
					preparation: plan,
					owner: cacheWrite.owner,
					patterns,
					restriction: result.prohibitsReuse
						? prepareRouteRetirement(
								{
									destinations: new Set([
										cacheWrite.destination,
									]),
									patterns: new Set(),
								},
								undefined,
								cacheWrite.readSequence,
							)
						: undefined,
				},
			});
			if (decision.kind === "obsolete") {
				return Effect.interrupt;
			}
			if (decision.retirement !== undefined) {
				const release = retireRouteReads(
					ctx,
					undefined,
					undefined,
					decision.retirement,
				);
				release();
			}
			return Effect.succeed(
				decision.kind === "invalidated-prefetch"
					? ({
							kind: "invalidated-prefetch",
							patterns: new Set(patterns),
						} as const)
					: result,
			);
		},
	);
}

/** A preparation shared between callers lives under the client. A private
 * retry belongs to its revalidation and detaches as soon as the try ends. */
export function startPreparation(
	ctx: ClientCtx,
	input: PrepareInput & { readonly owner?: Scope.Closeable },
): Preparation {
	const scope = Scope.forkUnsafe(input.owner ?? ctx.scope, "sequential");
	const readSequence =
		input.prefetch?.cacheWrite.readSequence ??
		installClientEvent(ctx, { kind: "sequence" });
	const generation = ctx.generation;
	const destination = readDestination(input.url);
	const cacheWrite =
		input.prefetch?.cacheWrite ??
		createRouteCacheWrite(destination, readSequence);
	addSyncFinalizer(scope, beginRouteCacheWrite(ctx, cacheWrite));
	const fiber = ctx.runtime.forkInScope(
		scope,
		readPreparedPage(ctx, { url: input.url, plan: input.plan, cacheWrite }),
	);
	const shared: SharedRead = {
		plan: input.plan,
		scope,
		readSequence,
		generation,
		destination,
		cacheWrite,
		read: fiber === undefined ? Effect.interrupt : Fiber.join(fiber),
	};
	return startClientLoaderPreparation(ctx, shared, input);
}

/** A fragment or history change can replace the client loaders while the server request continues. */
function startClientLoaderPreparation(
	ctx: ClientCtx,
	shared: SharedRead,
	input: PrepareInput,
): Preparation {
	// Immediate adoption keeps the read and selected loaders, but retires
	// the speculative page, its stylesheets and all of its observers.
	const loaderScope = Scope.forkUnsafe(shared.scope, "sequential");
	const scope = input.prefetch?.assemblyScope ?? loaderScope;
	if (scope !== loaderScope) {
		addSyncFinalizer(loaderScope, () => closeScope(scope));
	}
	const ready = Deferred.makeUnsafe<boolean>();
	const outcome = Deferred.makeUnsafe<PreparationOutcome>();

	function markReady(value: boolean): void {
		Deferred.doneUnsafe(ready, Effect.succeed(value));
	}

	function settle(result: PreparationOutcome): void {
		markReady(false);
		Deferred.doneUnsafe(outcome, Effect.succeed(result));
	}

	addSyncFinalizer(scope, () => {
		settle({ kind: "aborted" });
	});

	ctx.runtime.forkInScope(
		scope,
		preparePage(ctx, {
			...input,
			shared,
			scope,
			loaderScope,
			markReady,
		}).pipe(Scope.provide(scope)),
		{
			onExit: (exit) => {
				if (Exit.isSuccess(exit)) {
					settle(exit.value);
				} else if (Cause.hasInterruptsOnly(exit.cause)) {
					settle({ kind: "aborted" });
				} else {
					settle({
						kind: "failure",
						stage: "request",
						cause: Cause.squash(exit.cause),
					});
				}
			},
		},
	);

	const preparation: Preparation = {
		...shared,
		forFullPage(target) {
			if (
				target.url.href === input.url.href &&
				sameHistoryState({
					left: input.historyState,
					right: target.historyState,
				})
			) {
				if (input.prefetch !== undefined) {
					Deferred.doneUnsafe(
						input.prefetch.pageRequested,
						Effect.void,
					);
				}
				return preparation;
			}
			closeScope(loaderScope);
			return startClientLoaderPreparation(ctx, shared, {
				...target,
				plan: input.plan,
			});
		},
		outcome: Deferred.await(outcome),
		ready: Deferred.await(ready),
	};
	return preparation;
}

function preparePage(
	ctx: ClientCtx,
	input: PrepareInput & {
		readonly shared: SharedRead;
		readonly scope: Scope.Closeable;
		readonly loaderScope: Scope.Closeable;
		readonly markReady: (ready: boolean) => void;
	},
): Effect.Effect<PreparationOutcome, never, Scope.Scope> {
	return Effect.gen(function* () {
		const { scope, url } = input;
		const { generation, readSequence, destination, cacheWrite } =
			input.shared;
		if (generation !== ctx.generation) {
			return { kind: "aborted" };
		}
		const confirmation =
			input.prefetch?.confirmation ?? createConfirmation();
		// The read starts first, so that nothing delays the request.
		const prestarted =
			input.prefetch?.clientLoaders ??
			new Map<number, RunningClientLoader>();
		const { allowLayerCacheReuse } = input.plan;
		const eligible = input.plan.mayPrestartClientLoaders
			? ctx.immediatePacks.extendEligibleMatches(
					getCoreState(ctx).frame,
					url,
					ctx.clientLoaderRegistry.findEligibleMatches(url),
				)
			: [];
		const demand = getFreshnessDemand(ctx.decisions.freshness);
		function checkEligibleLayerFresh(
			entry: (typeof eligible)[number],
		): boolean {
			if (
				!allowLayerCacheReuse ||
				entry.view?.staleTimeMillis === undefined
			) {
				return false;
			}
			const cached = findCachedLayer(ctx, {
				destination,
				pattern: entry.match.pattern,
				params: entry.match.params,
				splatValues: entry.match.splatValues,
				searchInput: entry.match.input,
			});
			return (
				cached?.kind === "fresh" &&
				(demand === null ||
					cached.data.readSequence > demand.afterSequence) &&
				sameClientLoaderLocation({
					left: cached.data.clientLoaderLocation,
					right: { href: url.href, historyState: input.historyState },
				})
			);
		}
		const matches = eligible.map((entry) => entry.match);
		for (const [positionIndex, entry] of eligible.entries()) {
			if (
				entry.view?.clientLoader !== undefined &&
				!checkEligibleLayerFresh(entry)
			) {
				prestarted.set(
					positionIndex,
					startClientLoader({
						runtime: ctx.runtime,
						view: entry.view,
						positionIndex,
						href: url.href,
						historyState: input.historyState,
						matches,
						confirmation,
						scope: Scope.forkUnsafe(
							input.loaderScope,
							"sequential",
						),
						generation,
						onCleanupErrorFn: (cause) => {
							reportFailure(ctx, "client-output-cleanup", cause);
						},
					}),
				);
			}
		}
		const result = yield* input.shared.read;
		if (checkScopeClosed(scope) || generation !== ctx.generation) {
			return { kind: "aborted" };
		}
		switch (result.kind) {
			case "payload":
				break;
			case "failure":
				return {
					kind: "failure",
					stage: "request",
					cause: result.cause,
				};
			default:
				return result;
		}
		const { payload, assetBuildId } = result;
		const changedAssets =
			assetBuildId !== getCoreState(ctx).frame?.assetBuildId;
		if (changedAssets) {
			for (const work of prestarted.values()) {
				closeScope(work.scope);
			}
			prestarted.clear();
		}
		const stylesheets = yield* preparePageAssets(ctx.host, payload);
		const completed = yield* completePages(ctx, {
			assetBuildId,
			generation,
			scope,
			loaderScope: input.loaderScope,
			url,
			historyState: input.historyState,
			records: payload.routes,
			serverFailure: payload.failure,
			prestarted,
			confirmation,
			views: undefined,
			stylesheetsReady: stylesheets.ready,
			allowLayerCacheReuse:
				allowLayerCacheReuse &&
				!changedAssets &&
				!result.prohibitsReuse,
			prefetch: input.prefetch,
			onReady: () => input.markReady(true),
		});
		if (completed.kind !== "completed") {
			return completed;
		}
		return {
			kind: "prepared",
			coherence: payload.coherence,
			assetBuildId,
			destination,
			cacheWrite,
			entries: completed.entries,
			error: completed.error,
			head: payload.head,
			documentAttrs: payload.documentAttrs,
			stylesheets: stylesheets.stylesheets,
			readSequence,
			generation,
			preparedAtMillis: recordPagePreparationTimeMillis(ctx, cacheWrite),
			clientLoaderLocation: {
				href: url.href,
				historyState: input.historyState,
			},
			records: payload.routes,
			guaranteedPrefixLength: payload.guaranteedPrefixLength,
			serverFailure: payload.failure,
			immediatePacks: payload.immediatePacks,
			reusedLayerPreparedAtMillis: completed.reusedLayerPreparedAtMillis,
		};
	});
}

type CompletedPages =
	| {
			readonly kind: "completed";
			readonly entries: ReadonlyArray<RouteEntry>;
			readonly error: FrameError | undefined;
			readonly reusedLayerPreparedAtMillis:
				| ReadonlyMap<number, number>
				| undefined;
	  }
	| {
			readonly kind: "failure";
			readonly stage: "modules";
			readonly cause: unknown;
	  }
	| { readonly kind: "aborted" };

export function resolveResidentView(
	ctx: ClientCtx,
	record: RouteRecord,
): Result.Result<RuntimeViewDef | undefined, unknown> {
	const packed = ctx.immediatePacks.resolveResidentPackView(record.pattern);
	if (packed !== undefined) {
		return Result.succeed(packed);
	}
	const { host } = ctx;
	const resolved = Result.try(() => {
		return host.resolveResidentView?.({
			pattern: record.pattern,
			url: record.moduleUrl,
		});
	});
	if (Result.isFailure(resolved)) {
		return Result.fail(resolved.failure);
	}
	if (resolved.success === undefined) {
		return record.requiresResidentView
			? Result.fail(
					new Error(`Missing bundled view for ${record.pattern}.`),
				)
			: Result.succeed(undefined);
	}
	return validateView({
		view: resolved.success,
		pattern: record.pattern,
	});
}

/**
 * Loads each position's module, runs the client loaders, and builds the page's
 * entries and error. A position's client loader starts as soon as its own
 * module has loaded. The earliest failing client loader is the page error and
 * stops the client loaders after its position. `views` supplies already-loaded views
 * when Vorma reruns client loaders with the same server response.
 */
function completePages(
	ctx: ClientCtx,
	input: {
		readonly assetBuildId: string;
		readonly scope: Scope.Closeable;
		readonly loaderScope?: Scope.Closeable;
		readonly url: URL;
		readonly historyState: unknown;
		readonly records: ReadonlyArray<RouteRecord>;
		readonly generation: ClientCtx["generation"];
		readonly serverFailure: PageServerFailure | undefined;
		readonly prestarted: Map<number, RunningClientLoader>;
		readonly confirmation: Confirmation;
		readonly views: ReadonlyArray<RuntimeViewDef | undefined> | undefined;
		readonly stylesheetsReady: Effect.Effect<void>;
		readonly initialStylesheets?: HostStylesheetSet | undefined;
		readonly allowLayerCacheReuse?: boolean;
		readonly prefetch?: PrefetchWork | undefined;
		readonly onReady?: () => void;
	},
): Effect.Effect<CompletedPages> {
	return Effect.gen(function* () {
		const { scope, records, prestarted } = input;
		// An immediate navigation can take the read during stylesheet
		// preparation. Only that owner may resolve the mounted shell snapshot.
		if (checkScopeClosed(scope)) {
			return { kind: "aborted" };
		}
		// Interrupt excluded client loaders before waking the successful prefix.
		for (const [index, clientLoader] of prestarted) {
			if (records[index]?.pattern !== clientLoader.pattern) {
				closeScope(clientLoader.scope);
				prestarted.delete(index);
			}
		}
		const matches = summarizeMatches(records, input.url.searchParams);
		input.confirmation.confirm({
			assetBuildId: input.assetBuildId,
			records,
			matches,
			failure: input.serverFailure,
		});
		const clientLoaders = prestarted;
		const reusedLayers = new Map<number, CachedLayerData>();
		const sameServerAnswer = createClientLoaderInputCheck(records);
		const demand = getFreshnessDemand(ctx.decisions.freshness);
		let boundary = Number.POSITIVE_INFINITY;
		function lowerBoundary(index: number): void {
			if (checkScopeClosed(scope) || index >= boundary) {
				return;
			}
			boundary = index;
			for (const [other, clientLoader] of clientLoaders) {
				if (other > index) {
					closeScope(clientLoader.scope);
				}
			}
		}
		for (const [index, clientLoader] of prestarted) {
			ctx.runtime.forkInScope(
				scope,
				Effect.map(clientLoader.outcome, (outcome) => {
					if (outcome.kind === "failure") {
						lowerBoundary(index);
					}
				}),
			);
		}
		/** Start a client loader when its module loads unless an earlier client loader failed or a fresh layer cache entry applies. */
		function startLearnedClientLoader(
			index: number,
			view: RuntimeViewDef | undefined,
		): void {
			const record = records[index];
			if (
				record === undefined ||
				view?.clientLoader === undefined ||
				clientLoaders.has(index) ||
				reusedLayers.has(index) ||
				index > boundary ||
				checkScopeClosed(scope)
			) {
				return;
			}
			if (
				input.allowLayerCacheReuse === true &&
				view.staleTimeMillis !== undefined &&
				input.serverFailure === undefined
			) {
				const searchInput = matches[index]!.input;
				const cached = findCachedLayer(ctx, {
					destination: readDestination(input.url),
					pattern: record.pattern,
					params: record.params,
					splatValues: record.splatValues,
					searchInput,
				});
				if (
					cached?.kind === "fresh" &&
					(demand === null ||
						cached.data.readSequence > demand.afterSequence) &&
					sameClientLoaderLocation({
						left: cached.data.clientLoaderLocation,
						right: {
							href: input.url.href,
							historyState: input.historyState,
						},
					}) &&
					sameServerAnswer(cached.data.clientLoaderInputRecords)
				) {
					const release = cached.data.layerResources.retain();
					if (release !== undefined) {
						addSyncFinalizer(scope, release, (cause) => {
							reportFailure(ctx, "client-output-cleanup", cause);
						});
						reusedLayers.set(index, cached.data);
						return;
					}
				}
			}
			clientLoaders.set(
				index,
				startClientLoader({
					runtime: ctx.runtime,
					view,
					positionIndex: index,
					href: input.url.href,
					historyState: input.historyState,
					matches,
					confirmation: input.confirmation,
					scope: Scope.forkUnsafe(
						input.loaderScope ?? scope,
						"sequential",
					),
					generation: input.generation,
					onCleanupErrorFn: (cause) => {
						reportFailure(ctx, "client-output-cleanup", cause);
					},
					onFailureFn: () => {
						lowerBoundary(index);
					},
				}),
			);
		}

		function loadPosition(
			record: RouteRecord,
			index: number,
		): Effect.Effect<
			Result.Result<RuntimeViewDef | undefined, ModuleLoadError>
		> {
			return Effect.gen(function* () {
				const url = record.moduleUrl;
				const resident = residentViews[index];
				const result: Result.Result<
					RuntimeViewDef | undefined,
					ModuleLoadError
				> =
					resident !== undefined
						? Result.succeed(resident)
						: url === null || ctx.host.moduleDelivery === "bundled"
							? Result.succeed(undefined)
							: yield* Effect.result(
									loadView({
										url,
										pattern: record.pattern,
										loadModuleFn: selectModuleLoader(
											ctx.host,
											ctx.options.loadModuleFn,
										),
									}),
								);
				if (Result.isSuccess(result)) {
					startLearnedClientLoader(index, result.success);
				}
				return result;
			});
		}

		const residentViews: Array<RuntimeViewDef | undefined> = [];
		if (input.views === undefined) {
			for (const record of records) {
				const resolved = resolveResidentView(ctx, record);
				if (Result.isFailure(resolved)) {
					return {
						kind: "failure",
						stage: "modules",
						cause: resolved.failure,
					};
				}
				residentViews.push(resolved.success);
			}
		}
		const needsModuleLoads =
			input.views === undefined &&
			records.some((record, index) => {
				return (
					record.moduleUrl !== null &&
					residentViews[index] === undefined
				);
			});
		let views: Array<RuntimeViewDef | undefined>;
		if (needsModuleLoads) {
			const loaded: ReadonlyArray<
				Result.Result<RuntimeViewDef | undefined, ModuleLoadError>
			> =
				records.length === 1
					? [yield* loadPosition(records[0]!, 0)]
					: yield* Effect.forEach(records, loadPosition, {
							concurrency: "unbounded",
						});
			if (checkScopeClosed(scope)) {
				return { kind: "aborted" };
			}
			views = [];
			for (const result of loaded) {
				if (Result.isFailure(result)) {
					return {
						kind: "failure",
						stage: "modules",
						cause: result.failure,
					};
				}
				views.push(result.success);
			}
		} else {
			views = records.map((_record, index) => {
				const view = input.views?.[index] ?? residentViews[index];
				startLearnedClientLoader(index, view);
				return view;
			});
			if (checkScopeClosed(scope)) {
				return { kind: "aborted" };
			}
		}
		input.onReady?.();
		let clientLoaderResults: ReadonlyArray<
			readonly [number, ClientLoaderOutcome]
		>;
		if (clientLoaders.size === 0) {
			yield* input.stylesheetsReady;
			clientLoaderResults = [];
		} else {
			const [, settledClientLoaders] = yield* Effect.all(
				[
					input.stylesheetsReady,
					Effect.forEach(
						clientLoaders,
						([index, clientLoader]) => {
							return Effect.map(
								clientLoader.outcome,
								(outcome) => [index, outcome] as const,
							);
						},
						{ concurrency: "unbounded" },
					),
				],
				{ concurrency: "unbounded" },
			);
			clientLoaderResults = settledClientLoaders;
		}
		if (checkScopeClosed(scope)) {
			return { kind: "aborted" };
		}
		const outcomes = new Map(clientLoaderResults);
		let clientLoaderFailure: FrameError | undefined;
		for (const [index, outcome] of [...outcomes].sort(
			([left], [right]) => left - right,
		)) {
			if (outcome.kind === "failure") {
				clientLoaderFailure = {
					positionIndex: index,
					pattern: records[index]?.pattern,
					error: toBrowserPageError({
						kind: "client-loader-failure",
						pattern: records[index]?.pattern ?? "",
						cause: outcome.cause,
					}),
				};
				reportClientLoaderFailure(ctx, outcome);
				break;
			}
		}
		// A prefetched failure can become a blocking error page, an inline
		// retry, or no page at all. Only a full-page consumer needs its view.
		if (
			input.prefetch !== undefined &&
			(clientLoaderFailure !== undefined ||
				input.serverFailure !== undefined)
		) {
			yield* Deferred.await(input.prefetch.pageRequested);
			if (checkScopeClosed(scope)) {
				return { kind: "aborted" };
			}
		}
		const successful =
			clientLoaderFailure === undefined
				? records
				: records.slice(0, clientLoaderFailure.positionIndex);
		const entries = successful.map((record, index): RouteEntry => {
			const view = views[index];
			const reused = reusedLayers.get(index);
			const outcome = outcomes.get(index);
			const clientLoader = clientLoaders.get(index);
			const clientLoaderScopeOpen =
				clientLoader !== undefined &&
				!checkScopeClosed(clientLoader.scope);
			const hasReusedClientOutput = reused !== undefined;
			const hasFreshClientOutput =
				outcome?.kind === "success" && clientLoaderScopeOpen;
			const hasClientLoader =
				hasReusedClientOutput || hasFreshClientOutput;
			const rawClientOutput = hasReusedClientOutput
				? reused.rawClientOutput
				: hasFreshClientOutput
					? outcome.value
					: undefined;
			const searchInput = matches[index]!.input;
			const rawServerOutput =
				record.serverOutput.kind === "present"
					? record.serverOutput.value
					: undefined;
			const isImmediate =
				record.transitionMode === TRANSITION_MODE_PROTOCOL.immediate;
			const serverOutput: unknown = isImmediate
				? record.hasServerLoader
					? ({
							kind: "ready",
							data: rawServerOutput,
							revalidating: false,
						} satisfies LayerDataState<unknown>)
					: undefined
				: rawServerOutput;
			const clientOutput: unknown = isImmediate
				? hasClientLoader
					? ({
							kind: "ready",
							data: rawClientOutput,
							revalidating: false,
						} satisfies LayerDataState<unknown>)
					: undefined
				: rawClientOutput;
			const layerResources: LayerResources = hasReusedClientOutput
				? reused.layerResources
				: hasFreshClientOutput
					? clientLoader.layerResources
					: createLayerResources({
							preparationScope: scope,
							owner: input.generation,
							onCleanupErrorFn: (cause) => {
								reportFailure(
									ctx,
									"client-output-cleanup",
									cause,
								);
							},
						});
			return {
				match: {
					pattern: record.pattern,
					params: record.params,
					splatValues: record.splatValues,
					input: searchInput,
					serverOutput,
					clientOutput,
				} as AnyPatternMatch<RuntimeApp>,
				view,
				hasClientLoader,
				layerResources,
			};
		});
		const serverError: FrameError | undefined =
			input.serverFailure === undefined
				? undefined
				: {
						positionIndex: input.serverFailure.positionIndex,
						pattern: input.serverFailure.errorView?.pattern,
						error: toServerPageError(input.serverFailure),
					};
		return {
			kind: "completed",
			entries,
			error: yield* prepareErrorView(
				ctx,
				clientLoaderFailure ?? serverError,
				clientLoaderFailure === undefined
					? input.serverFailure?.errorView
					: records[clientLoaderFailure.positionIndex]?.errorView,
				clientLoaderFailure === undefined
					? input.initialStylesheets
					: undefined,
			).pipe(Scope.provide(scope)),
			reusedLayerPreparedAtMillis:
				reusedLayers.size > 0
					? new Map(
							Array.from(reusedLayers, ([index, layer]) => {
								return [index, layer.preparedAtMillis] as const;
							}),
						)
					: undefined,
		};
	});
}

/**
 * Runs the client loaders of a prepared page again, over the same server
 * answer, with a different URL or history state.
 */
export function rerunClientLoaders(
	ctx: ClientCtx,
	input: {
		readonly prepared: PreparedPage;
		readonly url: URL;
		readonly historyState: unknown;
		readonly scope: Scope.Closeable;
	},
): Effect.Effect<PreparationOutcome> {
	return Effect.gen(function* () {
		const completed = yield* completePages(ctx, {
			assetBuildId: input.prepared.assetBuildId,
			scope: input.scope,
			url: input.url,
			historyState: input.historyState,
			records: input.prepared.records,
			generation: input.prepared.generation,
			serverFailure: input.prepared.serverFailure,
			prestarted: new Map(),
			confirmation: createConfirmation(),
			// A failed preparation has no entries from the failed loader down.
			// Resolve their views again when retrying with different inputs.
			views:
				input.prepared.entries.length === input.prepared.records.length
					? input.prepared.entries.map((entry) => entry.view)
					: undefined,
			stylesheetsReady: Effect.void,
		});
		if (completed.kind !== "completed") {
			return completed;
		}
		return {
			...input.prepared,
			reusedLayerPreparedAtMillis: completed.reusedLayerPreparedAtMillis,
			entries: completed.entries,
			error: completed.error,
			clientLoaderLocation: {
				href: input.url.href,
				historyState: input.historyState,
			},
		};
	});
}

/** Prepares an entire page from admitted records without using prior views or loader outputs. */
export function prepareFullPage(
	ctx: ClientCtx,
	input: {
		readonly coherence: PagePayload["coherence"];
		readonly assetBuildId: string;
		readonly records: ReadonlyArray<RouteRecord>;
		readonly guaranteedPrefixLength: number;
		readonly read:
			| { readonly kind: "bootstrap" }
			| {
					readonly kind: "reconciliation";
					readonly readSequence: number;
					readonly cacheWrite: RouteCacheWrite;
			  };
		readonly serverFailure: PageServerFailure | undefined;
		readonly immediatePacks?: ReadonlyArray<ImmediatePack>;
		readonly url: URL;
		readonly historyState: unknown;
		readonly head: ReadonlyArray<HeadItem>;
		readonly documentAttrs: DocumentAttrs;
		readonly stylesheets: HostStylesheetSet;
		readonly stylesheetsReady: Effect.Effect<void>;
		readonly scope: Scope.Closeable;
	},
): Effect.Effect<PreparationOutcome> {
	return Effect.gen(function* () {
		// The server read the bootstrap data before any client-side mutation,
		// even if the application starts requests before the initial commit.
		const readSequence =
			input.read.kind === "bootstrap" ? 0 : input.read.readSequence;
		const generation = ctx.generation;
		const destination = readDestination(input.url);
		const cacheWrite: RouteCacheWrite =
			input.read.kind === "bootstrap"
				? createRouteCacheWrite(
						destination,
						readSequence,
						readSequence < ctx.decisions.firstReusableSequence
							? { kind: "retired" }
							: {
									kind: "received",
									patterns: input.records.map(
										(record) => record.pattern,
									),
								},
					)
				: input.read.cacheWrite;
		if (input.read.kind === "bootstrap") {
			addSyncFinalizer(
				input.scope,
				beginRouteCacheWrite(ctx, cacheWrite),
			);
		}
		const completed = yield* completePages(ctx, {
			assetBuildId: input.assetBuildId,
			generation,
			scope: input.scope,
			url: input.url,
			historyState: input.historyState,
			records: input.records,
			serverFailure: input.serverFailure,
			prestarted: new Map(),
			confirmation: createConfirmation(),
			views: undefined,
			stylesheetsReady: input.stylesheetsReady,
			initialStylesheets:
				input.read.kind === "bootstrap" ? input.stylesheets : undefined,
		});
		if (completed.kind !== "completed") {
			return completed;
		}
		return {
			kind: "prepared",
			coherence: input.coherence,
			assetBuildId: input.assetBuildId,
			destination,
			cacheWrite,
			entries: completed.entries,
			error: completed.error,
			head: input.head,
			documentAttrs: input.documentAttrs,
			stylesheets: input.stylesheets,
			readSequence,
			generation,
			preparedAtMillis: recordPagePreparationTimeMillis(ctx, cacheWrite),
			clientLoaderLocation: {
				href: input.url.href,
				historyState: input.historyState,
			},
			records: input.records,
			guaranteedPrefixLength: input.guaranteedPrefixLength,
			serverFailure: input.serverFailure,
			immediatePacks: input.immediatePacks ?? [],
		};
	});
}
