import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import {
	compileNestedPattern,
	createIncrementalNestedValueMatcher,
} from "primitives-ts/path-matcher";
import { PATTERN_PROTOCOL } from "../protocol/contract.ts";
import {
	canonicalizeRequestPath,
	decodeMatch,
	encodeRoutePattern,
} from "../protocol/path.ts";
import type {
	SearchObjectShape,
	SearchShape,
	SearchParseError,
} from "../protocol/search.ts";
import { mergeSearchInput, parseSearch } from "../protocol/search.ts";
import type {
	PageServerFailure,
	RouteRecord,
	RouteRecordField,
} from "../protocol/wire.ts";
import { createClientCache } from "./client-cache.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { LayerResources } from "./layer-resources.ts";
import { createLayerResources } from "./layer-resources.ts";
import type { ClientGeneration } from "./resources.ts";
import type { ClientRuntime } from "./runtime.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import type { PatternMatchSummary, PreparedRoute } from "./types.ts";
import type { ClientLoaderCtx, RendererNeutralViewDef } from "./views.ts";

export const LOADER_CACHE_CAPACITY = 4_096;

type ClientLoaderPosition = {
	readonly pattern: string;
	readonly searchShape: SearchShape | undefined;
	readonly clientOnlySearchShape: SearchObjectShape | undefined;
	readonly view: RendererNeutralViewDef | undefined;
};

type ProvenMatch = ClientLoaderPosition & {
	readonly params: Readonly<Record<string, string>>;
	readonly splatValues: ReadonlyArray<string>;
};

type LearnedPosition = ClientLoaderPosition & {
	readonly paramNames: ReadonlyArray<string>;
};

export type EligibleMatch = {
	readonly match: PatternMatchSummary;
	readonly view: RendererNeutralViewDef | undefined;
};

export type ClientLoaderInput = {
	readonly serverInput: RouteRecordField;
	readonly mergedInput: unknown;
};

/** Parse the destination query even for positions that already have a mounted view. */
export function parseClientLoaderInput(
	route: Pick<RouteRecord, "searchShape" | "clientOnlySearchShape">,
	params: URLSearchParams,
): Result.Result<ClientLoaderInput, SearchParseError> {
	let serverInput: RouteRecordField = { kind: "absent" };
	if (route.searchShape !== undefined) {
		const parsed = parseSearch({ shape: route.searchShape, params });
		if (Result.isFailure(parsed)) {
			return Result.fail(parsed.failure);
		}
		serverInput = { kind: "present", value: parsed.success };
	}
	return Result.succeed({
		serverInput,
		mergedInput: mergeSearchInput({
			serverInput,
			clientOnlySearchShape: route.clientOnlySearchShape,
			params,
		}),
	});
}

export type ClientLoaderRegistry = {
	/** Record only complete successful server matches. */
	readonly recordConfirmedChain: (input: {
		readonly url: URL;
		readonly guaranteedPrefixLength: number;
		readonly positions: ReadonlyArray<{
			readonly record: RouteRecord;
			readonly view: RendererNeutralViewDef | undefined;
		}>;
	}) => void;
	/** Discards exact paths after session or client-data invalidation. */
	readonly clearConfirmedPaths: () => void;
	/** The proven chain prefix for `url`, with each position's search input parsed but not validated. */
	readonly findEligibleMatches: (url: URL) => ReadonlyArray<EligibleMatch>;
};

export function createClientLoaderRegistry(
	owner: Scope.Closeable,
	reportMatchingFailure: (cause: unknown) => void,
): ClientLoaderRegistry {
	const confirmedPaths = createClientCache<ReadonlyArray<ProvenMatch>>({
		owner,
		capacity: LOADER_CACHE_CAPACITY,
	});
	const matcher = createIncrementalNestedValueMatcher<string>();
	const learned = createClientCache<{
		readonly positions: ReadonlyArray<LearnedPosition>;
		readonly unregister: () => void;
	}>({
		owner,
		capacity: LOADER_CACHE_CAPACITY,
		onEvictFn: (entry) => entry.unregister(),
	});

	function proveChain(path: string): ReadonlyArray<ProvenMatch> {
		const confirmed = confirmedPaths.get(path);
		if (confirmed !== undefined) {
			return confirmed;
		}
		const leaf = matcher.matchPath(path)?.at(-1);
		if (leaf === undefined) {
			return [];
		}
		const rule = learned.get(leaf.value);
		if (rule === undefined) {
			return [];
		}
		const decoded = decodeMatch(leaf);
		if (Result.isFailure(decoded)) {
			return [];
		}
		const { params, splatValues } = decoded.success;
		// The server requires each descendant to use its ancestors' parameter
		// names. A layout sees only the parameters that it declares.
		return rule.positions.map(({ paramNames, ...position }) => {
			return {
				...position,
				params: Object.fromEntries(
					paramNames.map((name) => [name, params[name]!]),
				),
				splatValues: position.pattern === leaf.value ? splatValues : [],
			};
		});
	}

	return {
		recordConfirmedChain: ({ url, positions, guaranteedPrefixLength }) => {
			if (checkScopeClosed(owner)) {
				return;
			}
			const leaf = positions.at(-1)?.record.pattern;
			if (
				leaf === undefined ||
				leaf === PATTERN_PROTOCOL.notFoundPattern
			) {
				return;
			}
			// Keep only the ancestors needed to start a client loader. An exact
			// path earns a cache entry only if it enables an additional start.
			let lastClient = -1;
			let lastGuaranteed = -1;
			for (const [index, { view }] of positions.entries()) {
				if (view?.clientLoader !== undefined) {
					lastClient = index;
					if (index < guaranteedPrefixLength) {
						lastGuaranteed = index;
					}
				}
			}
			const exact = lastClient > lastGuaranteed;
			const learn =
				lastGuaranteed >= 0 && learned.get(leaf) === undefined;
			if (!learn && !exact) {
				return;
			}
			const path = canonicalizeRequestPath(url.pathname);
			if (Result.isFailure(path)) {
				return;
			}
			const chain = positions
				.slice(0, lastClient + 1)
				.map(({ record, view }) => {
					return {
						pattern: record.pattern,
						view,
						searchShape: record.searchShape,
						clientOnlySearchShape: record.clientOnlySearchShape,
						params: record.params,
						splatValues: record.splatValues,
					};
				});
			if (exact) {
				confirmedPaths.put(path.success, chain);
			}
			if (!learn) {
				return;
			}
			const compiled = Result.flatMap(
				encodeRoutePattern(leaf),
				(pattern) => {
					return compileNestedPattern({
						pattern,
						language: {
							kind: "nested",
							dynamicParamPrefix:
								PATTERN_PROTOCOL.dynamicParamPrefix,
							splatSegment: PATTERN_PROTOCOL.splatSegment,
							explicitIndexSegment: PATTERN_PROTOCOL.indexSegment,
						},
					});
				},
			);
			if (Result.isFailure(compiled)) {
				reportMatchingFailure(compiled.failure);
				return;
			}
			const added = matcher.register({
				pattern: compiled.success,
				value: leaf,
			});
			if (Result.isFailure(added)) {
				reportMatchingFailure(added.failure);
				return;
			}
			learned.put(leaf, {
				unregister: added.success,
				positions: chain
					.slice(0, lastGuaranteed + 1)
					.map(
						({
							params,
							splatValues: _splatValues,
							...position
						}) => {
							return {
								...position,
								paramNames: Object.keys(params),
							};
						},
					),
			});
		},
		clearConfirmedPaths: confirmedPaths.clear,
		findEligibleMatches: (url) => {
			const path = canonicalizeRequestPath(url.pathname);
			if (Result.isFailure(path)) {
				return [];
			}
			const eligible: Array<EligibleMatch> = [];
			for (const match of proveChain(path.success)) {
				const parsed = parseClientLoaderInput(match, url.searchParams);
				if (Result.isFailure(parsed)) {
					break;
				}
				eligible.push({
					match: {
						pattern: match.pattern,
						params: match.params,
						splatValues: match.splatValues,
						input: parsed.success.mergedInput,
					},
					view: match.view,
				});
			}
			return eligible;
		},
	};
}

type Resolution = {
	readonly records: ReadonlyArray<RouteRecord>;
	readonly route: PreparedRoute;
};

/** Resolve from one page response or the local plan, independently of client loader completion. */
export type Confirmation = {
	readonly resolved: Resolution | undefined;
	readonly records: Effect.Effect<ReadonlyArray<RouteRecord>>;
	readonly preparedRoute: Effect.Effect<PreparedRoute>;
	readonly confirm: (input: {
		readonly records: ReadonlyArray<RouteRecord>;
		readonly matches: ReadonlyArray<PatternMatchSummary>;
		readonly failure: PageServerFailure | undefined;
	}) => void;
};

export function createConfirmation(): Confirmation {
	const result = Deferred.makeUnsafe<Resolution>();
	const resolution = Deferred.await(result);
	return {
		get resolved() {
			return Deferred.isDoneUnsafe(result)
				? Effect.runSync(resolution)
				: undefined;
		},
		records: Effect.map(resolution, (value) => value.records),
		preparedRoute: Effect.map(resolution, (value) => value.route),
		confirm: ({ records, matches, failure }) => {
			const route: PreparedRoute =
				failure === undefined
					? { kind: "complete", matches }
					: { kind: "failed", prefix: matches };
			Deferred.doneUnsafe(result, Effect.succeed({ records, route }));
		},
	};
}

export function summarizeMatches(
	records: ReadonlyArray<RouteRecord>,
	params: URLSearchParams,
): ReadonlyArray<PatternMatchSummary> {
	return records.map((record) => {
		return {
			pattern: record.pattern,
			params: record.params,
			splatValues: record.splatValues,
			input: mergeSearchInput({
				serverInput: record.searchInput,
				clientOnlySearchShape: record.clientOnlySearchShape,
				params,
			}),
		};
	});
}

export type ClientLoaderOutcome =
	| { readonly kind: "success"; readonly value: unknown }
	| { readonly kind: "failure"; readonly cause: unknown }
	/** Vorma cancelled this client loader before it produced an answer. */
	| { readonly kind: "no-result" };

export type RunningClientLoader = {
	readonly positionIndex: number;
	readonly pattern: string;
	readonly scope: Scope.Closeable;
	readonly outcome: Effect.Effect<ClientLoaderOutcome>;
	readonly layerResources: LayerResources;
};

/** Interrupt client work with the preparation. The layer scope can outlive it. */
export function startClientLoader(input: {
	readonly runtime: ClientRuntime;
	readonly view: RendererNeutralViewDef;
	readonly positionIndex: number;
	readonly href: string;
	readonly historyState: unknown;
	readonly matches: ReadonlyArray<PatternMatchSummary>;
	readonly confirmation: Confirmation;
	readonly parentScope: Scope.Closeable;
	readonly generation: ClientGeneration;
	readonly layerResources?: LayerResources | undefined;
	readonly onCleanupErrorFn: (cause: unknown) => void;
	readonly onFailureFn?: () => void;
}): RunningClientLoader {
	const scope = Scope.forkUnsafe(input.parentScope, "sequential");
	const layerResources =
		input.layerResources ??
		createLayerResources({
			preparationScope: scope,
			owner: input.generation,
			onCleanupErrorFn: input.onCleanupErrorFn,
		});
	if (input.layerResources !== undefined) {
		const releasePreparation = layerResources.retain();
		if (releasePreparation !== undefined) {
			addSyncFinalizer(scope, releasePreparation, input.onCleanupErrorFn);
		}
	}
	const { matches, positionIndex, confirmation } = input;
	const match = matches[positionIndex]!;
	const recordsEffect = confirmation.records;
	let ancestors: ReadonlyArray<PatternMatchSummary> | undefined;
	const clientLoaderCtx = {
		href: input.href,
		historyState: input.historyState,
		pattern: match.pattern,
		params: match.params,
		splatValues: match.splatValues,
		input: match.input,
		get ancestors() {
			return (ancestors ??= matches.slice(0, positionIndex));
		},
		preparedRoute: confirmation.preparedRoute,
		retainResource: layerResources.retainResource,
		serverOutput: Effect.flatMap(recordsEffect, (records) => {
			const record = records[positionIndex];
			// A position that the server did not confirm is interrupted by reconciliation.
			if (record?.pattern !== match.pattern) {
				return Effect.never;
			}
			return Effect.succeed(
				record.serverOutput.kind === "present"
					? record.serverOutput.value
					: undefined,
			);
		}),
		getServerOutput: (pattern: string) => {
			return Effect.map(recordsEffect, (records) => {
				const record = records.find((candidate) => {
					return candidate.pattern === pattern;
				});
				return record?.serverOutput.kind === "present"
					? Option.some(record.serverOutput.value)
					: Option.none();
			});
		},
	} as ClientLoaderCtx<RuntimeApp>;
	const { clientLoader } = input.view;
	const settled = Deferred.makeUnsafe<ClientLoaderOutcome>();
	let settledWithExplicitOutcome = false;
	addSyncFinalizer(scope, () => {
		if (!settledWithExplicitOutcome) {
			Deferred.doneUnsafe(settled, Effect.succeed({ kind: "no-result" }));
		}
	});
	if (clientLoader === undefined) {
		settledWithExplicitOutcome = true;
		Deferred.doneUnsafe(settled, Effect.succeed({ kind: "no-result" }));
	} else {
		input.runtime.forkInScope(
			scope,
			Effect.suspend(() => {
				return Scope.provide(layerResources.scope)(
					clientLoader(clientLoaderCtx),
				);
			}),
			{
				onExit: (exit) => {
					if (Exit.isSuccess(exit)) {
						settledWithExplicitOutcome = true;
						Deferred.doneUnsafe(
							settled,
							Effect.succeed({
								kind: "success",
								value: exit.value,
							}),
						);
						return;
					}
					// Vorma closes the scope to cancel work. An interrupted
					// dependency can also interrupt a client loader that the
					// page still needs. Report that failure to the page.
					if (checkScopeClosed(scope)) {
						return;
					}
					settledWithExplicitOutcome = true;
					closeScope(scope, input.onCleanupErrorFn);
					input.onFailureFn?.();
					Deferred.doneUnsafe(
						settled,
						Effect.succeed({
							kind: "failure",
							cause: Cause.squash(exit.cause),
						}),
					);
				},
			},
		);
	}
	return {
		positionIndex: input.positionIndex,
		pattern: match.pattern,
		scope,
		outcome: Deferred.await(settled),
		layerResources,
	};
}
