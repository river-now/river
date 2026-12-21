import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import {
	createNestedValueMatcher,
	findNestedValueMatches,
} from "primitives-ts/path-matcher";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import {
	ASSET_REQUEST_PRIORITY,
	IMMEDIATE_PACK_PROTOCOL,
	TRANSITION_MODE_PROTOCOL,
} from "../protocol/contract.ts";
import { canonicalizeRequestPath, decodeMatch } from "../protocol/path.ts";
import type {
	ImmediatePack,
	ImmediatePackRoute,
	RouteRecord,
} from "../protocol/wire.ts";
import { readImmediatePackRoutes } from "../protocol/wire.ts";
import type { EligibleMatch, ClientLoaderInput } from "./client-loaders.ts";
import { parseClientLoaderInput } from "./client-loaders.ts";
import { retainMountedRecord } from "./coherence.ts";
import type { CommittedFrame, RouteEntry } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import { getFreshnessDemand } from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import { sameClientLoaderLocation } from "./history.ts";
import type { HostResidentImmediatePack, HostStylesheetSet } from "./host.ts";
import { EMPTY_HOST_STYLESHEETS } from "./host.ts";
import { createLayerResources } from "./layer-resources.ts";
import { selectModuleLoader, validateView } from "./modules.ts";
import type { PreparedPage } from "./prepare.ts";
import type { RouteTimeMillis } from "./route-cache.ts";
import {
	createClientLoaderInputCheck,
	findCachedLayer,
	createRouteCacheWrite,
	readRouteTimeMillis,
	readRouteWrite,
} from "./route-cache.ts";
import { canReuseMountedPage } from "./route-decisions.ts";
import { checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { readDestination } from "./targets.ts";
import { installClientEvent } from "./transitions.ts";
import type { LayerDataState } from "./types.ts";
import type { RuntimeViewDef } from "./views.ts";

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

type PackEntryState = (
	| {
			readonly kind: "loading";
			readonly scope: Scope.Closeable;
	  }
	| {
			readonly kind: "resident";
			readonly scope: Scope.Closeable;
			readonly matcher: PackMatcher;
			readonly views: ReadonlyMap<string, RuntimeViewDef>;
			readonly stylesheets: HostStylesheetSet;
	  }
) &
	(
		| { readonly source: "server"; readonly pack: ImmediatePack }
		| {
				readonly source: "host";
				readonly pack: Pick<
					ImmediatePack,
					"id" | "shellPattern" | "cssBundleUrls"
				>;
		  }
	);

/** Per-layer reconciliation instructions derived when an immediate transition matches. */
export type ImmediateLayerPlan = {
	readonly positionIndex: number;
	readonly route: ImmediatePackRoute;
	readonly view: RuntimeViewDef | undefined;
	readonly entry: RouteEntry;
	readonly record: RouteRecord;
	readonly needsServerReconciliation: boolean;
	readonly needsClientLoader: boolean;
	/** The renderer still holds the previous output while a new loader runs. */
	readonly refreshingClientOutput: boolean;
};

/** A local page and the work that can begin after it commits. */
export type ImmediateTransitionPlan = {
	/** The positions through the mounted shell retain their entire snapshot. */
	readonly mountedPrefixLength: number;
	readonly prepared: PreparedPage;
	readonly layers: ReadonlyArray<ImmediateLayerPlan>;
	readonly mandatoryServerCheck: boolean;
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
	readonly registerHostPack: (
		ctx: ClientCtx,
		hostPack: HostResidentImmediatePack,
		checkCurrentFn: () => boolean,
	) => void;
	/** Resolves an eligible destination locally once the pack and its styles are ready. */
	readonly matchImmediateTransition: (
		ctx: ClientCtx,
		input: {
			readonly frame: CommittedFrame;
			readonly url: URL;
			readonly historyState: unknown;
			readonly forceServerPreparation: boolean;
		},
	) =>
		| {
				readonly kind: "immediate";
				readonly plan: ImmediateTransitionPlan;
				/** Verify the selected resources immediately before taking ownership. */
				readonly checkCurrentFn: () => boolean;
		  }
		| { readonly kind: "server-check" }
		| undefined;
	/** Extend the learned prefix through the positions that a resident pack can match. */
	readonly extendEligibleMatches: (
		frame: CommittedFrame | undefined,
		url: URL,
		learned: ReadonlyArray<EligibleMatch>,
	) => ReadonlyArray<EligibleMatch>;
	/** Looks up a resident view already loaded inside a pack, if any. */
	readonly resolveResidentPackView: (
		pattern: string,
	) => RuntimeViewDef | undefined;
	/** Releases server packs when their layouts leave the page. */
	readonly releaseUnmounted: (frame: CommittedFrame) => void;
	/** Detaches every server pack now and returns the captured scopes' release. */
	readonly retire: () => () => void;
	/** Closes and clears all server-provided packs (called on session invalidation and build skew). */
	readonly clear: () => void;
};

function compilePackMatcher(
	routes: ReadonlyArray<ImmediatePackRoute>,
): Result.Result<PackMatcher, unknown> {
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
			if (leaf.pathGuards?.length) {
				const segments = canonicalPath.split("/").filter(Boolean);
				for (const [
					index,
					lengths,
					starts,
					ends,
					separator,
				] of leaf.pathGuards) {
					if (index === 0) {
						if ((lengths & (1 << segments.length)) !== 0) {
							return null;
						}
						continue;
					}
					const value = segments[index - 1];
					if (
						value === undefined ||
						(separator &&
							index === segments.length &&
							!canonicalPath.endsWith("/"))
					) {
						continue;
					}
					if (
						(lengths & (1 << value.length)) !== 0 &&
						(starts & (1 << value.charCodeAt(0))) !== 0 &&
						(ends & (1 << value.charCodeAt(value.length - 1))) !== 0
					) {
						return null;
					}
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

type InvalidPack = { readonly cause: unknown; readonly pattern?: string };

function validatePackViews(
	views: Readonly<Record<string, unknown>>,
	routes: ReadonlyArray<ImmediatePackRoute>,
): Result.Result<ReadonlyMap<string, RuntimeViewDef>, InvalidPack> {
	const validated = new Map<string, RuntimeViewDef>();
	for (const [pattern, candidate] of Object.entries(views)) {
		const result = validateView({ view: candidate, pattern });
		if (Result.isFailure(result)) {
			// Only a route declaration can supply a public diagnostic label.
			// Neither import errors nor keys invented by the view map can.
			return Result.fail({
				cause: result.failure,
				...(routes.some((route) => route.pattern === pattern)
					? { pattern }
					: {}),
			});
		}
		validated.set(pattern, result.success);
	}
	return Result.succeed(validated);
}

function reportPackFailure(ctx: ClientCtx, failure: InvalidPack) {
	reportFailure(
		ctx,
		failure.pattern === undefined
			? "immediate-pack"
			: { source: "immediate-pack", pattern: failure.pattern },
		failure.cause,
	);
}

function readPackModule(input: {
	readonly pack: ImmediatePack;
	readonly imported: unknown;
}): Result.Result<
	{
		readonly views: ReadonlyMap<string, RuntimeViewDef>;
		readonly matcher: PackMatcher;
	},
	InvalidPack
> {
	if (typeof input.imported !== "object" || input.imported === null) {
		return Result.fail({
			cause: `Immediate pack ${JSON.stringify(input.pack.id)} did not export a module namespace.`,
		});
	}
	const moduleNamespace = input.imported as Readonly<Record<string, unknown>>;
	const exportedViews =
		moduleNamespace[IMMEDIATE_PACK_PROTOCOL.viewsExportName];
	const routes = readImmediatePackRoutes(
		moduleNamespace[IMMEDIATE_PACK_PROTOCOL.routesExportName],
	);
	if (Result.isFailure(routes)) {
		return Result.fail({ cause: routes.failure });
	}
	const styled = routes.success.slice();
	for (const [position, viewStyles, errorStyles] of input.pack.styles ?? []) {
		const route = styled[position];
		if (!route || (!route.errorView && errorStyles.length !== 0)) {
			return Result.fail({
				cause: "The pack's stylesheet positions do not match its members.",
			});
		}
		function resolveStyle(index: number) {
			return input.pack.cssBundleUrls[index]!;
		}
		styled[position] = {
			...route,
			cssBundles: viewStyles.map(resolveStyle),
			...(route.errorView === undefined
				? {}
				: {
						errorView: {
							...route.errorView,
							cssBundles: errorStyles.map(resolveStyle),
						},
					}),
		};
	}
	const matcher = compilePackMatcher(styled);
	if (Result.isFailure(matcher)) {
		return Result.fail({ cause: matcher.failure });
	}
	if (typeof exportedViews !== "object" || exportedViews === null) {
		return Result.fail({
			cause: `Immediate pack ${JSON.stringify(input.pack.id)} did not export a ${IMMEDIATE_PACK_PROTOCOL.viewsExportName} map.`,
		});
	}
	const views = validatePackViews(
		exportedViews as Readonly<Record<string, unknown>>,
		styled,
	);
	if (Result.isFailure(views)) {
		return Result.fail(views.failure);
	}
	return Result.succeed({ views: views.success, matcher: matcher.success });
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
		(!entry.hasClientLoader || checkSettledOutput(entry.match.clientOutput))
	);
}

type MountedPosition = ClientLoaderInput & {
	readonly entry: RouteEntry;
	readonly record: RouteRecord;
};

type PackDestination = (
	| { readonly kind: "complete"; readonly serverCheck: boolean }
	| { readonly kind: "prefix" }
) & {
	readonly ancestors: ReadonlyArray<MountedPosition>;
	readonly entering: ReadonlyArray<DecodedPackRouteMatch & ClientLoaderInput>;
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
				propertyOrder: "compare",
				left: record.searchInput,
				right: serverInput,
			})
		) {
			return undefined;
		}
		entries.push(
			compareValuesForStructuralEquality({
				propertyOrder: "compare",
				left: entry.match.input,
				right: mergedInput,
			})
				? entry
				: {
						...entry,
						match: {
							...entry.match,
							input: mergedInput,
						} as AnyPatternMatch<RuntimeApp>,
					},
		);
	}
	return entries;
}

/** Failed positions and their descendants can have records even after their views unmount. */
function mountedShellIndex(
	frame: CommittedFrame,
	pack: Pick<ImmediatePack, "shellPattern">,
): number {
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

	function retire(): () => void {
		const previous = Array.from(serverPacks.values());
		serverPacks.clear();
		return () => {
			for (const state of previous) {
				closeScope(state.scope);
			}
		};
	}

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
						propertyOrder: "compare",
						left: record.splatValues,
						right: leaf.splatValues,
					}))
			) {
				return undefined;
			}
			const parsed = parseClientLoaderInput(record, input.params);
			if (Result.isFailure(parsed)) {
				return undefined;
			}
			ancestors.push({ entry, record, ...parsed.success });
		}
		const entering: Array<DecodedPackRouteMatch & ClientLoaderInput> = [];
		for (let index = start; index < matchedPackChain.length; index++) {
			const item = matchedPackChain[index]!;
			const parsed = parseClientLoaderInput(item.route, input.params);
			if (Result.isFailure(parsed)) {
				return { kind: "prefix", ancestors, entering };
			}
			entering.push({ ...item, ...parsed.success });
		}
		return {
			kind: "complete",
			ancestors,
			entering,
			serverCheck: leaf.route.serverCheck === true,
		};
	}

	return {
		registerServerPacks: (ctx, { generation, immediatePacks: packs }) => {
			const { host } = ctx;

			if (
				host.moduleDelivery === "bundled" ||
				ctx.decisions.lifecycle === "disposed"
			) {
				return;
			}
			function currentFrame() {
				const frame = getCoreState(ctx).frame;
				return ctx.decisions.lifecycle !== "disposed" &&
					ctx.generation === generation &&
					frame?.generation === generation &&
					frame.immediatePacks === packs
					? frame
					: undefined;
			}
			if (currentFrame() === undefined) {
				return;
			}
			const selected = new Set(packs.map((pack) => pack.id));
			for (const [id, state] of serverPacks) {
				if (!selected.has(id)) {
					serverPacks.delete(id);
					closeScope(state.scope);
					if (currentFrame() === undefined) {
						return;
					}
				}
			}
			for (const pack of packs) {
				// A subscriber can navigate again during frame publication.
				const frame = currentFrame();
				if (frame === undefined) {
					return;
				}
				if (mountedShellIndex(frame, pack) < 0) {
					continue;
				}
				const existing = serverPacks.get(pack.id);
				if (
					existing !== undefined &&
					compareValuesForStructuralEquality({
						left: { ...existing.pack, depUrls: pack.depUrls },
						right: pack,
					})
				) {
					continue;
				}
				if (existing !== undefined) {
					serverPacks.delete(pack.id);
					closeScope(existing.scope);
					if (
						currentFrame() === undefined ||
						serverPacks.has(pack.id)
					) {
						continue;
					}
				}
				const packScope = Scope.forkUnsafe(ctx.scope, "sequential");
				const loadingState: PackEntryState = {
					kind: "loading",
					source: "server",
					pack,
					scope: packScope,
				};
				serverPacks.set(pack.id, loadingState);

				// Load the pack module and prepare its CSS in the background
				// without triggering the global work indicator.
				const loadModule = selectModuleLoader(
					host,
					ctx.options.loadModuleFn,
				);
				ctx.runtime.forkInScope(
					packScope,
					Effect.gen(function* () {
						if (host.yieldToPage !== undefined) {
							yield* host.yieldToPage;
						}
						if (
							checkScopeClosed(packScope) ||
							serverPacks.get(pack.id) !== loadingState
						) {
							return;
						}
						host.preloadModules(pack.depUrls, {
							priority: ASSET_REQUEST_PRIORITY.low,
							...(ctx.options.loadModuleFn === undefined
								? { importUrl: pack.importUrl }
								: {}),
						});
						const stylesheetsTask =
							pack.cssBundleUrls.length === 0
								? Effect.succeed({
										stylesheets: EMPTY_HOST_STYLESHEETS,
										ready: Effect.void,
									})
								: Scope.provide(
										host.prepareStylesheets(
											pack.cssBundleUrls,
											ASSET_REQUEST_PRIORITY.low,
										),
										packScope,
									);
						const [imported, preparedCss] = yield* Effect.all(
							[
								Effect.tryPromise({
									try: () => loadModule(pack.importUrl),
									catch: (cause): InvalidPack => {
										return { cause };
									},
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
									serverPacks.delete(pack.id);
									closeScope(packScope);
									reportPackFailure(ctx, cause);
								}
							});
						}),
					),
				);
			}
		},

		registerHostPack: (ctx, hostPack, checkCurrentFn) => {
			function checkActive() {
				return (
					checkCurrentFn() && ctx.decisions.lifecycle !== "disposed"
				);
			}
			if (!checkActive()) {
				return;
			}
			const existing = hostPacks.get(hostPack.id);
			if (existing !== undefined) {
				hostPacks.delete(hostPack.id);
				closeScope(existing.scope);
				if (!checkActive()) {
					return;
				}
			}
			const declarations = readImmediatePackRoutes(hostPack.routes);
			if (Result.isFailure(declarations)) {
				reportPackFailure(ctx, { cause: declarations.failure });
				return;
			}
			const routes = declarations.success.map((route, index) => {
				return {
					...route,
					cssBundles:
						ctx.host.moduleDelivery === "bundled"
							? []
							: (hostPack.routes[index]!.cssBundles ?? []),
				};
			});
			const pack = {
				id: hostPack.id,
				shellPattern: hostPack.shellPattern,
				cssBundleUrls: [
					...new Set(
						routes.flatMap((route) => route.cssBundles ?? []),
					),
				],
			};
			const matcherResult = compilePackMatcher(routes);
			if (Result.isFailure(matcherResult)) {
				reportFailure(ctx, "pattern-matching", matcherResult.failure);
				return;
			}
			const checked = validatePackViews(hostPack.views, routes);
			if (Result.isFailure(checked)) {
				reportPackFailure(ctx, checked.failure);
				return;
			}
			if (!checkActive()) {
				return;
			}
			const views = checked.success;
			const packScope = Scope.forkUnsafe(ctx.scope, "sequential");
			if (
				ctx.host.moduleDelivery === "bundled" ||
				pack.cssBundleUrls.length === 0
			) {
				hostPacks.set(pack.id, {
					kind: "resident",
					source: "host",
					pack,
					scope: packScope,
					matcher: matcherResult.success,
					views,
					stylesheets: EMPTY_HOST_STYLESHEETS,
				});
				return;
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
		},

		matchImmediateTransition: (ctx, input) => {
			// Refreshing the entire page requires preparing the shell as well.
			if (
				input.frame.generation !== ctx.generation ||
				input.forceServerPreparation ||
				getFreshnessDemand(ctx.decisions.freshness)?.page.kind ===
					"awaiting"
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
				// A retained shell would carry its previous output into a new page.
				function canReuseShell(): boolean {
					return (
						getCoreState(ctx).frame === input.frame &&
						input.frame.generation === ctx.generation &&
						getFreshnessDemand(ctx.decisions.freshness)?.page
							.kind !== "awaiting" &&
						canReuseMountedPage({
							state: readRouteWrite(ctx, input.frame.cacheWrite),
							readSequence: input.frame.readSequence,
							firstReusableSequence:
								ctx.decisions.firstReusableSequence,
							retiredMountedRead:
								ctx.decisions.retiredMountedRead,
						})
					);
				}
				if (
					!canReuseShell() ||
					matched.ancestors.some(
						({ record }) => record.requiresServerRead === true,
					)
				) {
					return { kind: "server-check" };
				}
				const enteringSlice = matched.entering;
				const requiresServerRead = enteringSlice.some(
					({ route }) => route.requiresServerRead === true,
				);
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
				const records = matched.ancestors.map(({ record }) =>
					retainMountedRecord(ctx, input.frame, record),
				);
				const destination = readDestination(input.url);
				const clientLoaderLocation = {
					href: input.url.href,
					historyState: input.historyState,
				};
				const reusedLayerPreparedAtMillis = new Map<
					number,
					RouteTimeMillis
				>();
				// Determine the whole chain before reusing a client output. Any
				// server read can change the inputs of every entering loader.
				const candidates = enteringSlice.map((item, offset) => {
					const positionIndex = matched.ancestors.length + offset;

					const { serverInput, mergedInput } = item;
					const isLeaf = offset === enteringSlice.length - 1;
					const view = state.views.get(item.route.pattern);
					const hasServerLoader = item.route.hasServerLoader;
					const cached =
						requiresServerRead ||
						input.frame.coherence !== undefined
							? undefined
							: findCachedLayer(ctx, {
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
					const mountedRecord = input.frame.records[positionIndex];
					const existingRecord =
						mountedRecord === undefined
							? undefined
							: retainMountedRecord(
									ctx,
									input.frame,
									mountedRecord,
								);
					const keepMountedServer =
						!requiresServerRead &&
						hasServerLoader &&
						cached?.kind !== "fresh" &&
						!isLeaf &&
						positionIndex <
							(input.frame.error?.positionIndex ?? Infinity) &&
						existingEntry !== undefined &&
						existingRecord?.serverOutput.kind === "present" &&
						existingEntry.match.pattern === item.route.pattern &&
						checkSettledOutput(existingEntry.match.serverOutput) &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: existingEntry.match.params,
							right: item.params,
						}) &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: existingEntry.match.splatValues,
							right: item.splatValues,
						}) &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: existingRecord.searchInput,
							right: serverInput,
						});

					const record: RouteRecord = {
						...(keepMountedServer &&
						existingRecord.coherenceToken !== undefined
							? { coherenceToken: existingRecord.coherenceToken }
							: {}),
						pattern: item.route.pattern,
						params: item.params,
						splatValues: item.splatValues,
						searchShape: item.route.searchShape,
						searchInput: serverInput,
						clientOnlySearchShape: item.route.clientOnlySearchShape,
						cssBundles: item.route.cssBundles ?? [],
						...(item.route.errorView === undefined
							? {}
							: {
									errorView:
										ctx.host.moduleDelivery === "bundled"
											? {
													pattern:
														item.route.errorView
															.pattern,
												}
											: item.route.errorView,
								}),
						moduleUrl:
							state.source === "host"
								? null
								: state.pack.importUrl,
						transitionMode: TRANSITION_MODE_PROTOCOL.immediate,
						...(item.route.requiresServerRead === true
							? { requiresServerRead: true }
							: {}),
						hasServerLoader,
						serverOutput: keepMountedServer
							? existingRecord.serverOutput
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
							(!keepMountedServer ||
								input.frame.coherence !== undefined) &&
							cached?.kind !== "fresh",
					} as const;
				});
				const needsServerReconciliation = candidates.some(
					(layer) => layer.needsServerReconciliation,
				);
				// A mandatory check can settle optimistically only when an
				// entering server layer can expose its failure and retry. A
				// client-only member or a fully cached chain has no such layer.
				if (
					(matched.serverCheck ||
						(input.frame.coherence !== undefined &&
							matched.ancestors.some(
								({ record }) => record.hasServerLoader,
							))) &&
					!needsServerReconciliation
				) {
					return { kind: "server-check" };
				}
				function keepMountedTime(positionIndex: number): void {
					reusedLayerPreparedAtMillis.set(
						positionIndex,
						input.frame.reusedLayerPreparedAtMillis?.get(
							positionIndex,
						) ?? input.frame.preparedAtMillis,
					);
				}
				// The server can refresh the entering layers in place. The mounted
				// shell keeps its own data for any subsequent local transition.
				for (const [
					index,
					{ entry, record },
				] of matched.ancestors.entries()) {
					if (record.hasServerLoader || entry.hasClientLoader) {
						keepMountedTime(index);
					}
				}
				const sameServerAnswer = createClientLoaderInputCheck(records);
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
						cached?.data.clientLoaderInputRecords !== undefined &&
						sameServerAnswer(
							cached.data.clientLoaderInputRecords,
						) &&
						sameClientLoaderLocation({
							left: cached.data.clientLoaderLocation,
							right: clientLoaderLocation,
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
						: record.serverOutput.kind === "absent"
							? { kind: "pending" }
							: {
									kind: "ready",
									data: record.serverOutput.value,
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
						keepMountedTime(positionIndex);
					} else if (
						!needsServerReconciliation &&
						cached?.kind === "fresh" &&
						(reuseFresh || route.hasServerLoader)
					) {
						reusedLayerPreparedAtMillis.set(
							positionIndex,
							cached.data.preparedAtMillis,
						);
					}
					const layerResources =
						reuseFresh || displayCachedClient
							? cached.data.layerResources
							: createLayerResources({
									owner: input.frame.generation,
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
						} as AnyPatternMatch<RuntimeApp>,
						view,
						hasClientLoader,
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

				const readSequence = installClientEvent(ctx, {
					kind: "sequence",
				});
				const prepared: PreparedPage = {
					kind: "prepared",
					coherence: input.frame.coherence,
					assetBuildId: input.frame.assetBuildId,
					cacheWrite: createRouteCacheWrite(
						destination,
						readSequence,
						{
							kind: "received",
							patterns: records.map((record) => record.pattern),
						},
					),
					destination,
					entries,
					error: undefined,
					head: input.frame.head,
					documentAttrs: input.frame.documentAttrs,
					stylesheets: [
						...state.stylesheets,
						...input.frame.stylesheets,
					],
					readSequence,
					generation: input.frame.generation,
					preparedAtMillis: readRouteTimeMillis(ctx),
					clientLoaderLocation,
					records,
					serverFailure: undefined,
					immediatePacks: input.frame.immediatePacks,
					reusedLayerPreparedAtMillis:
						reusedLayerPreparedAtMillis.size > 0
							? reusedLayerPreparedAtMillis
							: undefined,
				};

				const plan: ImmediateTransitionPlan = {
					mandatoryServerCheck:
						matched.serverCheck || requiresServerRead,
					mountedPrefixLength: matched.ancestors.length,
					prepared,
					layers,
					needsServerReconciliation,
					needsClientLoaders: layers.some(
						(layer) => layer.needsClientLoader,
					),
				};
				// A clock, loader input getter, cache finalizer or navigation
				// listener can retire an earlier selection in this same turn.
				return {
					kind: "immediate",
					plan,
					checkCurrentFn: () => {
						const packs =
							state.source === "host" ? hostPacks : serverPacks;
						return (
							canReuseShell() &&
							packs.get(state.pack.id) === state &&
							candidates.every(({ cached }) => {
								return (
									cached === undefined ||
									ctx.decisions.routes.layers.get(cached.key)
										?.data === cached.data
								);
							})
						);
					},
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
			for (const state of hostPacks.values()) {
				if (state.kind !== "resident") {
					continue;
				}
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
				closeScope(state.scope);
			}
		},

		retire,
		clear: () => retire()(),
	};
}
