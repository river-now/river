import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import { awaitReady } from "./boot-metadata.ts";
import type { ClientCtx } from "./ctx.ts";
import { NavError } from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { PageTarget, RawTarget } from "./generated-types.ts";
import type { NavInput } from "./nav.ts";
import { cancelSyncNav, startNav } from "./nav.ts";
import { addSyncFinalizer, closeScope, MAX_TIMER_MILLIS } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { resolveTargetHref } from "./targets.ts";
import type { NavResult, SyncUrlOptions } from "./types.ts";

function checkEquivalentHref(ctx: ClientCtx, href: string): boolean {
	const state = getCoreState(ctx);
	return state.frame?.href === href || state.nav?.href === href;
}

type PendingSync = {
	readonly href: string;
	readonly settled: Deferred.Deferred<
		Exit.Exit<NavResult, NavError> | undefined
	>;
	readonly cancel: () => void;
};

/**
 * Keeps the host URL synchronized with `options.targets` on `ctx`. Any
 * navigation from another source (including Back and Forward) cancels a pending
 * debounced target without stopping the synchronization stream, and a newer
 * emission supersedes any earlier pending target. Interruption withdraws any
 * pending navigation that this synchronization started.
 */
export function syncUrlOnCtx<E, R>(
	ctx: ClientCtx,
	options: SyncUrlOptions<RuntimeApp, E, R>,
	dispatchNavFn: (
		input: NavInput,
		meta: {
			readonly target: PageTarget<RuntimeApp>;
			readonly rawHref: string;
		},
	) => Effect.Effect<NavResult, NavError> = (input) => startNav(ctx, input),
): Effect.Effect<void, E | NavError, R> {
	const rawDebounceMillis = options.debounceMillis;
	if (
		rawDebounceMillis !== undefined &&
		(!Number.isFinite(rawDebounceMillis) ||
			rawDebounceMillis < 0 ||
			rawDebounceMillis > MAX_TIMER_MILLIS)
	) {
		const msg =
			"The URL synchronization debounce delay must be a finite number between 0 and 2,147,483,647 milliseconds.";
		return Effect.fail(
			new NavError({ stage: "target", msg, cause: new Error(msg) }),
		);
	}
	const debounceMillis = rawDebounceMillis ?? 0;

	const synchronize = Effect.acquireUseRelease(
		Effect.sync(() => {
			const syncScope = Scope.forkUnsafe(ctx.scope, "sequential");
			const timer = ctx.runtime.createTimerHandle(syncScope);
			const failure = Deferred.makeUnsafe<never, NavError>();
			let active: PendingSync | undefined;
			const owner = Symbol();

			function cancelPending(): void {
				timer.cancel();
				if (active !== undefined) {
					const previous = active;
					active = undefined;
					previous.cancel();
				}
			}

			function handleExternalNavStart(syncOwner?: symbol): void {
				if (syncOwner !== owner) {
					cancelPending();
				}
			}

			function dispatchNav(
				href: string,
				meta: {
					readonly target: PageTarget<RuntimeApp>;
					readonly rawHref: string;
				},
			): Effect.Effect<NavResult, NavError> | undefined {
				if (
					getCoreState(ctx).lifecycle !== "ready" ||
					checkEquivalentHref(ctx, href)
				) {
					return undefined;
				}

				return dispatchNavFn(
					{
						href,
						syncOwner: owner,
						replace: options.replace ?? true,
						historyState: undefined,
						scrollToTop: options.scrollToTop ?? false,
						scrollToHash: options.scrollToHash ?? false,
						skipWorkIndicator: options.skipWorkIndicator === true,
						source: "navigate",
						read: "shared",
					},
					meta,
				);
			}

			function scheduleHref(
				href: string,
				meta: {
					readonly target: PageTarget<RuntimeApp>;
					readonly rawHref: string;
				},
			): void {
				if (active?.href === href) {
					return;
				}
				if (active !== undefined) {
					cancelPending();
					cancelSyncNav(ctx, owner);
				}
				if (checkEquivalentHref(ctx, href)) {
					return;
				}

				let settled = false;
				const deferred = Deferred.makeUnsafe<
					Exit.Exit<NavResult, NavError> | undefined
				>();

				function finish(
					exit: Exit.Exit<NavResult, NavError> | undefined,
				): void {
					if (settled) {
						return;
					}
					settled = true;
					if (active === entry) {
						active = undefined;
					}
					if (
						exit !== undefined &&
						Exit.isFailure(exit) &&
						!Cause.hasInterruptsOnly(exit.cause)
					) {
						Deferred.doneUnsafe(
							failure,
							Exit.failCause(exit.cause),
						);
					}
					Deferred.doneUnsafe(deferred, Effect.succeed(exit));
				}

				const entry: PendingSync = {
					href,
					settled: deferred,
					cancel: () => finish(undefined),
				};
				active = entry;

				function fire(): void {
					if (settled || active !== entry) {
						return;
					}
					const navEffect = dispatchNav(href, meta);
					if (navEffect === undefined) {
						finish(undefined);
						return;
					}
					ctx.runtime.runCallback(navEffect, { onExit: finish });
				}

				if (debounceMillis > 0) {
					timer.schedule(debounceMillis, fire);
				} else {
					fire();
				}
			}

			ctx.navStartListeners.add(handleExternalNavStart);
			addSyncFinalizer(syncScope, () => {
				ctx.navStartListeners.delete(handleExternalNavStart);
				Deferred.doneUnsafe(failure, Exit.interrupt());
				cancelPending();
				cancelSyncNav(ctx, owner);
			});

			return {
				syncScope,
				failure,
				scheduleHref,
				getActive: () => active,
			};
		}),
		(session) => {
			const streamAndDrain = Stream.runForEach(
				options.targets,
				(target) => {
					return Effect.suspend((): Effect.Effect<void, NavError> => {
						const baseHref = ctx.host.getCurrentHref();
						const resolved = resolveTargetHref(
							target as RawTarget,
							baseHref,
						);
						if (Result.isFailure(resolved)) {
							return Effect.fail(
								new NavError({
									stage: "target",
									msg: resolved.failure,
									cause: new Error(resolved.failure),
								}),
							);
						}
						const parsed = Result.try(
							() => new URL(resolved.success, baseHref),
						);
						if (Result.isFailure(parsed)) {
							const msg = `The href ${JSON.stringify(resolved.success)} is not a URL.`;
							return Effect.fail(
								new NavError({
									stage: "target",
									msg,
									cause: parsed.failure,
								}),
							);
						}
						session.scheduleHref(parsed.success.href, {
							target,
							rawHref: resolved.success,
						});
						return Effect.void;
					});
				},
			).pipe(
				Effect.andThen(
					Effect.suspend((): Effect.Effect<void, NavError> => {
						const pending = session.getActive();
						const awaitPending =
							pending === undefined
								? Effect.void
								: Effect.asVoid(
										Deferred.await(pending.settled),
									);
						return Effect.andThen(
							awaitPending,
							Effect.suspend(() => {
								return Deferred.isDoneUnsafe(session.failure)
									? Deferred.await(session.failure)
									: Effect.void;
							}),
						);
					}),
				),
			);
			return Effect.raceFirst(
				streamAndDrain,
				Deferred.await(session.failure),
			);
		},
		(session) => Effect.sync(() => closeScope(session.syncScope)),
	);
	return Effect.andThen(awaitReady(ctx), synchronize);
}
