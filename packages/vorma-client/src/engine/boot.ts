import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { getErrorMsg } from "primitives-ts/error-msgs";
import type { BootstrapPayload } from "../protocol/wire.ts";
import { readBootstrapPayload, readFailurePosition } from "../protocol/wire.ts";
import { recordBootMetadata, settleBoot } from "./boot-metadata.ts";
import { commitFrame } from "./commit.ts";
import type { ClientCtx } from "./ctx.ts";
import { ClientBootError } from "./errors.ts";
import { reportFailure } from "./events.ts";
import type { HostHistoryEntry, HostScrollTarget } from "./host.ts";
import { EMPTY_HOST_STYLESHEETS } from "./host.ts";
import {
	handlePageShowPersisted,
	handleTraversal,
	handleTraversalReturnSettled,
} from "./nav.ts";
import { toBootPageError } from "./page-error.ts";
import type { PreparationOutcome, PreparedPage } from "./prepare.ts";
import { prepareBootPage, startPreparation } from "./prepare.ts";
import { mountRenderer } from "./renderer-ownership.ts";
import {
	checkRevalidationOptions,
	handleFocusRevalidation,
	registerRevalidationDemand,
} from "./revalidation.ts";
import {
	retainCommittedFrameOutputs,
	retireAllRouteCache,
} from "./route-cache.ts";
import { closeScope, MAX_TIMER_MILLIS } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { readDestination, resolveHttpRedirectUrl } from "./targets.ts";
import { activeThemeAtom, THEME_ENABLED } from "./theme.ts";
import { startWorkIndicator } from "./work-indicator.ts";

/*
Boot reads initial bootstrap data from the active `NavigationHost`, prepares
the first page, commits it, mounts the renderer, and attaches scoped host
runtime hooks and event listeners.
*/

const MAX_BOOT_TRAVERSAL_RETRIES = 5;

/** The first page's scroll: the entry's remembered position, else its hash. */
function selectFirstScroll(
	ctx: ClientCtx,
	key: string | undefined,
	url: URL,
): HostScrollTarget | undefined {
	const remembered =
		key === undefined ? undefined : ctx.host.recallScroll(key);
	if (remembered !== undefined) {
		return remembered;
	}
	return url.hash === ""
		? undefined
		: { hash: url.hash, scrollToTopIfMissing: false };
}

type BootHooks = {
	/** Closes everything except the mounted root; a failed boot keeps its screen. */
	readonly teardownFn: (input: {
		readonly unmount: boolean;
	}) => Effect.Effect<void>;
};

export function bootClient(
	ctx: ClientCtx,
	hooks: BootHooks,
): Effect.Effect<void, ClientBootError> {
	return Effect.gen(function* () {
		const mountTarget = ctx.host.resolveMountTarget(
			ctx.options.mountTarget,
		);
		const bootstrap = ctx.host.readBootstrapData();
		const url = new URL(ctx.host.getCurrentHref());

		function readCurrentEntry(): HostHistoryEntry | undefined {
			const current = ctx.host.readHistoryEntry();
			if (Result.isFailure(current)) {
				reportFailure(ctx, "boot", current.failure);
				return undefined;
			}
			return current.success;
		}

		const entry = readCurrentEntry();

		function failBoot(
			cause: unknown,
			msg: string,
		): Effect.Effect<never, ClientBootError> {
			return Effect.gen(function* () {
				settleBoot(ctx, false);
				if (getCoreState(ctx).lifecycle === "disposed") {
					return yield* Effect.fail(
						new ClientBootError({
							msg: "The client was disposed during boot.",
							cause,
						}),
					);
				}
				reportFailure(ctx, "boot", cause);
				const failedUrl = new URL(ctx.host.getCurrentHref());
				const failedEntry = readCurrentEntry() ?? entry;
				const prepared: PreparedPage = {
					kind: "prepared",
					destination: readDestination(failedUrl),
					cacheWrite: { state: { kind: "retired" } },
					entries: [],
					error: {
						positionIndex: 0,
						pattern: undefined,
						error: toBootPageError(cause),
					},
					head: [],
					documentAttrs: { html: {}, head: {}, body: {} },
					stylesheets: EMPTY_HOST_STYLESHEETS,
					readSequence: ++ctx.lastSequence,
					generation: ctx.generation,
					preparedAt: ctx.runtime.monotonicTimeMillis(),
					loaderLocation: {
						href: failedUrl.href,
						historyState: failedEntry?.userState,
					},
					records: [],
					serverFailure: undefined,
					immediatePacks: [],
				};
				// The failed boot's page state is the host's URL, any existing
				// history entry metadata, no matches, and the failure as the page error.
				commitFrame(ctx, {
					prepared,
					href: failedUrl.href,
					historyState: failedEntry?.userState,
					reason: "boot",
					documentUpdate: "skip",
					historyEntry: {
						kind: "keep",
						entry: {
							href: failedUrl.href,
							userState: failedEntry?.userState,
							entryKey: failedEntry?.entryKey,
							position: failedEntry?.position,
							navigationIndex: failedEntry?.navigationIndex,
						},
					},
					scrollIntent: undefined,
					stateFields: { lifecycle: "boot-failed" },
				});
				if (Result.isSuccess(mountTarget)) {
					const mounted = mountRenderer(ctx, mountTarget.success);
					if (Result.isFailure(mounted)) {
						console.error(
							"Vorma could not show the boot failure.",
							mounted.failure,
						);
					}
				}
				yield* hooks.teardownFn({ unmount: false });
				return yield* Effect.fail(new ClientBootError({ msg, cause }));
			});
		}

		if (Result.isFailure(mountTarget)) {
			return yield* failBoot(
				mountTarget.failure.cause,
				mountTarget.failure.msg,
			);
		}
		if (bootstrap.kind === "missing") {
			return yield* failBoot(bootstrap.cause, bootstrap.msg);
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
					parsed.failure,
					"The bootstrap data is not JSON.",
				);
			}
			const validated = readBootstrapPayload(parsed.success);
			if (Result.isFailure(validated)) {
				return yield* failBoot(
					validated.failure,
					"The bootstrap data is not Vorma's.",
				);
			}
			payload = validated.success;
		}
		if (THEME_ENABLED && ctx.host.installTheme !== undefined) {
			// Mounted views can still read the theme while the renderer unmounts.
			// The document scope closes after unmount or when boot fails.
			const installed = yield* Scope.provide(
				Effect.result(
					ctx.host.installTheme({
						onChangeFn: (theme) =>
							ctx.registry.set(activeThemeAtom, theme),
						onStorageErrorFn: (error) =>
							reportFailure(ctx, "theme", error),
					}),
				),
				ctx.generation.documentScope,
			);
			if (Result.isFailure(installed)) {
				reportFailure(ctx, "theme", installed.failure);
			}
		}
		recordBootMetadata(ctx, {
			clientBuildId: payload.clientBuildId,
		});
		yield* Scope.provide(
			ctx.host.attachRuntimeHooks({
				devMode: payload.devMode,
				onDevRevalidate: () => {
					registerRevalidationDemand(ctx, {
						immediate: false,
						skipWorkIndicator: true,
						waiter: undefined,
					});
				},
				onDevCssLinks: () => {
					if (getCoreState(ctx).lifecycle === "ready") {
						retireAllRouteCache(ctx);
					}
				},
			}),
			ctx.scope,
		);
		if (
			ctx.host.residentImmediatePacks !== undefined &&
			ctx.host.residentImmediatePacks.length > 0
		) {
			ctx.immediatePacks.registerHostPacks(
				ctx,
				ctx.host.residentImmediatePacks,
			);
		}
		const head = ctx.host.readInitialHead();
		if (Result.isFailure(head)) {
			return yield* failBoot(head.failure, head.failure.msg);
		}
		const initialStylesheets = ctx.host.readInitialStylesheets();
		const bootstrapDestination = payload.destination;

		let prepared: PreparedPage | undefined;
		let preparedScope: Scope.Closeable | undefined;
		let documentUpdate: "skip" | "apply" = "skip";
		let committedUrl = url;
		let committedEntry = entry;

		for (
			let attempt = 0;
			attempt <= MAX_BOOT_TRAVERSAL_RETRIES;
			attempt += 1
		) {
			const targetUrl = new URL(ctx.host.getCurrentHref());
			const targetEntry = readCurrentEntry();
			const canUseBootstrapPayload =
				attempt === 0 &&
				(bootstrapDestination === undefined ||
					bootstrapDestination === readDestination(targetUrl));
			let candidateScope: Scope.Closeable;
			let outcome: PreparationOutcome;
			let candidateDocumentUpdate: "skip" | "apply";

			if (canUseBootstrapPayload) {
				candidateScope = Scope.forkUnsafe(ctx.scope, "sequential");
				candidateDocumentUpdate = "skip";
				outcome = yield* prepareBootPage(ctx, {
					records: payload.routes,
					guaranteedPrefixLength: payload.guaranteedPrefixLength,
					serverFailure: payload.failure,
					immediatePacks: payload.immediatePacks,
					url: targetUrl,
					historyState: targetEntry?.userState,
					head: head.success,
					documentAttrs: payload.documentAttrs,
					stylesheets: initialStylesheets,
					scope: candidateScope,
				}).pipe(
					Effect.onInterrupt(() => {
						return Effect.sync(() => {
							closeScope(candidateScope);
						});
					}),
				);
			} else {
				const preparation = startPreparation(ctx, {
					url: targetUrl,
					requestKind: "nav",
					historyState: targetEntry?.userState,
					mayPrestartLoaders: false,
				});
				candidateScope = preparation.scope;
				candidateDocumentUpdate = "apply";
				outcome = yield* preparation.outcome.pipe(
					Effect.onInterrupt(() => {
						return Effect.sync(() => {
							closeScope(candidateScope);
						});
					}),
				);
			}

			if (getCoreState(ctx).lifecycle === "disposed") {
				closeScope(candidateScope);
				settleBoot(ctx, false);
				return yield* Effect.fail(
					new ClientBootError({
						msg: "The client was disposed during boot.",
						cause: new Error(
							"The client was disposed during boot.",
						),
					}),
				);
			}
			if (outcome.kind === "redirect") {
				closeScope(candidateScope);
				settleBoot(ctx, false);
				const redirected = resolveHttpRedirectUrl({
					location: outcome.location,
					baseUrl: outcome.baseUrl,
				});
				const loaded = Result.isSuccess(redirected)
					? ctx.host.leaveDocument({
							load: {
								kind: "replace",
								href: redirected.success.href,
							},
						})
					: ctx.host.leaveDocument({ load: { kind: "reload" } });
				yield* hooks.teardownFn({ unmount: false });
				return yield* Effect.fail(
					new ClientBootError({
						msg: "The page redirected during boot.",
						cause: Result.isFailure(loaded)
							? loaded.failure
							: new Error("The page redirected during boot."),
					}),
				);
			}
			if (outcome.kind === "build-skew" || outcome.kind === "document") {
				closeScope(candidateScope);
				settleBoot(ctx, false);
				const loaded = ctx.host.leaveDocument({
					load: { kind: "reload" },
				});
				yield* hooks.teardownFn({ unmount: false });
				return yield* Effect.fail(
					new ClientBootError({
						msg: "The document reloaded during boot.",
						cause: Result.isFailure(loaded)
							? loaded.failure
							: new Error("The document reloaded during boot."),
					}),
				);
			}
			if (outcome.kind !== "prepared") {
				closeScope(candidateScope);
				const cause =
					outcome.kind === "failure" ? outcome.cause : outcome;
				return yield* failBoot(
					cause,
					getErrorMsg(cause) ??
						"The first page could not be prepared.",
				);
			}
			// A same-document history traversal during async boot preparation changes
			// the host URL before traversal listeners attach. Re-prepare the arrived
			// destination rather than committing stale route data under it.
			const latestUrl = new URL(ctx.host.getCurrentHref());
			if (readDestination(latestUrl) !== readDestination(targetUrl)) {
				closeScope(candidateScope);
				continue;
			}
			prepared = outcome;
			preparedScope = candidateScope;
			documentUpdate = candidateDocumentUpdate;
			committedUrl = latestUrl;
			committedEntry = readCurrentEntry();
			break;
		}

		if (prepared === undefined || preparedScope === undefined) {
			settleBoot(ctx, false);
			const loaded = ctx.host.leaveDocument({ load: { kind: "reload" } });
			yield* hooks.teardownFn({ unmount: false });
			return yield* Effect.fail(
				new ClientBootError({
					msg: "The host URL changed repeatedly during boot.",
					cause: Result.isFailure(loaded)
						? loaded.failure
						: new Error(
								"The host URL changed repeatedly during boot.",
							),
				}),
			);
		}

		const revalidationOptions = checkRevalidationOptions(ctx);
		if (Result.isFailure(revalidationOptions)) {
			closeScope(preparedScope);
			return yield* failBoot(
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
					configError.success,
					`The work indicator's ${configError.success.delay} delay must be between 0 and ${MAX_TIMER_MILLIS.toLocaleString("en-US")} milliseconds.`,
				);
			}
			const cause = Cause.squash(indicator.cause);
			return yield* failBoot(
				cause,
				getErrorMsg(cause) ?? "The work indicator could not start.",
			);
		}
		const committed = commitFrame(ctx, {
			prepared,
			href: committedUrl.href,
			historyState: committedEntry?.userState,
			reason: "boot",
			documentUpdate,
			previousDocumentAttrs: payload.documentAttrs,
			historyEntry: { kind: "boot" },
			scrollIntent: selectFirstScroll(
				ctx,
				committedEntry?.entryKey,
				committedUrl,
			),
			stateFields: { lifecycle: "ready" },
		});
		if (Result.isFailure(committed)) {
			closeScope(preparedScope);
			return yield* failBoot(
				committed.failure.cause,
				"The first page could not be committed.",
			);
		}
		const mounted = mountRenderer(ctx, mountTarget.success);
		if (Result.isFailure(mounted)) {
			closeScope(preparedScope);
			return yield* failBoot(
				mounted.failure,
				"The renderer could not mount the application.",
			);
		}
		retainCommittedFrameOutputs(ctx, {
			frame: committed.success,
			prepared,
			generation: prepared.generation,
		});
		ctx.immediatePacks.registerServerPacks(ctx, prepared);
		closeScope(preparedScope);
		yield* Scope.provide(
			ctx.host.attachListeners({
				handlers: {
					onTraversal: () => handleTraversal(ctx),
					onTraversalReturnSettled: () =>
						handleTraversalReturnSettled(ctx),
					onPageShowPersisted: (input) =>
						handlePageShowPersisted(ctx, input),
					onPageHide: () => {
						const frame = getCoreState(ctx).frame;
						if (frame?.entryKey !== undefined) {
							ctx.host.rememberScroll(
								frame.entryKey,
								ctx.host.readScrollPosition(),
							);
						}
					},
					onFocusRevalidate: () => handleFocusRevalidation(ctx),
					onPointerModalityChange: (modality) => {
						ctx.pointerModality = modality;
					},
					onError: (cause) => reportFailure(ctx, "listener", cause),
				},
				enableFocusRevalidation:
					ctx.options.revalidateOnWindowFocus !== undefined,
			}),
			ctx.scope,
		);
		bootstrap.disposeFn?.();
		settleBoot(ctx, true);
	});
}
