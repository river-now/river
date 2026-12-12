import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import type { RedirectStatus } from "../protocol/contract.ts";
import { TRANSITION_MODE_PROTOCOL } from "../protocol/contract.ts";
import type { AnyPatternMatch } from "../protocol/generated-types.ts";
import type {
	DocumentAttrs,
	HeadItem,
	ImmediatePack,
	PageServerFailure,
	RouteRecord,
} from "../protocol/wire.ts";
import type {
	Confirmation,
	LoaderOutcome,
	RunningLoader,
} from "./client-loaders.ts";
import {
	createConfirmation,
	startClientLoader,
	summarizeMatches,
} from "./client-loaders.ts";
import type { FrameError, RouteEntry } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { prepareErrorView } from "./error-view.ts";
import { reportFailure } from "./events.ts";
import { getFreshnessDemand } from "./freshness.ts";
import type { HostStylesheetSet } from "./host.ts";
import type { LayerResources } from "./layer-resources.ts";
import { createLayerResources } from "./layer-resources.ts";
import type { ModuleLoadError } from "./modules.ts";
import { loadView } from "./modules.ts";
import { toBrowserPageError, toServerPageError } from "./page-error.ts";
import { readPage } from "./read-page.ts";
import type { PageRead } from "./read-page.ts";
import type { CachedLayerData, RouteCacheWrite } from "./route-cache.ts";
import {
	acceptRouteRecords,
	createRouteCacheWrite,
	createLoaderInputCheck,
	findCachedLayer,
	trackRouteCacheWrite,
} from "./route-cache.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { readDestination } from "./targets.ts";
import type { BuildSkew, LayerDataState, RequestKind } from "./types.ts";
import type { RendererNeutralViewDef } from "./views.ts";

/*
Preparation: everything that a page needs before it can replace the committed
page. A preparation reads the page (or takes it from bootstrap data), loads its
modules, runs its client loaders, and prepares its stylesheets through the
active `NavigationHost` without mutating history or committed state.
*/

export type PreparedPage = {
	readonly kind: "prepared";
	/** The path and search of the request. */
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
	 * The time at which the preparation completed, after its read, its modules,
	 * and its client loaders. A retained copy keeps it.
	 */
	readonly preparedAt: number;
	/** Local URL and history updates leave the original client loader inputs intact. */
	readonly loaderLocation: {
		readonly href: string;
		readonly historyState: unknown;
	};
	/** The records, so that the client loaders can run again over the same server answer. */
	readonly records: ReadonlyArray<RouteRecord>;
	readonly serverFailure: PageServerFailure | undefined;
	/** Authorized immediate transition packs returned for this route chain. */
	readonly immediatePacks: ReadonlyArray<ImmediatePack>;
	/** A reused layer keeps its original preparation time across visits. */
	readonly reusedLayerPreparedAt?: ReadonlyMap<number, number> | undefined;
};

export type PreparationOutcome =
	| { readonly kind: "invalidated-prefetch" }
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

type LoaderTarget = { readonly url: URL; readonly historyState: unknown };
type SharedRead = {
	readonly scope: Scope.Closeable;
	readonly destination: string;
	readonly generation: ClientCtx["generation"];
	readonly readSequence: number;
	readonly cacheWrite: RouteCacheWrite;
	readonly read: Effect.Effect<
		PageRead | { readonly kind: "invalidated-prefetch" }
	>;
};

/** A preparation in flight, with the Effect `Scope` that owns its work. */
export type Preparation = SharedRead & {
	readonly retarget: (target: LoaderTarget) => Preparation;
	readonly outcome: Effect.Effect<PreparationOutcome>;
	/** Resolves true when the page, its modules, and its client loader starts exist, and false if the preparation ends without them. */
	readonly ready: Effect.Effect<boolean>;
};

/** An immediate commit can take the read and each client loader independently. */
export type PrefetchWork = {
	readonly cacheWrite: RouteCacheWrite;
	owner: "preparation" | "immediate";
	readonly confirmation: Confirmation;
	readonly loaders: Map<number, RunningLoader>;
};

export function createPrefetchWork(): PrefetchWork {
	return {
		owner: "preparation",
		cacheWrite: createRouteCacheWrite(),
		confirmation: createConfirmation(),
		loaders: new Map(),
	};
}

type PrepareInput = LoaderTarget & {
	readonly requestKind: Extract<
		RequestKind,
		"nav" | "prefetch" | "revalidation"
	>;
	/** Whether client loaders may start before the server confirms the destination. */
	readonly mayPrestartLoaders: boolean;
	readonly prefetch?: PrefetchWork;
};

/** Starts a preparation with a child `Scope` under the application's `Scope`. */
export function startPreparation(
	ctx: ClientCtx,
	input: PrepareInput,
): Preparation {
	const scope = Scope.forkUnsafe(ctx.scope, "sequential");
	const readSequence = ++ctx.lastSequence;
	const generation = ctx.generation;
	const destination = readDestination(input.url);
	const cacheWrite = input.prefetch?.cacheWrite ?? createRouteCacheWrite();
	trackRouteCacheWrite(ctx, { scope, destination, cacheWrite });
	const fiber = ctx.runtime.forkInScope(
		scope,
		Effect.map(
			readPage(ctx, {
				url: input.url,
				requestKind: input.requestKind,
			}).pipe(
				Effect.catchDefect((cause) =>
					Effect.succeed({ kind: "failure", cause } as const),
				),
			),
			(result) => {
				if (
					result.kind === "payload" &&
					!acceptRouteRecords(cacheWrite, result.payload.routes)
				) {
					return { kind: "invalidated-prefetch" } as const;
				}
				return result;
			},
		),
	);
	const shared: SharedRead = {
		scope,
		readSequence,
		generation,
		destination,
		cacheWrite,
		read: fiber === undefined ? Effect.interrupt : Fiber.join(fiber),
	};
	return startLoaderPreparation(ctx, shared, input);
}

/** A fragment or history change can replace the client loaders while the server request continues. */
function startLoaderPreparation(
	ctx: ClientCtx,
	shared: SharedRead,
	input: PrepareInput,
): Preparation {
	const scope = Scope.forkUnsafe(shared.scope, "sequential");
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
		retarget(target) {
			if (
				target.url.href === input.url.href &&
				compareValuesForStructuralEquality({
					left: input.historyState,
					right: target.historyState,
				})
			) {
				return preparation;
			}
			closeScope(scope);
			return startLoaderPreparation(ctx, shared, {
				...target,
				requestKind: "nav",
				mayPrestartLoaders: true,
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
			input.prefetch?.loaders ?? new Map<number, RunningLoader>();
		const allowLayerCacheReuse =
			input.requestKind === "nav" || input.requestKind === "prefetch";
		const eligible = input.mayPrestartLoaders
			? ctx.immediatePacks.extendEligibleMatches(
					getCoreState(ctx).frame,
					url,
					ctx.loaders.findEligibleMatches(url),
				)
			: [];
		const demand = getFreshnessDemand(ctx.freshness);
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
				compareValuesForStructuralEquality({
					left: cached.data.loaderLocation,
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
						parentScope: scope,
						generation,
						onCleanupErrorFn: (cause) => {
							reportFailure(ctx, "client-output-cleanup", cause);
						},
					}),
				);
			}
		}
		const result = yield* input.shared.read;
		if (
			checkScopeClosed(scope) ||
			generation !== ctx.generation ||
			input.prefetch?.owner === "immediate"
		) {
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
		const { payload } = result;
		const stylesheets = yield* ctx.host.prepareStylesheets(
			payload.cssBundles,
		);
		ctx.host.preloadModules(payload.modulePreloadUrls);
		const completed = yield* completePages(ctx, {
			generation,
			scope,
			url,
			historyState: input.historyState,
			records: payload.routes,
			guaranteedPrefixLength: payload.guaranteedPrefixLength,
			serverFailure: payload.failure,
			prestarted,
			confirmation,
			views: undefined,
			stylesheetsReady: stylesheets.ready,
			allowLayerCacheReuse,
			prefetch: input.prefetch,
			onReady: () => input.markReady(true),
		});
		if (completed.kind !== "completed") {
			return completed;
		}
		return {
			kind: "prepared",
			destination,
			cacheWrite,
			entries: completed.entries,
			error: completed.error,
			head: payload.head,
			documentAttrs: payload.documentAttrs,
			stylesheets: stylesheets.stylesheets,
			readSequence,
			generation,
			preparedAt: ctx.runtime.monotonicTimeMillis(),
			loaderLocation: {
				href: url.href,
				historyState: input.historyState,
			},
			records: payload.routes,
			serverFailure: payload.failure,
			immediatePacks: payload.immediatePacks,
			reusedLayerPreparedAt: completed.reusedLayerPreparedAt,
		};
	});
}

type CompletedPages =
	| {
			readonly kind: "completed";
			readonly entries: ReadonlyArray<RouteEntry>;
			readonly error: FrameError | undefined;
			readonly reusedLayerPreparedAt:
				| ReadonlyMap<number, number>
				| undefined;
	  }
	| {
			readonly kind: "failure";
			readonly stage: "modules";
			readonly cause: unknown;
	  }
	| { readonly kind: "aborted" };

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
		readonly scope: Scope.Closeable;
		readonly url: URL;
		readonly historyState: unknown;
		readonly records: ReadonlyArray<RouteRecord>;
		readonly generation: ClientCtx["generation"];
		readonly guaranteedPrefixLength: number | undefined;
		readonly serverFailure: PageServerFailure | undefined;
		readonly prestarted: Map<number, RunningLoader>;
		readonly confirmation: Confirmation;
		readonly views:
			| ReadonlyArray<RendererNeutralViewDef | undefined>
			| undefined;
		readonly stylesheetsReady: Effect.Effect<void>;
		readonly allowLayerCacheReuse?: boolean;
		readonly prefetch?: PrefetchWork | undefined;
		readonly onReady?: () => void;
	},
): Effect.Effect<CompletedPages> {
	return Effect.gen(function* () {
		const { scope, records, prestarted } = input;
		// An immediate navigation can take the read during stylesheet
		// preparation. Only that owner may resolve the mounted shell snapshot.
		if (input.prefetch?.owner === "immediate") {
			return { kind: "aborted" };
		}
		// Interrupt excluded client loaders before waking the successful prefix.
		for (const [index, loader] of prestarted) {
			if (records[index]?.pattern !== loader.pattern) {
				closeScope(loader.scope);
				prestarted.delete(index);
			}
		}
		const matches = summarizeMatches(records, input.url.searchParams);
		input.confirmation.confirm({
			records,
			matches,
			failure: input.serverFailure,
		});
		const loaders = prestarted;
		const reusedLayers = new Map<number, CachedLayerData>();
		const sameServerAnswer = createLoaderInputCheck(records);
		const demand = getFreshnessDemand(ctx.freshness);
		let boundary = Number.POSITIVE_INFINITY;
		function lowerBoundary(index: number): void {
			if (input.prefetch?.owner === "immediate" || index >= boundary) {
				return;
			}
			boundary = index;
			for (const [other, loader] of loaders) {
				if (other > index) {
					closeScope(loader.scope);
				}
			}
		}
		for (const [index, loader] of prestarted) {
			ctx.runtime.forkInScope(
				scope,
				Effect.map(loader.outcome, (outcome) => {
					if (outcome.kind === "failure") {
						lowerBoundary(index);
					}
				}),
			);
		}
		/** Start a client loader when its module loads unless an earlier client loader failed or a fresh layer cache entry applies. */
		function startLearnedLoader(
			index: number,
			view: RendererNeutralViewDef | undefined,
		): void {
			const record = records[index];
			if (
				input.prefetch?.owner === "immediate" ||
				record === undefined ||
				view?.clientLoader === undefined ||
				loaders.has(index) ||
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
					compareValuesForStructuralEquality({
						left: cached.data.loaderLocation,
						right: {
							href: input.url.href,
							historyState: input.historyState,
						},
					}) &&
					sameServerAnswer(cached.data.loaderRecords)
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
			loaders.set(
				index,
				startClientLoader({
					runtime: ctx.runtime,
					view,
					positionIndex: index,
					href: input.url.href,
					historyState: input.historyState,
					matches,
					confirmation: input.confirmation,
					parentScope: scope,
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

		function resolveResident(
			record: RouteRecord,
		): RendererNeutralViewDef | undefined {
			return (
				ctx.immediatePacks.resolveResidentPackView(record.pattern) ??
				ctx.host.resolveResidentView?.({
					pattern: record.pattern,
					url: record.moduleUrl,
				})
			);
		}

		function loadPosition(
			record: RouteRecord,
			index: number,
		): Effect.Effect<
			Result.Result<RendererNeutralViewDef | undefined, ModuleLoadError>
		> {
			return Effect.gen(function* () {
				const url = record.moduleUrl;
				const resident = resolveResident(record);
				const result: Result.Result<
					RendererNeutralViewDef | undefined,
					ModuleLoadError
				> =
					resident !== undefined
						? Result.succeed(resident)
						: url === null
							? Result.succeed(undefined)
							: yield* Effect.result(
									loadView({
										url,
										pattern: record.pattern,
										loadModuleFn:
											ctx.options.loadModuleFn ??
											ctx.host.loadModule,
									}),
								);
				if (Result.isSuccess(result)) {
					startLearnedLoader(index, result.success);
				}
				return result;
			});
		}

		const residentViews: Array<RendererNeutralViewDef | undefined> =
			input.views === undefined
				? records.map((record) => resolveResident(record))
				: [];
		const needsModuleLoads =
			input.views === undefined &&
			records.some((record, index) => {
				return (
					record.moduleUrl !== null &&
					residentViews[index] === undefined
				);
			});
		let views: Array<RendererNeutralViewDef | undefined>;
		if (needsModuleLoads) {
			const loaded: ReadonlyArray<
				Result.Result<
					RendererNeutralViewDef | undefined,
					ModuleLoadError
				>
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
				startLearnedLoader(index, view);
				return view;
			});
			if (checkScopeClosed(scope)) {
				return { kind: "aborted" };
			}
		}
		if (
			input.serverFailure === undefined &&
			input.guaranteedPrefixLength !== undefined
		) {
			ctx.loaders.recordConfirmedChain({
				url: input.url,
				guaranteedPrefixLength: input.guaranteedPrefixLength,
				positions: records.map((record, index) => {
					return {
						record,
						view: views[index],
					};
				}),
			});
		}
		input.onReady?.();
		let loaderResults: ReadonlyArray<readonly [number, LoaderOutcome]>;
		if (loaders.size === 0) {
			yield* input.stylesheetsReady;
			loaderResults = [];
		} else {
			const [, settledLoaders] = yield* Effect.all(
				[
					input.stylesheetsReady,
					Effect.forEach(
						loaders,
						([index, loader]) => {
							return Effect.map(
								loader.outcome,
								(outcome) => [index, outcome] as const,
							);
						},
						{ concurrency: "unbounded" },
					),
				],
				{ concurrency: "unbounded" },
			);
			loaderResults = settledLoaders;
		}
		if (checkScopeClosed(scope)) {
			return { kind: "aborted" };
		}
		const outcomes = new Map(loaderResults);
		let loaderFailure: FrameError | undefined;
		for (const [index, outcome] of [...outcomes].sort(
			([left], [right]) => left - right,
		)) {
			if (outcome.kind === "failure") {
				loaderFailure = {
					positionIndex: index,
					pattern: records[index]?.pattern,
					error: toBrowserPageError({
						kind: "client-loader-failure",
						pattern: records[index]?.pattern ?? "",
						cause: outcome.cause,
					}),
				};
				reportFailure(ctx, "client-loader", outcome.cause);
				break;
			}
		}
		const successful =
			loaderFailure === undefined
				? records
				: records.slice(0, loaderFailure.positionIndex);
		const entries = successful.map((record, index): RouteEntry => {
			const view = views[index];
			const reused = reusedLayers.get(index);
			const outcome = outcomes.get(index);
			const loader = loaders.get(index);
			const loaderOpen =
				loader !== undefined && !checkScopeClosed(loader.scope);
			const hasReusedClient = reused !== undefined;
			const hasLoadedClient = outcome?.kind === "success" && loaderOpen;
			const rawClientOutput = hasReusedClient
				? reused.rawClientOutput
				: hasLoadedClient
					? outcome.value
					: undefined;
			const searchInput = matches[index]!.input;
			const rawServerOutput =
				record.loaderOutput.kind === "present"
					? record.loaderOutput.value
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
				? view?.clientLoader !== undefined &&
					(hasReusedClient || hasLoadedClient)
					? ({
							kind: "ready",
							data: rawClientOutput,
							revalidating: false,
						} satisfies LayerDataState<unknown>)
					: undefined
				: rawClientOutput;
			const layerResources: LayerResources = hasReusedClient
				? reused.layerResources
				: hasLoadedClient
					? loader.layerResources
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
				} as AnyPatternMatch,
				view,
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
				loaderFailure ?? serverError,
				loaderFailure === undefined
					? input.serverFailure?.errorView
					: records[loaderFailure.positionIndex]?.errorView,
			).pipe(Scope.provide(scope)),
			reusedLayerPreparedAt:
				reusedLayers.size > 0
					? new Map(
							Array.from(reusedLayers, ([index, layer]) => {
								return [index, layer.preparedAt] as const;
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
			scope: input.scope,
			url: input.url,
			historyState: input.historyState,
			records: input.prepared.records,
			generation: input.prepared.generation,
			guaranteedPrefixLength: undefined,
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
			reusedLayerPreparedAt: completed.reusedLayerPreparedAt,
			entries: completed.entries,
			error: completed.error,
			loaderLocation: {
				href: input.url.href,
				historyState: input.historyState,
			},
		};
	});
}

/** Prepares the page that the initial document already shows, from its bootstrap payload. */
export function prepareBootPage(
	ctx: ClientCtx,
	input: {
		readonly records: ReadonlyArray<RouteRecord>;
		readonly guaranteedPrefixLength: number;
		readonly serverFailure: PageServerFailure | undefined;
		readonly immediatePacks?: ReadonlyArray<ImmediatePack>;
		readonly url: URL;
		readonly historyState: unknown;
		readonly head: ReadonlyArray<HeadItem>;
		readonly documentAttrs: DocumentAttrs;
		readonly stylesheets: HostStylesheetSet;
		readonly scope: Scope.Closeable;
	},
): Effect.Effect<PreparationOutcome> {
	return Effect.gen(function* () {
		const readSequence = ++ctx.lastSequence;
		const generation = ctx.generation;
		const completed = yield* completePages(ctx, {
			generation,
			scope: input.scope,
			url: input.url,
			historyState: input.historyState,
			records: input.records,
			guaranteedPrefixLength: input.guaranteedPrefixLength,
			serverFailure: input.serverFailure,
			prestarted: new Map(),
			confirmation: createConfirmation(),
			views: undefined,
			stylesheetsReady: Effect.void,
		});
		if (completed.kind !== "completed") {
			return completed;
		}
		return {
			kind: "prepared",
			destination: readDestination(input.url),
			cacheWrite: { state: { kind: "received", records: input.records } },
			entries: completed.entries,
			error: completed.error,
			head: input.head,
			documentAttrs: input.documentAttrs,
			stylesheets: input.stylesheets,
			readSequence,
			generation,
			preparedAt: ctx.runtime.monotonicTimeMillis(),
			loaderLocation: {
				href: input.url.href,
				historyState: input.historyState,
			},
			records: input.records,
			serverFailure: input.serverFailure,
			immediatePacks: input.immediatePacks ?? [],
		};
	});
}
