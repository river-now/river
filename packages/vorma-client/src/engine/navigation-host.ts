import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type { ClientCtx } from "./ctx.ts";
import { NavError } from "./errors.ts";
import { reportFailure } from "./events.ts";
import type { RawTarget } from "./generated-types.ts";
import { checkReturnedToDepartedEntry, mountedEntry } from "./history.ts";
import type {
	HostDocumentLoadResult,
	HostHistoryEntry,
	HostScrollPosition,
} from "./host.ts";
import { runHistoryEffect, runHostEffect } from "./host.ts";
import type { ResolvedTarget } from "./targets.ts";
import { resolveTarget } from "./targets.ts";

/** Keep synchronous host exceptions separate from a reported history movement. */
export function requestDocumentLoad(
	ctx: ClientCtx,
	input: Parameters<ClientCtx["host"]["leaveDocument"]>[0],
): HostDocumentLoadResult {
	return runHistoryEffect(() => ctx.host.leaveDocument(input));
}

/** A rollback can outlive its navigation. The arrival may itself start
 * another rollback. Verify the actual entry before a background handoff.
 * The caller must still check ownership after these host calls. */
export function awaitMountedHistoryEntry(
	ctx: ClientCtx,
): Effect.Effect<HostHistoryEntry, unknown> {
	return Effect.gen(function* () {
		while (true) {
			const arrival = ctx.nextHistoryArrival;
			const returning = Result.try(() =>
				ctx.host.checkReturningHistory(),
			);
			if (Result.isFailure(returning)) {
				return yield* Effect.fail(returning.failure);
			}
			if (!returning.success) {
				break;
			}
			yield* Deferred.await(arrival);
		}
		const frame = ctx.coreState.frame;
		if (frame === undefined || ctx.decisions.lifecycle !== "ready") {
			return yield* Effect.interrupt;
		}
		const observed = runHostEffect(() => ctx.host.readHistoryEntry());
		if (Result.isFailure(observed)) {
			return yield* Effect.fail(observed.failure);
		}
		if (
			!checkReturnedToDepartedEntry({
				departed: mountedEntry(frame),
				arrived: observed.success,
			})
		) {
			return yield* Effect.fail(
				new Error(
					"The host no longer occupies the mounted history entry.",
				),
			);
		}
		return observed.success;
	});
}

/** Never resolve a relative target or admit an origin against a guessed URL. */
export function readNavigationBaseHref(
	ctx: ClientCtx,
): Result.Result<string, NavError> {
	const href = Result.try(() => new URL(ctx.host.getCurrentHref()).href);
	return Result.isSuccess(href)
		? Result.succeed(href.success)
		: Result.fail(
				new NavError({
					stage: "target",
					msg: "The host's current URL is unavailable.",
					cause: href.failure,
				}),
			);
}

/** Resolve against one host snapshot. Navigation, prefetch, URL
 * synchronization and their testing counterparts share these failures. */
export function resolveNavigationTarget(
	ctx: ClientCtx,
	target: RawTarget,
): Result.Result<ResolvedTarget & { readonly baseHref: string }, NavError> {
	const base = readNavigationBaseHref(ctx);
	if (Result.isFailure(base)) {
		return Result.fail(base.failure);
	}
	const resolved = resolveTarget(target, base.success);
	return Result.isFailure(resolved)
		? Result.fail(
				new NavError({
					stage: "target",
					msg: resolved.failure,
					cause: new Error(resolved.failure),
				}),
			)
		: Result.succeed({ baseHref: base.success, ...resolved.success });
}

/** Scroll is ancillary. Losing a position must never strand a writer, caller
 * or finalizer. A host read can itself navigate or release the current page. */
export function rememberDepartureScroll(
	ctx: ClientCtx,
	entryKey: string,
): void {
	const { navigation, navigationIntent } = ctx.decisions;
	const remembered = Result.try(() => {
		const position = ctx.host.readScrollPosition();
		if (
			ctx.decisions.navigation === navigation &&
			ctx.decisions.navigationIntent === navigationIntent &&
			ctx.coreState.frame?.entryKey === entryKey
		) {
			ctx.host.rememberScroll(entryKey, position);
		}
	});
	if (Result.isFailure(remembered)) {
		reportFailure(ctx, "nav", remembered.failure);
	}
}

export function recallEntryScroll(
	ctx: ClientCtx,
	entryKey: string | undefined,
): HostScrollPosition | undefined {
	if (entryKey === undefined) {
		return undefined;
	}
	const recalled = Result.try(() => ctx.host.recallScroll(entryKey));
	if (Result.isFailure(recalled)) {
		reportFailure(ctx, "nav", recalled.failure);
		return undefined;
	}
	return recalled.success;
}
