import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import { holdPrefetch } from "./route-cache.ts";
import { addSyncFinalizer, closeScope, MAX_TIMER_MILLIS } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import { checkNavigableOrigin } from "./targets.ts";

/*
The intent that holds a prefetch while a pointer or focus rests on a link,
or while a touch tap starts on a link, without depending on a renderer or DOM.
Pointer modality lives on `ClientCtx` (updated by the active `NavigationHost`)
and resets on client disposal. Intent delay timers run through `ctx.runtime`.
*/

/** Per-link prefetch intent controller bound to one client instance. */
export type LinkIntent = {
	/** Starts a prefetch hold after the delay, or 100 ms when omitted (`0` for immediate touch prefetch). */
	readonly start: (
		source: "pointer" | "focus" | "touch",
		delayMillis: number | undefined,
	) => void;
	/** Records that the pointer or focus left; a pointer leaving during touch input is ignored unless touch itself ends. */
	readonly end: (source: "pointer" | "focus" | "touch") => void;
	/** Releases pointer and touch interest when the host cancels its gesture or scrolls. */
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
	const timer = ctx.runtime.createTimerHandle();
	type IntentState =
		| { readonly kind: "idle" }
		| { readonly kind: "delayed" }
		| { readonly kind: "starting" }
		| { readonly kind: "holding"; readonly release: () => void };
	let state: IntentState = { kind: "idle" };
	const sources = new Set<"pointer" | "focus" | "touch">();
	let touchGuard: Scope.Closeable | undefined;

	function detachTouchCleanup(): void {
		if (touchGuard !== undefined) {
			const active = touchGuard;
			touchGuard = undefined;
			closeScope(active);
		}
	}

	function startHold(pending: IntentState): void {
		if (state !== pending) {
			return;
		}
		const starting = { kind: "starting" } as const;
		state = starting;
		const href = input.getHref();
		if (state !== starting) {
			return;
		}
		if (href === undefined) {
			state = { kind: "idle" };
			return;
		}
		const baseHref = ctx.host.getCurrentHref();
		const url = Result.try(() => new URL(href, baseHref));
		if (
			Result.isFailure(url) ||
			!checkNavigableOrigin(url.success, baseHref)
		) {
			state = { kind: "idle" };
			return;
		}
		const release = holdFn(url.success);
		if (state !== starting) {
			release();
			return;
		}
		state = { kind: "holding", release };
	}

	function releaseHold(): void {
		detachTouchCleanup();
		const previous = state;
		state = { kind: "idle" };
		if (previous.kind === "delayed") {
			timer.cancel();
		} else if (previous.kind === "holding") {
			previous.release();
		}
	}

	function releaseSource(source: "pointer" | "focus" | "touch"): void {
		sources.delete(source);
		if (sources.size === 0) {
			releaseHold();
		}
	}

	function attachTouchLeakGuard(): void {
		if (
			touchGuard !== undefined ||
			ctx.host.attachTouchCancelGuard === undefined ||
			getCoreState(ctx).lifecycle === "disposed"
		) {
			return;
		}
		function handleScrollOrCancel(): void {
			sources.delete("pointer");
			sources.delete("touch");
			if (sources.size === 0) {
				releaseHold();
			} else {
				detachTouchCleanup();
			}
		}
		const guard = Scope.forkUnsafe(ctx.scope);
		touchGuard = guard;
		addSyncFinalizer(
			guard,
			ctx.host.attachTouchCancelGuard(handleScrollOrCancel),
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
				if (ctx.pointerModality === "touch") {
					attachTouchLeakGuard();
				}
				if (state.kind !== "idle") {
					return;
				}
				const pending: IntentState = { kind: "delayed" };
				state = pending;
				timer.schedule(validatedDelay.success, () => {
					startHold(pending);
				});
				return;
			}
			sources.add(source);
			attachTouchLeakGuard();
			// A touch can first produce pointerenter and arm the hover delay.
			if (state.kind === "delayed") {
				timer.cancel();
			} else if (state.kind !== "idle") {
				return;
			}
			startHold(state);
		},
		end: (source) => {
			if (source === "pointer" && ctx.pointerModality === "touch") {
				if (sources.has("pointer") || state.kind !== "idle") {
					attachTouchLeakGuard();
				}
				return;
			}
			releaseSource(source);
		},
		cancelPointer: () => {
			detachTouchCleanup();
			sources.delete("touch");
			releaseSource("pointer");
		},
		reset: () => {
			sources.clear();
			releaseHold();
		},
	};
}
