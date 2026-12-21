import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { installInChildScope } from "primitives-ts/__internal";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import type {
	BootstrapPayload,
	ErrorViewReference,
	ImmediatePack,
} from "../protocol/wire.ts";
import { readBootstrapPayload, readFailurePosition } from "../protocol/wire.ts";
import { recordBootMetadata, settleBoot } from "./boot-metadata.ts";
import {
	commitFrame,
	commitMountedFrame,
	requestFrameConfirmation,
} from "./commit.ts";
import type { ClientCtx } from "./ctx.ts";
import { ClientBootError } from "./errors.ts";
import { reportFailure } from "./events.ts";
import { sameHistoryLocation } from "./history.ts";
import { EMPTY_HOST_STYLESHEETS, runHostEffect } from "./host.ts";
import type {
	HostHistoryEntry,
	HostScrollTarget,
	HostResidentImmediatePack,
	HostStylesheetSet,
} from "./host.ts";
import { handleTraversal, handleTraversalReturnSettled } from "./nav.ts";
import {
	requestDocumentLoad,
	recallEntryScroll,
	rememberDepartureScroll,
} from "./navigation-host.ts";
import type { PreparationOutcome, PreparedPage } from "./prepare.ts";
import { prepareFullPage, startPreparation } from "./prepare.ts";
import { hostCommitInProgress } from "./presentation.ts";
import { pageForHost } from "./read-page.ts";
import { mountRenderer } from "./renderer-ownership.ts";
import {
	checkRevalidationOptions,
	handleFocusRevalidation,
	registerRevalidationDemand,
} from "./revalidation.ts";
import {
	retainCommittedFrameOutputs,
	retireRouteReads,
	consumeRouteCacheWrite,
} from "./route-cache.ts";
import {
	addSyncFinalizer,
	checkScopeClosed,
	closeScope,
	MAX_TIMER_MILLIS,
} from "./runtime.ts";
import { getCoreState, notifyObserver } from "./state.ts";
import { readDestination, resolveHttpRedirectUrl } from "./targets.ts";
import { activeThemeAtom, THEME_ENABLED } from "./theme.ts";
import { installClientEvent } from "./transitions.ts";
import { startWorkIndicator } from "./work-indicator.ts";

/*
Boot reads initial bootstrap data from the active `NavigationHost`, prepares
the first page, commits it, mounts the renderer, and attaches scoped host
runtime hooks and event listeners.
*/

const MAX_BOOT_TRAVERSAL_RETRIES = 5;

function remapBundles<
	T extends { readonly cssBundles?: ReadonlyArray<string> },
>(input: T, replacements: ReadonlyMap<string, string>): T {
	if (!input.cssBundles?.some((path) => replacements.has(path))) {
		return input;
	}
	return {
		...input,
		cssBundles: input.cssBundles.map(
			(path) => replacements.get(path) ?? path,
		),
	};
}

function remapErrorStyles<
	T extends { readonly errorView?: ErrorViewReference },
>(input: T, replacements: ReadonlyMap<string, string>): T {
	if (!input.errorView) {
		return input;
	}
	const errorView = remapBundles(input.errorView, replacements);
	return errorView === input.errorView ? input : { ...input, errorView };
}

function remapPacks(
	packs: ReadonlyArray<ImmediatePack>,
	replacements: ReadonlyMap<string, string>,
) {
	// Pack styles reference positions in this array. Converging URLs must
	// retain their ordinals even though they use a single link.
	return packs.map((pack) => {
		return {
			...pack,
			cssBundleUrls: pack.cssBundleUrls.map(
				(path) => replacements.get(path) ?? path,
			),
		};
	});
}

// Boots can admit the same payload before either completes. Its URL
// references belong to each admission, even if another boot has already
// consumed the document's data element by the time the host attaches.
function collectBootstrapStylesheets(
	payload: BootstrapPayload,
): ReadonlyArray<string> {
	return [
		...payload.immediatePacks.flatMap((pack) => pack.cssBundleUrls),
		...payload.routes.flatMap((record) => {
			return [
				...(record.cssBundles ?? []),
				...(record.errorView?.cssBundles ?? []),
			];
		}),
		...(payload.failure?.errorView?.cssBundles ?? []),
	];
}

function remapHostPacks(
	packs: ReadonlyArray<HostResidentImmediatePack>,
	replacements: ReadonlyMap<string, string>,
) {
	return packs.map((pack) => {
		const routes = pack.routes.map((route) => {
			return remapErrorStyles(
				remapBundles(route, replacements),
				replacements,
			);
		});
		return routes.some((route, index) => route !== pack.routes[index])
			? { ...pack, routes }
			: pack;
	});
}

/** The first page's scroll: the entry's remembered position, else its hash. */
function selectFirstScroll(
	ctx: ClientCtx,
	key: string | undefined,
	url: URL,
): HostScrollTarget | undefined {
	const remembered = recallEntryScroll(ctx, key);
	if (remembered !== undefined) {
		return remembered;
	}
	return url.hash === ""
		? undefined
		: { hash: url.hash, scrollToTopIfMissing: false };
}

function failBoot(
	ctx: ClientCtx,
	cause: unknown,
	msg: string,
): Effect.Effect<never, ClientBootError> {
	return Effect.gen(function* () {
		settleBoot(ctx, false);
		if (getCoreState(ctx).lifecycle === "disposed") {
			return yield* Effect.fail(
				new ClientBootError({
					reason: "disposed",
					msg: "The client was disposed during boot.",
					cause,
				}),
			);
		}
		reportFailure(ctx, "boot", cause);
		return yield* Effect.fail(
			new ClientBootError({ reason: "failure", msg, cause }),
		);
	});
}

export type AdmittedBootstrap = {
	readonly payload: BootstrapPayload;
	readonly disposeFn: (() => void) | undefined;
};

/** Read exactly once before constructing application services or loading any
 * views. A server payload cannot choose the contract for this client. */
export function admitBootstrap(
	ctx: ClientCtx,
): Effect.Effect<AdmittedBootstrap, ClientBootError> {
	return Effect.gen(function* () {
		const bootstrap = ctx.host.readBootstrapData();
		if (bootstrap.kind === "missing") {
			return yield* failBoot(ctx, bootstrap.cause, bootstrap.msg);
		}
		let payload: BootstrapPayload;
		if (bootstrap.kind === "parsed") {
			payload = bootstrap.payload;
			if (payload.failure !== undefined) {
				const index = readFailurePosition(
					payload.failure.positionIndex,
					payload.routes,
				);
				if (Result.isFailure(index)) {
					return yield* failBoot(
						ctx,
						index.failure,
						"The bootstrap failure does not follow the successful routes.",
					);
				}
			}
		} else {
			const parsed = Result.try(
				() => JSON.parse(bootstrap.text) as unknown,
			);
			if (Result.isFailure(parsed)) {
				return yield* failBoot(
					ctx,
					parsed.failure,
					"The bootstrap data is not JSON.",
				);
			}
			const validated = readBootstrapPayload(parsed.success);
			if (Result.isFailure(validated)) {
				return yield* failBoot(
					ctx,
					validated.failure,
					"The bootstrap data is not Vorma's.",
				);
			}
			payload = validated.success;
		}

		const expected = ctx.clientContract;
		if (
			ctx.host.moduleDelivery === "bundled" &&
			ctx.options.loadModuleFn !== undefined
		) {
			const msg = "A bundled host cannot use a browser module loader.";
			return yield* failBoot(ctx, new Error(msg), msg);
		}
		if (
			expected.protocolVersion !== HTTP_PROTOCOL.version ||
			payload.protocolVersion !== expected.protocolVersion ||
			payload.contractVersion !== expected.contractVersion ||
			!payload.runtimeVersion ||
			payload.runtimeVersion === HTTP_PROTOCOL.bundledRuntime
		) {
			return yield* failBoot(
				ctx,
				{
					expected,
					protocolVersion: payload.protocolVersion,
					contractVersion: payload.contractVersion,
				},
				"The initial server response is incompatible with this client.",
			);
		}
		recordBootMetadata(ctx, {
			...expected,
			clientBuildId: payload.clientBuildId,
			runtimeVersion:
				ctx.host.moduleDelivery === "bundled"
					? HTTP_PROTOCOL.bundledRuntime
					: payload.runtimeVersion,
		});
		return {
			payload: pageForHost(ctx, payload),
			disposeFn: bootstrap.disposeFn,
		};
	});
}

function disposedDuringBoot(
	ctx: ClientCtx,
): Effect.Effect<never, ClientBootError> {
	settleBoot(ctx, false);
	return Effect.fail(
		new ClientBootError({
			reason: "disposed",
			msg: "The client was disposed during boot.",
			cause: new Error("The client was disposed during boot."),
		}),
	);
}

export function bootClient(
	ctx: ClientCtx,
	admitted?: AdmittedBootstrap,
): Effect.Effect<void, ClientBootError> {
	return Effect.gen(function* () {
		const mountTarget = ctx.host.resolveMountTarget(
			ctx.options.mountTarget,
		);

		if (Result.isFailure(mountTarget)) {
			return yield* failBoot(
				ctx,
				mountTarget.failure.cause,
				mountTarget.failure.msg,
			);
		}
		const bootstrap = admitted ?? (yield* admitBootstrap(ctx));
		let payload = bootstrap.payload;
		let initialCss: HostStylesheetSet | undefined;
		let hasOutdatedBootstrapStyles = false;
		let hostPacks = ctx.host.residentImmediatePacks ?? [];
		function registerHostPacks(
			declarations: ReadonlyArray<HostResidentImmediatePack>,
			previous: ReadonlyArray<HostResidentImmediatePack>,
		) {
			for (const [index, pack] of declarations.entries()) {
				if (pack !== previous[index]) {
					ctx.immediatePacks.registerHostPack(
						ctx,
						pack,
						() => hostPacks[index] === pack,
					);
				}
			}
		}
		const installTheme = THEME_ENABLED ? ctx.host.installTheme : undefined;
		if (installTheme !== undefined) {
			// Mounted views can still read the theme while the renderer unmounts.
			// Roll back partial publication if installation fails.
			const installation = installInChildScope((themeScope) => {
				addSyncFinalizer(themeScope, () => {
					notifyObserver(ctx, () =>
						ctx.registry.set(activeThemeAtom, undefined),
					);
				});
				return installTheme.call(ctx.host, {
					onChangeFn: (theme) => {
						if (!checkScopeClosed(themeScope)) {
							notifyObserver(ctx, () =>
								ctx.registry.set(activeThemeAtom, theme),
							);
						}
					},
					onStorageErrorFn: (error) => {
						reportFailure(
							ctx,
							{ source: "theme", operation: "storage" },
							error,
						);
					},
				});
			});
			const installed = yield* Scope.provide(
				Effect.result(installation),
				ctx.generation.documentScope,
			);
			if (Result.isFailure(installed)) {
				reportFailure(
					ctx,
					{ source: "theme", operation: "install" },
					installed.failure,
				);
			}
		}
		// A dev signal can arrive after the old response but before a dynamic
		// import or stylesheet settles. Retire its owners before accepting URLs
		// from the new graph. Endpoint operations have independent lifetimes.
		function checkReadyForAssetUpdate(): boolean {
			const { lifecycle } = getCoreState(ctx);
			if (lifecycle === "ready") {
				return true;
			}
			// A change before the first commit can invalidate the bootstrap itself.
			// The fresh document names the announced revision, so it cannot replay it.
			if (lifecycle !== "disposed") {
				const reloaded = requestDocumentLoad(ctx, {
					load: { kind: "reload" },
				});
				if (Result.isFailure(reloaded)) {
					reportFailure(ctx, "boot", reloaded.failure.cause);
				}
			}
			return false;
		}
		function refreshAssets(): void {
			if (!checkReadyForAssetUpdate()) {
				return;
			}
			const releasePacks = ctx.immediatePacks.retire();
			ctx.clientLoaderRegistry.clearDeployment();
			registerRevalidationDemand(ctx, {
				immediate: false,
				skipWorkIndicator: true,
				writeBarrier: true,
				waiter: undefined,
				releaseRetiredReadsFn: releasePacks,
			});
		}
		function commitDevCssUpdate(
			pairs: ReadonlyArray<readonly [string, string]> | undefined,
		) {
			if (hostCommitInProgress(ctx.decisions.presentation)) {
				queueMicrotask(() => commitDevCssUpdate(pairs));
				return;
			}
			const current = getCoreState(ctx);
			if (current.lifecycle !== "ready") {
				return;
			}
			const { frame } = current;
			const replaced = new Map(pairs);
			const previous = hostPacks;
			const remapped = remapHostPacks(previous, replaced);
			hostPacks = remapped;
			// The browser's swap owns active links and retains the applied link
			// on failure. Only future preparations adopt the new references.
			consumeRouteCacheWrite(ctx, frame.cacheWrite);
			// Retire both registries before any pack cleanup, renderer, or
			// route finalizer can synchronously commit another deployment.
			const releaseRoutes = retireRouteReads(
				ctx,
				undefined,
				frame.cacheWrite,
			);
			const releasePacks = ctx.immediatePacks.retire();
			const updated = {
				...frame,
				immediatePacks: remapPacks(frame.immediatePacks, replaced),
				records: frame.records.map((record) =>
					remapErrorStyles(record, replaced),
				),
			};
			const committed = commitMountedFrame(ctx, {
				current: frame,
				prepared: updated,
				update: { kind: "asset-metadata" },
			});
			registerHostPacks(remapped, previous);
			ctx.immediatePacks.registerServerPacks(ctx, updated);
			releasePacks();
			releaseRoutes();
			if (
				Result.isFailure(committed) &&
				committed.failure.stage !== "superseded"
			) {
				reportFailure(ctx, "render", committed.failure.cause);
			}
			ctx.replacePendingPageReads();
		}
		if (ctx.host.moduleDelivery !== "bundled") {
			const handoff = yield* Scope.provide(
				ctx.host.attachRuntimeHooks({
					devMode: payload.devMode,
					bootstrapStylesheets: payload.devMode
						? collectBootstrapStylesheets(payload)
						: undefined,
					onDevRevalidate: refreshAssets,
					planDevCssUpdate: (pairs) => {
						return getCoreState(ctx).lifecycle === "ready"
							? {
									kind: "ready",
									commitFn: () => commitDevCssUpdate(pairs),
								}
							: { kind: "declined" };
					},
				}),
				ctx.scope,
			);
			if (handoff !== undefined) {
				const { applied, latest } = handoff;
				initialCss = handoff.stylesheets;
				for (const [original, active] of applied) {
					if (active !== (latest.get(original) ?? original)) {
						hasOutdatedBootstrapStyles = true;
						break;
					}
				}
				// The first frame uses the links that actually loaded. Future
				// pack and error preparations must use the latest graph even
				// when a displayed style is still waiting for its replacement.
				payload = {
					...payload,
					routes: payload.routes.map((record) => {
						return remapErrorStyles(
							remapBundles(record, applied),
							latest,
						);
					}),
					failure:
						payload.failure &&
						remapErrorStyles(payload.failure, applied),
					immediatePacks: remapPacks(payload.immediatePacks, latest),
				};
				hostPacks = remapHostPacks(hostPacks, latest);
			}
		}
		registerHostPacks(hostPacks, []);
		const head =
			ctx.host.moduleDelivery === "bundled"
				? Result.succeed([])
				: ctx.host.readInitialHead();
		if (Result.isFailure(head)) {
			return yield* failBoot(ctx, head.failure, head.failure.msg);
		}
		const initialStylesheets =
			ctx.host.moduleDelivery === "bundled"
				? EMPTY_HOST_STYLESHEETS
				: (initialCss ?? ctx.host.readInitialStylesheets());
		const bootstrapDestination = payload.destination;

		let selected:
			| {
					readonly prepared: PreparedPage;
					readonly preparedScope: Scope.Closeable;
					readonly documentUpdate: "skip" | "apply";
					readonly entry: HostHistoryEntry;
			  }
			| undefined;

		for (
			let attempt = 0;
			attempt <= MAX_BOOT_TRAVERSAL_RETRIES;
			attempt += 1
		) {
			const initial = runHostEffect(() => ctx.host.readHistoryEntry());
			if (Result.isFailure(initial)) {
				return yield* failBoot(
					ctx,
					initial.failure,
					"The initial history entry could not be read.",
				);
			}
			const targetEntry = initial.success;
			const targetUrl = new URL(targetEntry.href);
			const plan = installClientEvent(ctx, {
				kind: "prepare",
				intent: {
					kind: "boot",
					attempt,
					bootstrapDestination,
					destination: readDestination(targetUrl),
				},
			});
			let candidateScope: Scope.Closeable;
			let prepare: Effect.Effect<PreparationOutcome>;

			if (plan.source === "bootstrap") {
				candidateScope = Scope.forkUnsafe(ctx.scope, "sequential");
				prepare = prepareFullPage(ctx, {
					coherence: payload.coherence,
					assetBuildId: payload.clientBuildId,
					records: payload.routes,
					read: { kind: "bootstrap" },
					guaranteedPrefixLength: payload.guaranteedPrefixLength,
					serverFailure: payload.failure,
					immediatePacks: payload.immediatePacks,
					url: targetUrl,
					historyState: targetEntry.userState,
					head: head.success,
					documentAttrs: payload.documentAttrs,
					stylesheets: initialStylesheets,
					stylesheetsReady: Effect.void,
					scope: candidateScope,
				});
			} else {
				const preparation = startPreparation(ctx, {
					url: targetUrl,
					plan,
					historyState: targetEntry.userState,
				});
				candidateScope = preparation.scope;
				prepare = preparation.outcome;
			}
			const outcome = yield* prepare.pipe(
				Effect.onInterrupt(() =>
					Effect.sync(() => closeScope(candidateScope)),
				),
			);

			// Traversal listeners attach after boot. Only an answer for the
			// current entry can publish, fail boot, or redirect the document.
			if (outcome.kind !== "prepared") {
				closeScope(candidateScope);
			}
			if (getCoreState(ctx).lifecycle === "disposed") {
				return yield* disposedDuringBoot(ctx);
			}
			const latest = runHostEffect(() => ctx.host.readHistoryEntry());
			if (Result.isFailure(latest)) {
				closeScope(candidateScope);
				return yield* failBoot(
					ctx,
					latest.failure,
					"The initial history entry could not be verified.",
				);
			}
			if (
				!sameHistoryLocation({
					expected: targetEntry,
					observed: latest.success,
				})
			) {
				closeScope(candidateScope);
				if (getCoreState(ctx).lifecycle === "disposed") {
					return yield* disposedDuringBoot(ctx);
				}
				continue;
			}
			if (outcome.kind === "redirect") {
				settleBoot(ctx, false);
				const redirected = resolveHttpRedirectUrl({
					location: outcome.location,
					baseUrl: outcome.baseUrl,
					fragmentSourceHref: targetEntry.href,
				});
				const loaded = requestDocumentLoad(ctx, {
					load: Result.isSuccess(redirected)
						? { kind: "replace", href: redirected.success.href }
						: { kind: "reload" },
				});

				return yield* Effect.fail(
					new ClientBootError({
						reason: Result.isSuccess(loaded)
							? "leaving-document"
							: "failure",
						msg: "The page redirected during boot.",
						cause: Result.isFailure(loaded)
							? loaded.failure.cause
							: new Error("The page redirected during boot."),
					}),
				);
			}
			if (outcome.kind === "build-skew" || outcome.kind === "document") {
				settleBoot(ctx, false);
				const loaded = requestDocumentLoad(ctx, {
					load: { kind: "reload" },
				});

				return yield* Effect.fail(
					new ClientBootError({
						reason: Result.isSuccess(loaded)
							? "leaving-document"
							: "failure",
						msg: "The document reloaded during boot.",
						cause: Result.isFailure(loaded)
							? loaded.failure.cause
							: new Error("The document reloaded during boot."),
					}),
				);
			}
			if (outcome.kind !== "prepared") {
				const cause =
					outcome.kind === "failure" ? outcome.cause : outcome;
				return yield* failBoot(
					ctx,
					cause,
					getErrorMsg(cause) ??
						"The first page could not be prepared.",
				);
			}
			if (plan.source === "bootstrap") {
				if (
					payload.prohibitsReuse ||
					ctx.options.prepareRequestFn !== undefined
				) {
					installClientEvent(ctx, {
						kind: "routes",
						event: {
							kind: "prohibit",
							owner: outcome.cacheWrite.owner,
						},
					});
				} else if (hasOutdatedBootstrapStyles) {
					consumeRouteCacheWrite(ctx, outcome.cacheWrite);
				}
			}
			selected = {
				prepared: outcome,
				preparedScope: candidateScope,
				documentUpdate: plan.source === "bootstrap" ? "skip" : "apply",
				entry: latest.success,
			};
			break;
		}

		if (selected === undefined) {
			settleBoot(ctx, false);
			const loaded = requestDocumentLoad(ctx, {
				load: { kind: "reload" },
			});
			const msg = "The history entry changed repeatedly during boot.";

			return yield* Effect.fail(
				new ClientBootError({
					reason: Result.isSuccess(loaded)
						? "leaving-document"
						: "failure",
					msg,
					cause: Result.isFailure(loaded)
						? loaded.failure.cause
						: new Error(msg),
				}),
			);
		}

		const { prepared, preparedScope, documentUpdate, entry } = selected;
		const revalidationOptions = checkRevalidationOptions(ctx);
		if (Result.isFailure(revalidationOptions)) {
			closeScope(preparedScope);
			return yield* failBoot(
				ctx,
				revalidationOptions.failure,
				revalidationOptions.failure.message,
			);
		}
		const indicator = yield* Effect.exit(
			Scope.provide(startWorkIndicator(ctx), ctx.scope),
		).pipe(
			Effect.onInterrupt(() => {
				return Effect.sync(() => {
					closeScope(preparedScope);
				});
			}),
		);
		if (Exit.isFailure(indicator)) {
			closeScope(preparedScope);
			const configError = Cause.findError(indicator.cause);
			if (configError._tag === "Success") {
				return yield* failBoot(
					ctx,
					configError.success,
					`The work indicator's ${configError.success.delay} delay must be between 0 and ${MAX_TIMER_MILLIS.toLocaleString("en-US")} milliseconds.`,
				);
			}
			const cause = Cause.squash(indicator.cause);
			return yield* failBoot(
				ctx,
				cause,
				getErrorMsg(cause) ?? "The work indicator could not start.",
			);
		}
		const committed = commitFrame(ctx, {
			prepared,
			source: { kind: "boot" },
			href: entry.href,
			historyState: entry.userState,
			reason: "boot",
			documentUpdate,
			previousDocumentAttrs: payload.documentAttrs,
			historyEntry: { kind: "boot", expected: entry },
			scrollIntent: selectFirstScroll(
				ctx,
				entry.entryKey,
				new URL(entry.href),
			),
		});
		if (Result.isFailure(committed)) {
			closeScope(preparedScope);
			return yield* failBoot(
				ctx,
				committed.failure.cause,
				"The first page could not be committed.",
			);
		}
		const mounted = mountRenderer(ctx, mountTarget.success);
		if (Result.isFailure(mounted)) {
			closeScope(preparedScope);
			return yield* failBoot(
				ctx,
				mounted.failure,
				"The renderer could not mount the application.",
			);
		}

		const confirmation = requestFrameConfirmation(ctx, committed.success);
		if (Result.isFailure(confirmation)) {
			closeScope(preparedScope);
			return yield* failBoot(
				ctx,
				confirmation.failure.cause,
				"The first page could not be committed.",
			);
		}
		if (ctx.decisions.lifecycle === "disposed") {
			closeScope(preparedScope);
			return yield* Effect.interrupt;
		}
		retainCommittedFrameOutputs(ctx, {
			frame: committed.success,
			prepared,
			generation: prepared.generation,
		});
		ctx.immediatePacks.registerServerPacks(ctx, prepared);
		closeScope(preparedScope);
		if (getCoreState(ctx).lifecycle === "disposed") {
			return yield* Effect.interrupt;
		}
		yield* Scope.provide(
			ctx.host.attachListeners({
				handlers: {
					onTraversal: () => handleTraversal(ctx),
					onTraversalReturnSettled: () =>
						handleTraversalReturnSettled(ctx),
					onPageHide: () => {
						const frame = getCoreState(ctx).frame;
						if (frame?.entryKey !== undefined) {
							rememberDepartureScroll(ctx, frame.entryKey);
						}
					},
					onFocusRevalidate: () => handleFocusRevalidation(ctx),
					onError: (cause) => reportFailure(ctx, "listener", cause),
				},
				enableFocusRevalidation:
					ctx.options.revalidateOnWindowFocus !== undefined,
			}),
			ctx.scope,
		);
		bootstrap.disposeFn?.();
		if (getCoreState(ctx).lifecycle === "disposed") {
			return yield* Effect.interrupt;
		}
		settleBoot(ctx, true);
	});
}
