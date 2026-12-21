import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import { readNavigationBaseHref } from "./navigation-host.ts";
import { holdPrefetch } from "./route-cache.ts";
import type { ClientTimerHandle } from "./runtime.ts";
import { addSyncFinalizer, closeScope, MAX_TIMER_MILLIS } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { checkNavigableOrigin } from "./targets.ts";

/**
 * Independent reasons to hold one prefetch. Use `hover` for mouse or pen
 * hover and `touch` for a tap from pointerdown or touchstart through activation.
 * Ignore the pointer enter and leave events that a touch produces. End touch
 * interest even when the gesture produces no click.
 */
export type LinkIntentSource = "hover" | "focus" | "touch";

/** Per-link prefetch intent controller bound to one client instance. */
export type LinkIntent = {
	/** Touch starts immediately. Hover and focus wait for the configured delay, which defaults to 100 milliseconds. */
	readonly start: (
		source: LinkIntentSource,
		delayMillis: number | undefined,
	) => void;
	/** Ends just this source. Keep touch through a pending click so navigation can adopt the request. */
	readonly end: (source: LinkIntentSource) => void;
	/** Ends hover and touch together for a cancellation with no known pointer type. */
	readonly cancelPointer: () => void;
	/** Clears all active intent sources, cancels pending delay timers, and releases any held prefetch. */
	readonly reset: () => void;
};

export const DEFAULT_INTENT_DELAY_MILLIS = 100;

/**
 * Validates `LinkBehaviorProps.prefetchDelayMillis` against the supported
 * timer range (`0` through `MAX_TIMER_MILLIS`, finite).
 */
export function validatePrefetchDelayMillis(
	delayMillis: number | undefined,
): Result.Result<number, RangeError> {
	const resolved = delayMillis ?? DEFAULT_INTENT_DELAY_MILLIS;
	if (
		!Number.isFinite(resolved) ||
		resolved < 0 ||
		resolved > MAX_TIMER_MILLIS
	) {
		return Result.fail(
			new RangeError(
				`Link prefetchDelayMillis must be a finite number between 0 and ${MAX_TIMER_MILLIS.toLocaleString("en-US")} milliseconds, got ${String(resolved)}.`,
			),
		);
	}
	return Result.succeed(resolved);
}

/** One link's prefetch intent bound to `ctx`. `getHref` reads the link's current href at the moment that the hold starts. */
export function createLinkIntent(input: {
	readonly ctx: ClientCtx;
	readonly getHref: () => string | undefined;
	readonly holdPrefetchFn?: (url: URL) => () => void;
}): LinkIntent {
	const { ctx } = input;
	const holdFn = input.holdPrefetchFn ?? ((url) => holdPrefetch(ctx, url));
	type IntentState =
		| { readonly kind: "idle" }
		| { readonly kind: "delayed"; readonly timer: ClientTimerHandle }
		| { readonly kind: "starting" }
		| { readonly kind: "holding"; readonly release: () => void };
	let state: IntentState = { kind: "idle" };
	const sources = new Set<LinkIntentSource>();
	let touchGuard: Scope.Closeable | undefined;

	function checkIntentCurrent(pending: IntentState): boolean {
		return state === pending && getCoreState(ctx).lifecycle !== "disposed";
	}

	function releaseUnusedResources(): void {
		if (sources.has("touch")) {
			return;
		}
		// Host cleanup can synchronously start another gesture. Retire all
		// old ownership first, preserving independent focus and hover.
		const guard = touchGuard;
		touchGuard = undefined;
		const retired = sources.size === 0 ? state : undefined;
		if (retired !== undefined) {
			state = { kind: "idle" };
		}
		if (guard !== undefined) {
			closeScope(guard);
		}
		if (retired?.kind === "delayed") {
			retired.timer.cancel();
		} else if (retired?.kind === "holding") {
			retired.release();
		}
	}

	function end(source: LinkIntentSource): void {
		sources.delete(source);
		releaseUnusedResources();
	}

	function reset(): void {
		sources.clear();
		releaseUnusedResources();
	}

	function failIntent(pending: IntentState, cause: unknown): void {
		if (!checkIntentCurrent(pending)) {
			return;
		}
		reset();
		reportFailure(ctx, "link", cause);
	}

	function startHold(pending: IntentState): void {
		if (!checkIntentCurrent(pending)) {
			return;
		}
		const starting = { kind: "starting" } as const;
		state = starting;
		const target = Result.try(() => input.getHref());
		if (!checkIntentCurrent(starting)) {
			return;
		}
		if (Result.isFailure(target)) {
			failIntent(starting, target.failure);
			return;
		}
		const href = target.success;
		if (href === undefined) {
			state = { kind: "idle" };
			return;
		}
		const base = readNavigationBaseHref(ctx);
		if (!checkIntentCurrent(starting)) {
			return;
		}
		if (Result.isFailure(base)) {
			failIntent(starting, base.failure.cause);
			return;
		}
		const baseHref = base.success;
		const url = Result.try(() => new URL(href, baseHref));
		if (
			Result.isFailure(url) ||
			!checkNavigableOrigin(url.success, baseHref)
		) {
			state = { kind: "idle" };
			return;
		}
		const held = Result.try(() => holdFn(url.success));
		if (Result.isFailure(held)) {
			failIntent(starting, held.failure);
			return;
		}
		const release = held.success;
		if (!checkIntentCurrent(starting)) {
			release();
			return;
		}
		state = { kind: "holding", release };
	}

	function attachTouchLeakGuard(): void {
		if (
			touchGuard !== undefined ||
			getCoreState(ctx).lifecycle === "disposed"
		) {
			return;
		}
		const guard = Scope.forkUnsafe(ctx.scope);
		touchGuard = guard;
		function checkActiveGuard(): boolean {
			return (
				touchGuard === guard &&
				getCoreState(ctx).lifecycle !== "disposed"
			);
		}
		function handleScrollOrCancel(): void {
			if (checkActiveGuard()) {
				end("touch");
			}
		}
		const attached = Result.try(() => {
			const attach = ctx.host.attachTouchCancelGuard;
			if (checkActiveGuard()) {
				return attach?.call(ctx.host, handleScrollOrCancel);
			}
			return undefined;
		});
		if (Result.isFailure(attached)) {
			handleScrollOrCancel();
			reportFailure(ctx, "link", attached.failure);
			return;
		}
		if (attached.success === undefined) {
			if (touchGuard === guard) {
				touchGuard = undefined;
				closeScope(guard);
			}
			return;
		}
		addSyncFinalizer(guard, attached.success, (cause) =>
			reportFailure(ctx, "link", cause),
		);
	}

	return {
		start: (source, delayMillis) => {
			if (getCoreState(ctx).lifecycle === "disposed") {
				return;
			}
			if (source !== "touch") {
				const validatedDelay = validatePrefetchDelayMillis(delayMillis);
				if (Result.isFailure(validatedDelay)) {
					reportFailure(ctx, "link", validatedDelay.failure);
					return;
				}
				sources.add(source);
				if (state.kind !== "idle") {
					return;
				}
				const pending: IntentState = {
					kind: "delayed",
					timer: ctx.runtime.createTimerHandle(),
				};
				state = pending;
				pending.timer.schedule(
					validatedDelay.success,
					() => startHold(pending),
					(cause) => failIntent(pending, cause),
				);
				return;
			}
			const pending = state;
			sources.add(source);
			attachTouchLeakGuard();
			if (!sources.has(source) || !checkIntentCurrent(pending)) {
				return;
			}
			if (pending.kind === "delayed") {
				pending.timer.cancel();
			} else if (pending.kind !== "idle") {
				return;
			}
			startHold(pending);
		},
		end,
		cancelPointer: () => {
			sources.delete("hover");
			end("touch");
		},
		reset,
	};
}
