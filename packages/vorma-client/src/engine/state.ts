import * as Result from "effect/Result";
import { coreStateAtom } from "./atoms.ts";
import type { CoreSlices, CoreState } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import type { BuildSkew } from "./types.ts";

/** Reads the client's current internal state safely, even after registry disposal. */
export function getCoreState(ctx: ClientCtx): CoreState {
	return ctx.coreState;
}

/** Writes the client's internal state into its `AtomRegistry`, isolating subscriber errors. */
export function writeCoreState(ctx: ClientCtx, next: CoreState): void {
	if (ctx.coreState === next || ctx.coreState.lifecycle === "disposed") {
		return;
	}
	const previous = ctx.coreState;
	ctx.coreState = next;
	if (
		previous.frame !== next.frame ||
		next.lifecycle === "disposed" ||
		previous.revalidation.phase !== next.revalidation.phase
	) {
		ctx.syncLiveInvalidation();
	}
	const notified = Result.try(() => {
		ctx.registry.set(coreStateAtom, next);
	});
	if (Result.isFailure(notified)) {
		reportFailure(ctx, "listener", notified.failure);
	}
}

/** Changes selected fields of the internal state and publishes derived atoms. */
export function patchState(ctx: ClientCtx, patch: Partial<CoreSlices>): void {
	updateState(ctx, (state) => {
		return { ...state, ...patch };
	});
}

/** Replaces the internal state and publishes derived atoms unless the client is disposed. */
export function updateState(
	ctx: ClientCtx,
	updateFn: (state: CoreState) => CoreState,
): void {
	const current = getCoreState(ctx);
	if (current.lifecycle === "disposed") {
		return;
	}
	writeCoreState(ctx, updateFn(current));
}

/** Record the latest mismatch. An endpoint response can come from another
 * build without invalidating the mounted layout or its local routes. */
export function reportBuildSkew(ctx: ClientCtx, skew: BuildSkew): void {
	const previous = getCoreState(ctx).buildSkew;
	if (
		previous !== undefined &&
		previous.requestKind === skew.requestKind &&
		previous.requestedHref === skew.requestedHref &&
		previous.serverBuildId === skew.serverBuildId &&
		previous.status === skew.status
	) {
		return;
	}
	patchState(ctx, { buildSkew: skew });
}
