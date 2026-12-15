import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import type { BootMetadata, ClientCtx } from "./ctx.ts";
import { getCoreState } from "./state.ts";

/**
 * The document's build metadata. Every caller runs after boot has read it:
 * page reads start only while the client is ready, and an endpoint call builds
 * its request only while the client is ready or after `awaitBootMetadata`
 * succeeded with true. A call before that point is a defect in the client, so
 * it throws.
 */
export function getBootMetadata(ctx: ClientCtx): BootMetadata {
	const state = ctx.bootMetadata;
	if (state.kind !== "read") {
		throw new Error(
			"Boot metadata must be read before request or page preparation.",
		);
	}
	return state.metadata;
}

/** Records the metadata that boot read and completes pending metadata waiters with true. */
export function recordBootMetadata(
	ctx: ClientCtx,
	metadata: BootMetadata,
): void {
	const state = ctx.bootMetadata;
	if (state.kind !== "unread") {
		return;
	}
	ctx.bootMetadata = { kind: "read", metadata };
	Deferred.doneUnsafe(state.deferred, Effect.succeed(true));
}

/** Records that the metadata will not be read, because boot failed first or the client was disposed, and completes pending metadata waiters with false. */
export function closeBootMetadata(ctx: ClientCtx): void {
	const state = ctx.bootMetadata;
	if (state.kind !== "unread") {
		return;
	}
	ctx.bootMetadata = { kind: "unavailable" };
	Deferred.doneUnsafe(state.deferred, Effect.succeed(false));
}

/** Marks the boot lifecycle as settled with `ready` (true on ready, false on failure or disposal). */
export function settleBoot(ctx: ClientCtx, ready: boolean): void {
	Deferred.doneUnsafe(ctx.bootSettled, Effect.succeed(ready));
}

/** Succeeds with true once boot has read the metadata, and false when it never will. */
export function awaitBootMetadata(ctx: ClientCtx): Effect.Effect<boolean> {
	return Effect.suspend(() => {
		const state = ctx.bootMetadata;
		if (state.kind !== "unread") {
			return Effect.succeed(state.kind === "read");
		}
		return Deferred.await(state.deferred);
	});
}

/** Waits for the first commit and interrupts if boot fails or the client is disposed. */
export function awaitReady(ctx: ClientCtx): Effect.Effect<void> {
	return Effect.suspend(() => {
		const lifecycle = getCoreState(ctx).lifecycle;
		if (lifecycle !== "pre-boot" && lifecycle !== "booting") {
			return lifecycle === "ready" ? Effect.void : Effect.interrupt;
		}
		return Effect.flatMap(Deferred.await(ctx.bootSettled), (ready) => {
			return ready && getCoreState(ctx).lifecycle === "ready"
				? Effect.void
				: Effect.interrupt;
		});
	});
}
