import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import { pageStateAtom } from "./atoms.ts";
import type { CommitFailure } from "./commit.ts";
import type { CommittedFrame } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { HostHistoryFailure } from "./host.ts";
import type { PreparedPage } from "./prepare.ts";
import { checkScopeClosed } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import type { CommitReason, PageState } from "./types.ts";
import type {
	BeforeLeaveFn,
	BeforePageCommitCtx,
	RuntimeViewDef,
} from "./views.ts";
import { CancelPageCommit } from "./views.ts";

/*
Pre-flight `beforeLeave` guards run concurrently before any server fetch starts
so that unsaved form confirmations and cancellation guards do not waste network
requests. Post-prepare `beforePageCommit` hooks run concurrently after
preparation completes, and `commitPageFn` then runs to control how the swap
commits.
*/

export type PageCommitDecision =
	| { readonly kind: "committed"; readonly frame: CommittedFrame }
	| { readonly kind: "cancelled" }
	| { readonly kind: "superseded" }
	| ({
			readonly kind: "failure";
			readonly stage: "commit";
	  } & HostHistoryFailure)
	| {
			readonly kind: "failure";
			readonly stage: "document";
			readonly historyWritten: boolean;
			readonly cause: unknown;
	  };

export type BeforeLeaveDecision =
	| { readonly kind: "proceed" }
	| { readonly kind: "cancelled" }
	| { readonly kind: "superseded" }
	| { readonly kind: "failure"; readonly cause: unknown };

/** The page that a commit would produce, for hooks and `commitPageFn`. */
export function previewPage(input: {
	readonly prepared: PreparedPage;
	readonly href: string;
	readonly historyEntryKey: string | undefined;
	readonly historyState: unknown;
	readonly reason: CommitReason;
}): PageState<RuntimeApp> {
	return {
		href: input.href,
		historyEntryKey: input.historyEntryKey,
		historyState: input.historyState,
		matches: input.prepared.entries.map((entry) => entry.match),
		error: input.prepared.error?.error,
		commitReason: input.reason,
	};
}

/** Synchronously checks whether any pre-flight `beforeLeave` guards are active on the committed page. */
export function checkHasBeforeLeaveHooks(ctx: ClientCtx): boolean {
	if (Option.isNone(ctx.registry.get(pageStateAtom))) {
		return false;
	}
	const frame = getCoreState(ctx).frame;
	if (frame === undefined) {
		return false;
	}
	if (ctx.options.beforeLeaveFn !== undefined) {
		return true;
	}
	return frame.entries.some((entry) => entry.view?.beforeLeave !== undefined);
}

type GuardOutcome = Effect.Effect<void | CancelPageCommit, unknown, any>;

type GuardRejection =
	| { readonly kind: "cancel" }
	| { readonly kind: "failure"; readonly cause: unknown };

type HookDecision =
	| { readonly kind: "proceed" }
	| { readonly kind: "cancel" }
	| { readonly kind: "failure"; readonly cause: unknown };

function runConcurrentGuards<Item>(input: {
	readonly ctx: ClientCtx;
	readonly items: ReadonlyArray<Item>;
	readonly invokeFn: (item: Item) => GuardOutcome | undefined;
}): Effect.Effect<HookDecision> {
	if (input.items.length === 0) {
		return Effect.succeed({ kind: "proceed" });
	}
	return Effect.forEach(
		input.items,
		(item): Effect.Effect<void, GuardRejection> => {
			return Effect.flatMap(
				Effect.exit(
					Effect.suspend(() => {
						const result = input.invokeFn(item);
						return result === undefined
							? Effect.void
							: input.ctx.runtime.provideServices(result);
					}),
				),
				(exit) => {
					if (Exit.isSuccess(exit)) {
						return exit.value === CancelPageCommit
							? Effect.fail<GuardRejection>({ kind: "cancel" })
							: Effect.void;
					}
					if (Cause.hasInterruptsOnly(exit.cause)) {
						return Effect.interrupt;
					}
					return Effect.fail<GuardRejection>({
						kind: "failure",
						cause: Cause.squash(exit.cause),
					});
				},
			);
		},
		{ concurrency: "unbounded", discard: true },
	).pipe(
		Effect.as<HookDecision>({ kind: "proceed" }),
		Effect.catch((rejection): Effect.Effect<HookDecision> => {
			return Effect.succeed(rejection);
		}),
	);
}

/**
 * Runs application `beforeLeaveFn` and every currently committed view's
 * `beforeLeave` hook concurrently before preparation sends a network request.
 */
export function runBeforeLeaveHooks(
	ctx: ClientCtx,
	input: {
		readonly scope: Scope.Closeable;
		readonly reason: "nav" | "popstate";
		readonly destinationHref: string;
	},
): Effect.Effect<BeforeLeaveDecision> {
	return Effect.gen(function* () {
		const currentPage = Option.getOrUndefined(
			ctx.registry.get(pageStateAtom),
		);
		const frame = getCoreState(ctx).frame;
		if (currentPage === undefined || frame === undefined) {
			return { kind: "proceed" };
		}
		const guards: Array<BeforeLeaveFn<RuntimeApp, any>> = [];
		if (ctx.options.beforeLeaveFn !== undefined) {
			guards.push(ctx.options.beforeLeaveFn);
		}
		for (const entry of frame.entries) {
			if (entry.view?.beforeLeave !== undefined) {
				guards.push(entry.view.beforeLeave);
			}
		}
		if (guards.length === 0) {
			return { kind: "proceed" };
		}
		const decision = yield* runConcurrentGuards({
			ctx,
			items: guards,
			invokeFn: (guard) => {
				return guard({
					reason: input.reason,
					current: currentPage,
					destinationHref: input.destinationHref,
				});
			},
		});
		if (checkScopeClosed(input.scope)) {
			return { kind: "superseded" };
		}
		if (decision.kind === "cancel") {
			return { kind: "cancelled" };
		}
		if (decision.kind === "failure") {
			return { kind: "failure", cause: decision.cause };
		}
		return { kind: "proceed" };
	});
}

type HookTarget = {
	readonly view: RuntimeViewDef;
	readonly presence: "leaving" | "arriving" | "staying";
};

function selectHookTargets(
	ctx: ClientCtx,
	prepared: PreparedPage,
): ReadonlyArray<HookTarget> {
	const current = getCoreState(ctx).frame?.entries ?? [];
	const next = prepared.entries;
	const targets: Array<HookTarget> = [];
	for (const [index, entry] of current.entries()) {
		if (entry.view?.beforePageCommit === undefined) {
			continue;
		}
		const staying = next[index]?.match.pattern === entry.match.pattern;
		targets.push({
			view: entry.view,
			presence: staying ? "staying" : "leaving",
		});
	}
	for (const [index, entry] of next.entries()) {
		if (entry.view?.beforePageCommit === undefined) {
			continue;
		}
		if (current[index]?.match.pattern === entry.match.pattern) {
			continue;
		}
		targets.push({ view: entry.view, presence: "arriving" });
	}
	return targets;
}

/** Synchronously checks whether any `beforePageCommit` hooks or `commitPageFn` would intercept committing `prepared`. */
export function checkHasPageCommitInterceptors(
	ctx: ClientCtx,
	prepared: PreparedPage,
): boolean {
	if (Option.isNone(ctx.registry.get(pageStateAtom))) {
		return false;
	}
	if (ctx.options.commitPageFn !== undefined) {
		return true;
	}
	return selectHookTargets(ctx, prepared).length > 0;
}

/**
 * Runs the hooks and `commitPageFn`, then commits. `commitNowFn` is the
 * synchronous commit section: it returns undefined when the operation has been
 * superseded and then does nothing.
 */
export function runPageCommit(
	ctx: ClientCtx,
	input: {
		readonly scope: Scope.Closeable;
		readonly prepared: PreparedPage;
		readonly reason: BeforePageCommitCtx<RuntimeApp>["reason"];
		readonly next: PageState<RuntimeApp>;
		readonly commitNowFn: () =>
			| Result.Result<CommittedFrame, CommitFailure>
			| undefined;
	},
): Effect.Effect<PageCommitDecision> {
	return Effect.gen(function* () {
		const { scope } = input;
		const currentPage = Option.getOrUndefined(
			ctx.registry.get(pageStateAtom),
		);
		if (currentPage !== undefined) {
			const hooks = yield* runConcurrentGuards({
				ctx,
				items: selectHookTargets(ctx, input.prepared),
				invokeFn: ({ view, presence }) => {
					return view.beforePageCommit?.({
						reason: input.reason,
						presence,
						current: currentPage,
						next: input.next,
					});
				},
			});
			if (checkScopeClosed(scope)) {
				return { kind: "superseded" };
			}
			if (hooks.kind === "cancel") {
				return { kind: "cancelled" };
			}
			if (hooks.kind === "failure") {
				return { kind: "failure", stage: "commit", cause: hooks.cause };
			}
		}
		function toDecision(
			committed: Result.Result<CommittedFrame, CommitFailure> | undefined,
		): PageCommitDecision {
			if (committed === undefined) {
				return { kind: "superseded" };
			}
			if (Result.isSuccess(committed)) {
				return { kind: "committed", frame: committed.success };
			}
			return committed.failure.stage === "superseded"
				? { kind: "superseded" }
				: { kind: "failure", ...committed.failure };
		}
		const commitPageFn = ctx.options.commitPageFn;
		if (commitPageFn === undefined || currentPage === undefined) {
			return toDecision(input.commitNowFn());
		}
		type CommitState =
			| { readonly kind: "waiting" }
			| { readonly kind: "committing" }
			| {
					readonly kind: "decided";
					readonly decision: PageCommitDecision;
			  };
		let state: CommitState = { kind: "waiting" };
		const decided = yield* Deferred.make<PageCommitDecision>();

		function finish(decision: PageCommitDecision): PageCommitDecision {
			if (state.kind === "decided") {
				return state.decision;
			}
			state = { kind: "decided", decision };
			Deferred.doneUnsafe(decided, Effect.succeed(decision));
			return decision;
		}

		function commit(): void {
			if (state.kind !== "waiting" || checkScopeClosed(scope)) {
				return;
			}
			state = { kind: "committing" };
			finish(toDecision(input.commitNowFn()));
		}

		const commitFiber = yield* Effect.forkChild(
			Effect.exit(
				Effect.suspend(() => {
					return ctx.runtime.provideServices(
						commitPageFn({
							reason: input.reason,
							current: currentPage,
							next: input.next,
							commit,
						}),
					);
				}),
			).pipe(
				Effect.andThen((exit) => {
					return Effect.sync(() => {
						if (state.kind === "decided") {
							return;
						}
						if (
							checkScopeClosed(scope) ||
							(Exit.isFailure(exit) &&
								Cause.hasInterruptsOnly(exit.cause))
						) {
							finish({ kind: "superseded" });
							return;
						}
						if (Exit.isFailure(exit)) {
							finish({
								kind: "failure",
								stage: "commit",
								cause: Cause.squash(exit.cause),
							});
							return;
						}
						if (exit.value === CancelPageCommit) {
							finish({ kind: "cancelled" });
							return;
						}
						finish({
							kind: "failure",
							stage: "commit",
							cause: new Error(
								"commitPageFn settled without calling commit() or returning CancelPageCommit.",
							),
						});
					});
				}),
			),
		);

		return yield* Deferred.await(decided).pipe(
			Effect.ensuring(Fiber.interrupt(commitFiber)),
		);
	});
}
