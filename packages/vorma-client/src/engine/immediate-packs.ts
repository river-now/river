import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import type { CompiledFlatPattern } from "primitives-ts/path-matcher";
import {
	compareMatchingPatterns,
	createFlatMatcher,
	findBestPattern,
	createNestedValueMatcher,
	findNestedValueMatches,
} from "primitives-ts/path-matcher";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import {
	IMMEDIATE_PACK_PROTOCOL,
	TRANSITION_MODE_PROTOCOL,
} from "../protocol/contract.ts";
import type { AnyPatternMatch } from "../protocol/generated-types.ts";
import { canonicalizeRequestPath, decodeMatch } from "../protocol/path.ts";
import type {
	ImmediatePack,
	ImmediatePackRoute,
	RouteRecord,
} from "../protocol/wire.ts";
import {
	readImmediatePackRoutes,
	readPackGetEndpoints,
} from "../protocol/wire.ts";
import type { EligibleMatch, LoaderInput } from "./client-loaders.ts";
import { parseLoaderInput } from "./client-loaders.ts";
import type { CommittedFrame, RouteEntry } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import { getFreshnessDemand } from "./freshness.ts";
import type { HostResidentImmediatePack, HostStylesheetSet } from "./host.ts";
import { EMPTY_HOST_STYLESHEETS } from "./host.ts";
import { createLayerResources } from "./layer-resources.ts";
import { validateViewTimingOptions } from "./modules.ts";
import type { PreparedPage } from "./prepare.ts";
import { createLoaderInputCheck, findCachedLayer } from "./route-cache.ts";
import { checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { readDestination } from "./targets.ts";
import type { LayerDataState } from "./types.ts";
import type { RendererNeutralViewDef } from "./views.ts";
import { checkRendererNeutralView } from "./views.ts";

type DecodedPackRouteMatch = {
	readonly route: ImmediatePackRoute;
	readonly params: Readonly<Record<string, string>>;
	readonly splatValues: ReadonlyArray<string>;
};

type PackMatcher = {
	readonly matchPath: (
		canonicalPath: string,
	) => ReadonlyArray<DecodedPackRouteMatch> | null;
};

type PackEntryState =
	| {
			readonly kind: "loading";
			readonly source: "server" | "host";
			readonly pack: ImmediatePack;
			readonly scope: Scope.Closeable;
	  }
	| {
			readonly kind: "resident";
			readonly source: "server" | "host";
			readonly pack: ImmediatePack;
			readonly scope: Scope.Closeable;
			readonly matcher: PackMatcher;
			readonly views: ReadonlyMap<string, RendererNeutralViewDef>;
			readonly stylesheets: HostStylesheetSet;
	  }
	| {
			readonly kind: "failed";
			readonly source: "server" | "host";
			readonly pack: ImmediatePack;
			readonly cause: unknown;
	  };

/** Per-layer reconciliation instructions derived when an immediate transition matches. */
export type ImmediateLayerPlan = {
	readonly positionIndex: number;
	readonly route: ImmediatePackRoute;
	readonly view: RendererNeutralViewDef | undefined;
	readonly entry: RouteEntry;
	readonly record: RouteRecord;
	readonly needsServerReconciliation: boolean;
	readonly needsClientLoader: boolean;
	/** The renderer still holds the previous output while a new loader runs. */
	readonly refreshingClientOutput: boolean;
};

/** Complete synchronous plan for committing an immediate transition at `t = 0 ms`. */
export type ImmediateTransitionPlan = {
	readonly packId: string;
	/** The positions through the mounted shell retain their entire snapshot. */
	readonly mountedPrefixLength: number;
	readonly prepared: PreparedPage;
	readonly layers: ReadonlyArray<ImmediateLayerPlan>;
	readonly needsServerReconciliation: boolean;
	readonly needsClientLoaders: boolean;
};

export type ImmediatePackRegistry = {
	/** Registers server-provided packs emitted on a committed bootstrap or navigation payload. */
	readonly registerServerPacks: (
		ctx: ClientCtx,
		source: Pick<PreparedPage, "generation" | "immediatePacks">,
	) => void;
	/** Registers host-supplied resident packs (for bundled mobile/desktop/in-memory hosts). */
	readonly registerHostPacks: (
		ctx: ClientCtx,
		packs: ReadonlyArray<HostResidentImmediatePack>,
	) => void;
	/** Attempts to build a synchronous `t = 0 ms` immediate transition plan for `url`. */
	readonly matchImmediateTransition: (
		ctx: ClientCtx,
		input: {
			readonly frame: CommittedFrame;
			readonly url: URL;
			readonly historyState: unknown;
			readonly forceServerPreparation: boolean;
		},
	) => ImmediateTransitionPlan | undefined;
	/** Extend the learned prefix through the positions that a resident pack can match. */
	readonly extendEligibleMatches: (
		frame: CommittedFrame | undefined,
		url: URL,
		learned: ReadonlyArray<EligibleMatch>,
	) => ReadonlyArray<EligibleMatch>;
	/** Looks up a resident view already loaded inside a pack, if any. */
	readonly resolveResidentPackView: (
		pattern: string,
	) => RendererNeutralViewDef | undefined;
	/** Releases server packs when their layouts leave the page. */
	readonly releaseUnmounted: (frame: CommittedFrame) => void;
	/** Closes and clears all server-provided packs (called on session invalidation and build skew). */
	readonly clear: () => void;
};

function compilePackMatcher(
	routes: ReadonlyArray<ImmediatePackRoute>,
	getEndpoints: ReadonlyArray<CompiledFlatPattern> | undefined,
): Result.Result<PackMatcher, unknown> {
	const gets = getEndpoints?.length
		? createFlatMatcher(getEndpoints)
		: undefined;
	if (gets !== undefined && Result.isFailure(gets)) {
		return Result.fail(gets.failure);
	}
	const compiled = createNestedValueMatcher(
		routes.map((route) => {
			return {
				pattern: route.compiledPattern,
				value: route,
			};
		}),
	);
	if (Result.isFailure(compiled)) {
		return Result.fail(compiled.failure);
	}
	return Result.succeed({
		matchPath: (canonicalPath) => {
			const matches = findNestedValueMatches(
				compiled.success,
				canonicalPath,
			);
			const leaf = matches?.at(-1)?.value;
			const resolution = leaf?.resolution;
			if (
				matches === undefined ||
				leaf === undefined ||
				(resolution !== IMMEDIATE_PACK_PROTOCOL.resolution.local &&
					resolution !==
						IMMEDIATE_PACK_PROTOCOL.resolution.strictSearch)
			) {
				return null;
			}
			if (gets !== undefined) {
				const endpoint = findBestPattern(gets.success, canonicalPath);
				if (
					endpoint !== undefined &&
					compareMatchingPatterns({
						left: endpoint,
						right: leaf.compiledPattern,
					}) <= 0
				) {
					return null;
				}
			}
			const decoded: Array<DecodedPackRouteMatch> = [];
			for (const match of matches) {
				const decodedMatch = decodeMatch(match);
				if (Result.isFailure(decodedMatch)) {
					return null;
				}
				decoded.push({
					route: match.value,
					params: decodedMatch.success.params,
					splatValues: decodedMatch.success.splatValues,
				});
			}
			return decoded;
		},
	});
}

function ownsSearchKey(
	route: Pick<ImmediatePackRoute, "clientOnlySearchShape" | "searchShape">,
	key: string,
): boolean {
	if (
		route.clientOnlySearchShape !== undefined &&
		Object.hasOwn(route.clientOnlySearchShape.fields, key)
	) {
		return true;
	}
	const shape = route.searchShape;
	if (shape === undefined) {
		return false;
	}
	return shape.kind === "object"
		? Object.hasOwn(shape.fields, key)
		: shape.key.values === undefined || shape.key.values.includes(key);
}

function readPackModule(input: {
	readonly pack: ImmediatePack;
	readonly imported: unknown;
}): Result.Result<
	{
		readonly views: ReadonlyMap<string, RendererNeutralViewDef>;
		readonly matcher: PackMatcher;
	},
	unknown
> {
	if (typeof input.imported !== "object" || input.imported === null) {
		return Result.fail(
			`Immediate pack ${JSON.stringify(input.pack.id)} did not export a module namespace.`,
		);
	}
	const ns = input.imported as Readonly<Record<string, unknown>>;
	const exportedViews = ns[IMMEDIATE_PACK_PROTOCOL.viewsExportName];
	const routes = readImmediatePackRoutes(
		ns[IMMEDIATE_PACK_PROTOCOL.routesExportName],
	);
	if (Result.isFailure(routes)) {
		return Result.fail(routes.failure);
	}
	const gets = readPackGetEndpoints(
		ns[IMMEDIATE_PACK_PROTOCOL.getEndpointsExportName],
	);
	if (Result.isFailure(gets)) {
		return Result.fail(gets.failure);
	}
	const matcher = compilePackMatcher(routes.success, gets.success);
	if (Result.isFailure(matcher)) {
		return Result.fail(matcher.failure);
	}
	if (typeof exportedViews !== "object" || exportedViews === null) {
		return Result.fail(
			`Immediate pack ${JSON.stringify(input.pack.id)} did not export a ${IMMEDIATE_PACK_PROTOCOL.viewsExportName} map.`,
		);
	}
	const rawMap = exportedViews as Readonly<Record<string, unknown>>;
	const validated = new Map<string, RendererNeutralViewDef>();
	for (const [pattern, candidate] of Object.entries(rawMap)) {
		if (!checkRendererNeutralView(candidate)) {
			return Result.fail(
				`Immediate pack ${JSON.stringify(input.pack.id)} exported an invalid view for ${JSON.stringify(pattern)}.`,
			);
		}
		const timing = validateViewTimingOptions({
			view: candidate,
			pattern,
		});
		if (Result.isFailure(timing)) {
			return Result.fail(timing.failure);
		}
		validated.set(pattern, timing.success);
	}
	return Result.succeed({ views: validated, matcher: matcher.success });
}

function checkSettledOutput(output: unknown): boolean {
	const state = output as LayerDataState<unknown> | undefined;
	return state?.kind === "ready" && !state.revalidating;
}

/** Pending work and retry callbacks belong to the previous reconciliation. */
function checkSettledLayer(entry: RouteEntry, record: RouteRecord): boolean {
	if (record.transitionMode !== TRANSITION_MODE_PROTOCOL.immediate) {
		return true;
	}
	return (
		(!record.hasServerLoader ||
			checkSettledOutput(entry.match.serverOutput)) &&
		(entry.view?.clientLoader === undefined ||
			checkSettledOutput(entry.match.clientOutput))
	);
}

type MountedPosition = LoaderInput & {
	readonly entry: RouteEntry;
	readonly record: RouteRecord;
};

type PackDestination = {
	readonly kind: "complete" | "prefix";
	readonly ancestors: ReadonlyArray<MountedPosition>;
	readonly entering: ReadonlyArray<DecodedPackRouteMatch & LoaderInput>;
};

/** Committing locally also requires settled ancestors with unchanged server inputs. */
function prepareAncestors(
	ancestors: ReadonlyArray<MountedPosition>,
): Array<RouteEntry> | undefined {
	const entries: Array<RouteEntry> = [];
	for (const { entry, record, serverInput, mergedInput } of ancestors) {
		if (
			!checkSettledLayer(entry, record) ||
			!compareValuesForStructuralEquality({
				left: record.searchInput,
				right: serverInput,
			})
		) {
			return undefined;
		}
		entries.push(
			compareValuesForStructuralEquality({
				left: entry.match.input,
				right: mergedInput,
			})
				? entry
				: {
						...entry,
						match: {
							...entry.match,
							input: mergedInput,
						} as AnyPatternMatch,
					},
		);
	}
	return entries;
}

/** Failed positions and their descendants can have records even after their views unmount. */
function mountedShellIndex(frame: CommittedFrame, pack: ImmediatePack): number {
	const end = frame.error?.positionIndex ?? frame.entries.length;
	for (let index = 0; index < end; index++) {
		if (frame.entries[index]?.match.pattern === pack.shellPattern) {
			return index;
		}
	}
	return -1;
}

/** Creates a per-client `ImmediatePackRegistry`. */
export function createImmediatePackRegistry(): ImmediatePackRegistry {
	const serverPacks = new Map<string, PackEntryState>();
	const hostPacks = new Map<string, PackEntryState>();

	function listResidentPacks(): ReadonlyArray<
		Extract<PackEntryState, { readonly kind: "resident" }>
	> {
		const resident: Array<
			Extract<PackEntryState, { readonly kind: "resident" }>
		> = [];
		for (const state of serverPacks.values()) {
			if (state.kind === "resident") {
				resident.push(state);
			}
		}
		for (const state of hostPacks.values()) {
			if (state.kind === "resident") {
				resident.push(state);
			}
		}
		return resident;
	}

	function matchPackAgainstFrame(input: {
		readonly state: Extract<PackEntryState, { readonly kind: "resident" }>;
		readonly frame: CommittedFrame | undefined;
		readonly canonicalPath: string;
		readonly params: URLSearchParams;
	}): PackDestination | undefined {
		const { state, frame, canonicalPath } = input;
		const matchedPackChain = state.matcher.matchPath(canonicalPath);
		if (matchedPackChain === null || matchedPackChain.length === 0) {
			return undefined;
		}
		const shellIndex =
			frame === undefined ? -1 : mountedShellIndex(frame, state.pack);
		if (
			matchedPackChain.at(-1)?.route.resolution ===
			IMMEDIATE_PACK_PROTOCOL.resolution.strictSearch
		) {
			for (const key of input.params.keys()) {
				if (
					!matchedPackChain.some((match) =>
						ownsSearchKey(match.route, key),
					) &&
					!frame?.records.some(
						(record, index) =>
							index <= shellIndex && ownsSearchKey(record, key),
					)
				) {
					return undefined;
				}
			}
		}
		const includesShell =
			matchedPackChain[0]?.route.pattern === state.pack.shellPattern;
		// Only a host pack that includes its shell can enter without a mounted shell.
		if (shellIndex < 0 && (state.source !== "host" || !includesShell)) {
			return undefined;
		}
		const start = shellIndex >= 0 && includesShell ? 1 : 0;
		const ancestors: Array<MountedPosition> = [];
		const leaf = matchedPackChain.at(-1)!;
		for (let index = 0; index <= shellIndex; index++) {
			const record = frame?.records[index];
			const entry = frame?.entries[index];
			if (
				record === undefined ||
				entry === undefined ||
				Object.entries(record.params).some(
					([name, value]) => leaf.params[name] !== value,
				) ||
				// A splat can itself be the destination, never an ancestor.
				(record.pattern === leaf.route.pattern &&
					!compareValuesForStructuralEquality({
						left: record.splatValues,
						right: leaf.splatValues,
					}))
			) {
				return undefined;
			}
			const parsed = parseLoaderInput(record, input.params);
			if (Result.isFailure(parsed)) {
				return undefined;
			}
			ancestors.push({ entry, record, ...parsed.success });
		}
		const entering: Array<DecodedPackRouteMatch & LoaderInput> = [];
		for (let index = start; index < matchedPackChain.length; index++) {
			const item = matchedPackChain[index]!;
			const parsed = parseLoaderInput(item.route, input.params);
			if (Result.isFailure(parsed)) {
				return { kind: "prefix", ancestors, entering };
			}
			entering.push({ ...item, ...parsed.success });
		}
		return { kind: "complete", ancestors, entering };
	}

	return {
		registerServerPacks: (ctx, { generation, immediatePacks: packs }) => {
			if (packs.length === 0 || checkScopeClosed(ctx.scope)) {
				return;
			}
			for (const pack of packs) {
				// A subscriber can navigate again during frame publication.
				const frame = getCoreState(ctx).frame;
				if (
					ctx.generation !== generation ||
					frame?.generation !== generation ||
					mountedShellIndex(frame, pack) < 0
				) {
					continue;
				}
				const existing = serverPacks.get(pack.id);
				if (
					existing !== undefined &&
					(existing.kind === "loading" ||
						existing.kind === "resident") &&
					existing.pack.importUrl === pack.importUrl
				) {
					continue;
				}
				if (
					existing !== undefined &&
					(existing.kind === "loading" ||
						existing.kind === "resident")
				) {
					closeScope(existing.scope);
				}
				const packScope = Scope.forkUnsafe(ctx.scope, "sequential");
				const loadingState: PackEntryState = {
					kind: "loading",
					source: "server",
					pack,
					scope: packScope,
				};
				serverPacks.set(pack.id, loadingState);

				if (pack.depUrls.length > 0) {
					ctx.host.preloadModules(pack.depUrls);
				}

				// Load the pack module and prepare its CSS in the background
				// without triggering the global work indicator.
				const loadModule =
					ctx.options.loadModuleFn ?? ctx.host.loadModule;
				ctx.runtime.forkInScope(
					packScope,
					Effect.gen(function* () {
						const stylesheetsTask =
							pack.cssBundleUrls.length === 0
								? Effect.succeed({
										stylesheets: EMPTY_HOST_STYLESHEETS,
										ready: Effect.void,
									})
								: Scope.provide(
										ctx.host.prepareStylesheets(
											pack.cssBundleUrls,
										),
										packScope,
									);
						const [imported, preparedCss] = yield* Effect.all(
							[
								Effect.tryPromise({
									try: () => loadModule(pack.importUrl),
									catch: (cause) => cause,
								}),
								stylesheetsTask,
							],
							{ concurrency: "unbounded" },
						);
						yield* preparedCss.ready;
						if (
							checkScopeClosed(packScope) ||
							serverPacks.get(pack.id) !== loadingState
						) {
							return;
						}
						const moduleResult = readPackModule({
							pack,
							imported,
						});
						if (Result.isFailure(moduleResult)) {
							return yield* Effect.fail(moduleResult.failure);
						}
						serverPacks.set(pack.id, {
							kind: "resident",
							source: "server",
							pack,
							scope: packScope,
							...moduleResult.success,
							stylesheets: preparedCss.stylesheets,
						});
					}).pipe(
						Effect.catch((cause) => {
							return Effect.sync(() => {
								if (serverPacks.get(pack.id) === loadingState) {
									serverPacks.set(pack.id, {
										kind: "failed",
										source: "server",
										pack,
										cause,
									});
									closeScope(packScope);
								}
							});
						}),
					),
				);
			}
		},

		registerHostPacks: (ctx, packs) => {
			if (packs.length === 0 || checkScopeClosed(ctx.scope)) {
				return;
			}
			for (const hostPack of packs) {
				const existing = hostPacks.get(hostPack.id);
				if (
					existing !== undefined &&
					(existing.kind === "loading" ||
						existing.kind === "resident")
				) {
					closeScope(existing.scope);
				}
				const pack: ImmediatePack = {
					id: hostPack.id,
					shellPattern: hostPack.shellPattern,
					importUrl: `host://immediate-pack/${hostPack.id}`,
					depUrls: [],
					cssBundleUrls: [
						...new Set(
							hostPack.routes.flatMap(
								(route) => route.cssBundles ?? [],
							),
						),
					],
				};
				const matcherResult = compilePackMatcher(
					hostPack.routes,
					hostPack.getEndpoints,
				);
				if (Result.isFailure(matcherResult)) {
					hostPacks.set(pack.id, {
						kind: "failed",
						source: "host",
						pack,
						cause: matcherResult.failure,
					});
					reportFailure(
						ctx,
						"pattern-matching",
						matcherResult.failure,
					);
					continue;
				}
				const views = new Map<string, RendererNeutralViewDef>();
				let invalidViewMsg: string | undefined;
				for (const [pattern, view] of Object.entries(hostPack.views)) {
					const timing = validateViewTimingOptions({ view, pattern });
					if (Result.isFailure(timing)) {
						invalidViewMsg = timing.failure;
						break;
					}
					views.set(pattern, timing.success);
				}
				if (invalidViewMsg !== undefined) {
					hostPacks.set(pack.id, {
						kind: "failed",
						source: "host",
						pack,
						cause: new Error(invalidViewMsg),
					});
					continue;
				}
				const packScope = Scope.forkUnsafe(ctx.scope, "sequential");
				if (pack.cssBundleUrls.length === 0) {
					hostPacks.set(pack.id, {
						kind: "resident",
						source: "host",
						pack,
						scope: packScope,
						matcher: matcherResult.success,
						views,
						stylesheets: EMPTY_HOST_STYLESHEETS,
					});
					continue;
				}
				const loadingState: PackEntryState = {
					kind: "loading",
					source: "host",
					pack,
					scope: packScope,
				};
				hostPacks.set(pack.id, loadingState);
				ctx.runtime.forkInScope(
					packScope,
					Scope.provide(
						ctx.host.prepareStylesheets(pack.cssBundleUrls),
						packScope,
					).pipe(
						Effect.flatMap((preparedCss) => {
							return Effect.as(preparedCss.ready, preparedCss);
						}),
						Effect.map((preparedCss) => {
							if (
								!checkScopeClosed(packScope) &&
								hostPacks.get(pack.id) === loadingState
							) {
								hostPacks.set(pack.id, {
									kind: "resident",
									source: "host",
									pack,
									scope: packScope,
									matcher: matcherResult.success,
									views,
									stylesheets: preparedCss.stylesheets,
								});
							}
						}),
					),
				);
			}
		},

		matchImmediateTransition: (ctx, input) => {
			// Refreshing the entire page requires preparing the shell as well.
			if (
				input.frame.generation !== ctx.generation ||
				input.forceServerPreparation ||
				getFreshnessDemand(ctx.freshness)?.page.kind === "awaiting"
			) {
				return undefined;
			}
			const canonical = canonicalizeRequestPath(input.url.pathname);
			if (Result.isFailure(canonical)) {
				return undefined;
			}
			const canonicalPath = canonical.success;
			for (const state of listResidentPacks()) {
				const matched = matchPackAgainstFrame({
					state,
					frame: input.frame,
					canonicalPath,
					params: input.url.searchParams,
				});
				if (matched?.kind !== "complete") {
					continue;
				}
				const enteringSlice = matched.entering;
				// An explicit local shell can itself win the match. Returning
				// from its child then retains only the settled mounted prefix.
				const enteringLeaf = enteringSlice.at(-1);
				if (
					enteringLeaf !== undefined &&
					!state.views.has(enteringLeaf.route.pattern)
				) {
					continue;
				}
				const entries = prepareAncestors(matched.ancestors);
				if (entries === undefined) {
					continue;
				}
				const records = matched.ancestors.map(({ record }) => record);
				const destination = readDestination(input.url);
				const loaderLocation = {
					href: input.url.href,
					historyState: input.historyState,
				};
				const reusedLayerPreparedAt = new Map<number, number>();
				// Determine the whole chain before reusing a client output. Any
				// server read can change the inputs of every entering loader.
				const candidates = enteringSlice.map((item, offset) => {
					const positionIndex = matched.ancestors.length + offset;

					const { serverInput, mergedInput } = item;
					const isLeaf = offset === enteringSlice.length - 1;
					const view = state.views.get(item.route.pattern);
					const hasServerLoader = item.route.hasServerLoader;
					const cached = findCachedLayer(ctx, {
						destination,
						pattern: item.route.pattern,
						params: item.params,
						splatValues: item.splatValues,
						searchInput: mergedInput,
					});
					// A sibling can keep the mounted server snapshot even if the
					// layout's client loader must read the new destination. Prefer
					// a fresh response for that destination when one exists.
					const existingEntry = input.frame.entries[positionIndex];
					const existingRecord = input.frame.records[positionIndex];
					const keepMountedServer =
						hasServerLoader &&
						cached?.kind !== "fresh" &&
						!isLeaf &&
						positionIndex <
							(input.frame.error?.positionIndex ?? Infinity) &&
						existingEntry !== undefined &&
						existingRecord?.loaderOutput.kind === "present" &&
						existingEntry.match.pattern === item.route.pattern &&
						checkSettledOutput(existingEntry.match.serverOutput) &&
						compareValuesForStructuralEquality({
							left: existingEntry.match.params,
							right: item.params,
						}) &&
						compareValuesForStructuralEquality({
							left: existingEntry.match.splatValues,
							right: item.splatValues,
						}) &&
						compareValuesForStructuralEquality({
							left: existingRecord.searchInput,
							right: serverInput,
						});

					const record: RouteRecord = {
						pattern: item.route.pattern,
						params: item.params,
						splatValues: item.splatValues,
						searchShape: item.route.searchShape,
						searchInput: serverInput,
						clientOnlySearchShape: item.route.clientOnlySearchShape,
						cssBundles: item.route.cssBundles ?? [],
						...(item.route.errorView === undefined
							? {}
							: { errorView: item.route.errorView }),
						moduleUrl: state.pack.importUrl,
						transitionMode: TRANSITION_MODE_PROTOCOL.immediate,
						hasServerLoader,
						loaderOutput: keepMountedServer
							? existingRecord.loaderOutput
							: hasServerLoader && cached !== undefined
								? {
										kind: "present",
										value: cached.data.rawServerOutput,
									}
								: { kind: "absent" },
					};

					records.push(record);
					return {
						positionIndex,
						keepMountedServer,
						route: item.route,
						view,
						cached,
						record,
						mergedInput,
						needsServerReconciliation:
							hasServerLoader &&
							!keepMountedServer &&
							cached?.kind !== "fresh",
					} as const;
				});
				const needsServerReconciliation = candidates.some(
					(layer) => layer.needsServerReconciliation,
				);
				const sameServerAnswer = createLoaderInputCheck(records);
				const layers: Array<ImmediateLayerPlan> = [];
				for (const candidate of candidates) {
					const {
						positionIndex,
						route,
						record,
						needsServerReconciliation: layerNeedsServer,
					} = candidate;
					const { view, cached, mergedInput, keepMountedServer } =
						candidate;
					const hasClientLoader = view?.clientLoader !== undefined;
					const displayCachedClient =
						hasClientLoader &&
						cached?.data.loaderRecords !== undefined &&
						sameServerAnswer(cached.data.loaderRecords) &&
						compareValuesForStructuralEquality({
							left: cached.data.loaderLocation,
							right: loaderLocation,
						});
					const layerNeedsClient =
						hasClientLoader &&
						(!displayCachedClient ||
							cached?.kind !== "fresh" ||
							needsServerReconciliation);
					const serverOutputState:
						| LayerDataState<unknown>
						| undefined = !route.hasServerLoader
						? undefined
						: record.loaderOutput.kind === "absent"
							? { kind: "pending" }
							: {
									kind: "ready",
									data: record.loaderOutput.value,
									revalidating: layerNeedsServer,
								};
					const clientOutputState:
						| LayerDataState<unknown>
						| undefined = !hasClientLoader
						? undefined
						: displayCachedClient
							? {
									kind: "ready",
									data: cached.data.rawClientOutput,
									revalidating: layerNeedsClient,
								}
							: { kind: "pending" };
					const reuseFresh =
						cached?.kind === "fresh" && !layerNeedsClient;
					if (keepMountedServer && !needsServerReconciliation) {
						reusedLayerPreparedAt.set(
							positionIndex,
							input.frame.reusedLayerPreparedAt?.get(
								positionIndex,
							) ?? input.frame.preparedAt,
						);
					} else if (
						reuseFresh ||
						(cached?.kind === "fresh" &&
							route.hasServerLoader &&
							!needsServerReconciliation)
					) {
						reusedLayerPreparedAt.set(
							positionIndex,
							cached.data.preparedAt,
						);
					}
					const layerResources =
						reuseFresh || displayCachedClient
							? cached.data.layerResources
							: createLayerResources({
									owner: ctx.generation,
									onCleanupErrorFn: (cause) => {
										reportFailure(
											ctx,
											"client-output-cleanup",
											cause,
										);
									},
								});
					const entry: RouteEntry = {
						match: {
							pattern: route.pattern,
							params: record.params,
							splatValues: record.splatValues,
							input: mergedInput,
							serverOutput: serverOutputState,
							clientOutput: clientOutputState,
						} as AnyPatternMatch,
						view,
						layerResources,
					};
					entries.push(entry);

					layers.push({
						positionIndex,
						route,
						view,
						entry,
						record,
						needsServerReconciliation: layerNeedsServer,
						needsClientLoader: layerNeedsClient,
						refreshingClientOutput:
							displayCachedClient && layerNeedsClient,
					});
				}

				const prepared: PreparedPage = {
					kind: "prepared",
					cacheWrite: { state: { kind: "received", records } },
					destination,
					entries,
					error: undefined,
					head: input.frame.head,
					documentAttrs: input.frame.documentAttrs,
					stylesheets: [
						...state.stylesheets,
						...input.frame.stylesheets,
					],
					readSequence: ++ctx.lastSequence,
					generation: ctx.generation,
					preparedAt: ctx.runtime.monotonicTimeMillis(),
					loaderLocation,
					records,
					serverFailure: undefined,
					immediatePacks: [],
					reusedLayerPreparedAt:
						reusedLayerPreparedAt.size > 0
							? reusedLayerPreparedAt
							: undefined,
				};

				return {
					packId: state.pack.id,
					mountedPrefixLength: matched.ancestors.length,
					prepared,
					layers,
					needsServerReconciliation,
					needsClientLoaders: layers.some(
						(layer) => layer.needsClientLoader,
					),
				};
			}
			return undefined;
		},

		extendEligibleMatches: (frame, url, learned) => {
			const canonical = canonicalizeRequestPath(url.pathname);
			if (Result.isFailure(canonical)) {
				return learned;
			}
			for (const state of listResidentPacks()) {
				const matched = matchPackAgainstFrame({
					state,
					frame,
					canonicalPath: canonical.success,
					params: url.searchParams,
				});
				if (matched === undefined) {
					continue;
				}
				const { ancestors, entering } = matched;
				if (learned.length >= ancestors.length + entering.length) {
					return learned;
				}
				// Never splice two different route chains together.
				if (
					learned.some(({ match }, index) => {
						const route =
							index < ancestors.length
								? ancestors[index]!.record
								: entering[index - ancestors.length]!.route;
						return match.pattern !== route.pattern;
					})
				) {
					continue;
				}
				// Include the mounted prefix in the match without starting extra shell loaders.
				const eligible = learned.slice();
				for (const { record, mergedInput } of ancestors.slice(
					eligible.length,
				)) {
					eligible.push({
						match: {
							pattern: record.pattern,
							params: record.params,
							splatValues: record.splatValues,
							input: mergedInput,
						},
						view: undefined,
					});
				}
				for (const {
					route,
					params,
					splatValues,
					mergedInput,
				} of entering.slice(eligible.length - ancestors.length)) {
					eligible.push({
						match: {
							pattern: route.pattern,
							params,
							splatValues,
							input: mergedInput,
						},
						view: state.views.get(route.pattern),
					});
				}
				return eligible;
			}
			return learned;
		},

		resolveResidentPackView: (pattern) => {
			for (const state of listResidentPacks()) {
				const found = state.views.get(pattern);
				if (found !== undefined) {
					return found;
				}
			}
			return undefined;
		},

		releaseUnmounted: (frame) => {
			for (const [id, state] of serverPacks) {
				if (mountedShellIndex(frame, state.pack) >= 0) {
					continue;
				}
				serverPacks.delete(id);
				if (state.kind !== "failed") {
					closeScope(state.scope);
				}
			}
		},

		clear: () => {
			const previous = Array.from(serverPacks.values());
			serverPacks.clear();
			for (const state of previous) {
				if (state.kind !== "failed") {
					closeScope(state.scope);
				}
			}
		},
	};
}
