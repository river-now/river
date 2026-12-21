import * as Result from "effect/Result";
import { writeCoreState } from "./atoms.ts";
import type { CommittedFrame, CoreSlices, CoreState } from "./core-state.ts";
import type { ClientCtx, NavExit } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import { deriveRevalidationSlice } from "./freshness.ts";
import { selectNavSource } from "./navigation-history.ts";
import type { BuildSkew, PendingNav } from "./types.ts";

/** Reads the client's current internal state safely, even after registry disposal. */
export function getCoreState(ctx: ClientCtx): CoreState {
	return ctx.coreState;
}

/** Report observer failures without interrupting other observers,
 * publication, or cleanup. */
export function notifyObserver(ctx: ClientCtx, notifyFn: () => void): void {
	const notified = Result.try(notifyFn);
	if (Result.isFailure(notified)) {
		reportFailure(ctx, "listener", notified.failure);
	}
}

type Snapshot = CoreSlices & { readonly frame: CommittedFrame | undefined };

/** Public atoms observe the last complete frame. Only the transition that
 * authorized publication determines its lifecycle. */
function projectState(ctx: ClientCtx, snapshot: Snapshot): CoreState {
	const { lifecycle } = ctx.decisions;
	switch (lifecycle) {
		case "ready":
			if (snapshot.frame === undefined) {
				throw new Error("A ready client requires a committed frame.");
			}
			return { ...snapshot, lifecycle, frame: snapshot.frame };
		case "pre-boot":
		case "booting":
			return { ...snapshot, lifecycle, frame: undefined };
		case "disposed":
			return { ...snapshot, lifecycle };
	}
}

export function publishLifecycle(ctx: ClientCtx, snapshot: CoreState): void {
	installCoreState(ctx, snapshot)();
}

/** Project the current navigation or accepted handoff without calling out to the host during publication. */
function deriveNavSlice(input: {
	readonly ctx: ClientCtx;
	readonly current: PendingNav | undefined;
}): PendingNav | undefined {
	const { ctx, current } = input;
	const slot = ctx.decisions.navigation;
	if (slot.kind === "idle" || slot.kind === "unrestored") {
		return undefined;
	}
	const nav =
		slot.kind === "handoff"
			? slot.nav
			: {
					href: slot.plan.intent.href,
					source: selectNavSource(slot.plan.role),
					skipWorkIndicator: slot.plan.intent.skipWorkIndicator,
				};
	return current !== undefined &&
		current.href === nav.href &&
		current.source === nav.source &&
		current.skipWorkIndicator === nav.skipWorkIndicator
		? current
		: nav;
}

/** A layer can become idle when navigation takes over a refresh. Publish
 * the frame, pending navigation, and refresh status from the same transition. */
export function publishPageState(
	ctx: ClientCtx,
	input: {
		readonly frame?: CommittedFrame;
		readonly lastNavResult?: NavExit;
		readonly beforeNotifyFn?: () => void;
	} = {},
): void {
	const current = getCoreState(ctx);
	const frame = input.frame ?? current.frame;
	const lastNavResult = input.lastNavResult ?? current.lastNavResult;
	const nav = deriveNavSlice({ ctx, current: current.nav });
	const revalidation = deriveRevalidationSlice({
		facts: ctx.decisions.freshness,
		current: current.revalidation,
	});
	const notify = installCoreState(
		ctx,
		frame === current.frame &&
			lastNavResult === current.lastNavResult &&
			nav === current.nav &&
			revalidation === current.revalidation
			? current
			: { ...current, frame, lastNavResult, nav, revalidation },
	);
	try {
		input.beforeNotifyFn?.();
	} finally {
		notify();
	}
}

/** Bind a frame and all its owners before a host hook or registry listener
 * can start another transition. A newer publication takes precedence. */
function installCoreState(ctx: ClientCtx, snapshot: Snapshot): () => void {
	const previous = ctx.coreState;
	if (
		previous.lifecycle === "disposed" ||
		(previous === snapshot &&
			previous.lifecycle === ctx.decisions.lifecycle)
	) {
		return () => undefined;
	}
	const next = projectState(ctx, snapshot);
	ctx.coreState = next;
	if (
		previous.frame !== next.frame ||
		next.lifecycle === "disposed" ||
		previous.revalidation.phase !== next.revalidation.phase
	) {
		ctx.syncLiveInvalidation();
	}
	return () => {
		if (ctx.coreState === next) {
			// A derived atom can combine several projections of this snapshot.
			notifyObserver(ctx, () => {
				writeCoreState(ctx.registry, next);
			});
		}
		// Application batches can defer atom listeners beyond a synchronous
		// render acknowledgment. Deliver each frame directly, and stop if a
		// listener publishes a newer frame or ends the session.
		if (previous.frame === next.frame || ctx.frameListeners.size === 0) {
			return;
		}
		for (const listener of Array.from(ctx.frameListeners)) {
			if (
				ctx.coreState.frame !== next.frame ||
				ctx.coreState.lifecycle !== next.lifecycle
			) {
				return;
			}
			if (ctx.frameListeners.has(listener)) {
				notifyObserver(ctx, () => listener(next.frame));
			}
		}
	};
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
	updateFn: (state: CoreState) => Snapshot,
): void {
	const current = getCoreState(ctx);
	if (current.lifecycle === "disposed") {
		return;
	}
	installCoreState(ctx, updateFn(current))();
}

export function syncDeferredMutationRefresh(ctx: ClientCtx): void {
	const hasDeferredMutationRefresh =
		ctx.decisions.deferredMutationRefresh !== undefined;
	if (
		getCoreState(ctx).hasDeferredMutationRefresh !==
		hasDeferredMutationRefresh
	) {
		patchState(ctx, { hasDeferredMutationRefresh });
	}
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
