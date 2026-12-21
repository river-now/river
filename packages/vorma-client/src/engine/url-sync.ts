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
import type { NavInput } from "./nav.ts";
import { cancelSyncNav, startNav } from "./nav.ts";
import { resolveNavigationTarget } from "./navigation-host.ts";
import { addSyncFinalizer, closeScope, MAX_TIMER_MILLIS } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import type { ResolvedTarget } from "./targets.ts";
import type { NavResult, SyncUrlOptions } from "./types.ts";

function checkEquivalentHref(ctx: ClientCtx, href: string): boolean {
	const state = getCoreState(ctx);
	return state.frame?.href === href || state.nav?.href === href;
}

type DispatchNavigation = (
	input: NavInput,
	meta: ResolvedTarget,
) => Effect.Effect<NavResult, NavError>;

function optionFailure(cause: unknown): NavError {
	return new NavError({
		stage: "target",
		msg: "The URL synchronization options could not be read.",
		cause,
	});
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
	dispatchNavFn: DispatchNavigation = (input) => startNav(ctx, input),
): Effect.Effect<void, E | NavError, R> {
	return Effect.suspend(() => {
		const subscription = Result.try(() => {
			return {
				targets: options.targets,
				debounceMillis: options.debounceMillis,
			};
		});
		if (Result.isFailure(subscription)) {
			return Effect.fail(optionFailure(subscription.failure));
		}
		return synchronizeTargets(ctx, {
			...subscription.success,
			dispatchNavFn,
			options,
		});
	});
}

function synchronizeTargets<E, R>(
	ctx: ClientCtx,
	input: {
		readonly options: SyncUrlOptions<RuntimeApp, E, R>;
		readonly dispatchNavFn: DispatchNavigation;
		readonly targets: SyncUrlOptions<RuntimeApp, E, R>["targets"];
		readonly debounceMillis: number | undefined;
	},
): Effect.Effect<void, E | NavError, R> {
	const {
		options,
		dispatchNavFn,
		targets,
		debounceMillis: rawDebounceMillis,
	} = input;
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
			const syncScope = Scope.forkUnsafe(
				ctx.runtime.taskScope,
				"sequential",
			);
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

			function scheduleHref(nav: NavInput, meta: ResolvedTarget): void {
				const { href } = nav;
				if (active?.href === href) {
					return;
				}
				const previous = active;
				const deferred = Deferred.makeUnsafe<
					Exit.Exit<NavResult, NavError> | undefined
				>();

				function finish(
					exit: Exit.Exit<NavResult, NavError> | undefined,
				): void {
					if (Deferred.isDoneUnsafe(deferred)) {
						return;
					}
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

				let stopDispatch: (() => void) | undefined;
				const entry: PendingSync = {
					href,
					settled: deferred,
					cancel: () => {
						finish(undefined);
						stopDispatch?.();
					},
				};
				active = entry;
				if (previous !== undefined) {
					timer.cancel();
					cancelSyncNav(ctx, owner);
					previous.cancel();
				}
				if (active !== entry || checkEquivalentHref(ctx, href)) {
					finish(undefined);
					return;
				}

				function fail(cause: unknown): void {
					finish(
						Exit.fail(
							new NavError({
								stage: "request",
								msg: "The synchronized navigation could not start.",
								cause,
							}),
						),
					);
				}

				function fire(): void {
					if (active !== entry) {
						return;
					}
					if (
						getCoreState(ctx).lifecycle !== "ready" ||
						checkEquivalentHref(ctx, href)
					) {
						finish(undefined);
						return;
					}
					const started = Result.try(() => {
						const navEffect = dispatchNavFn(nav, meta);
						if (active !== entry) {
							return;
						}
						stopDispatch = ctx.runtime.runCallback(navEffect, {
							onExit: finish,
						});
						// Dispatch can synchronously start another navigation.
						if (active !== entry) {
							stopDispatch();
						}
					});
					if (Result.isFailure(started)) {
						fail(started.failure);
					}
				}

				if (debounceMillis > 0) {
					timer.schedule(debounceMillis, fire, fail);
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
				owner,
				failure,
				scheduleHref,
				getActive: () => active,
			};
		}),
		(session) => {
			function currentResult(): Effect.Effect<void, NavError> {
				if (ctx.decisions.lifecycle === "disposed") {
					return Effect.interrupt;
				}
				return Deferred.isDoneUnsafe(session.failure)
					? Deferred.await(session.failure)
					: Effect.void;
			}
			const streamAndDrain = Stream.runForEach(targets, (target) => {
				return Effect.suspend((): Effect.Effect<void, NavError> => {
					// A stream can emit several targets before the fiber that
					// observes the first failure can interrupt this fiber.
					if (Deferred.isDoneUnsafe(session.failure)) {
						return Deferred.await(session.failure);
					}
					const intent = ctx.decisions.navigationIntent;
					const resolved = resolveNavigationTarget(ctx, target);
					if (Result.isFailure(resolved)) {
						return Effect.fail(resolved.failure);
					}
					const { href, baseHref } = resolved.success;
					const parsed = Result.try(() => new URL(href, baseHref));
					if (Result.isFailure(parsed)) {
						const msg = `The href ${JSON.stringify(href)} is not a URL.`;
						return Effect.fail(
							new NavError({
								stage: "target",
								msg,
								cause: parsed.failure,
							}),
						);
					}
					// Capture each emission before debouncing. Reading application
					// properties can synchronously start a newer navigation.
					const nav = Result.try((): NavInput => {
						return {
							href: parsed.success.href,
							syncOwner: session.owner,
							replace: options.replace ?? true,
							historyState: undefined,
							scrollToTop: options.scrollToTop ?? false,
							scrollToHash: options.scrollToHash ?? false,
							skipWorkIndicator:
								options.skipWorkIndicator === true,
							source: "navigate",
							read: "shared",
						};
					});
					if (
						Deferred.isDoneUnsafe(session.failure) ||
						ctx.decisions.navigationIntent !== intent ||
						ctx.decisions.lifecycle !== "ready"
					) {
						return currentResult();
					}
					if (Result.isFailure(nav)) {
						return Effect.fail(optionFailure(nav.failure));
					}
					session.scheduleHref(nav.success, resolved.success);
					return currentResult();
				});
			}).pipe(
				Effect.andThen(
					Effect.suspend((): Effect.Effect<void, NavError> => {
						const pending = session.getActive();
						const awaitPending =
							pending === undefined
								? Effect.void
								: Effect.asVoid(
										Deferred.await(pending.settled),
									);
						return Effect.andThen(awaitPending, currentResult);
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
