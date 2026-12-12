import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type { ClientCtx, MountRootTeardown, RendererOwnership } from "./ctx.ts";

function getRendererOwnership(ctx: ClientCtx): RendererOwnership {
	return ctx.rendererOwnership;
}

function unmount(unmountFn: MountRootTeardown): Effect.Effect<void> {
	return Effect.suspend(() => {
		const result = unmountFn();
		if (result === undefined) {
			return Effect.void;
		}
		return Effect.isEffect(result) ? result : Effect.promise(() => result);
	}).pipe(
		Effect.catchCause((cause) => {
			return Effect.sync(() => {
				console.error(
					"The renderer could not unmount.",
					Cause.squash(cause),
				);
			});
		}),
	);
}

/** Mounting owns a returned root even when disposal reenters the mount callback. */
export function mountRenderer<MountTarget>(
	ctx: ClientCtx,
	target: MountTarget,
): Result.Result<void, unknown> {
	if (ctx.rendererOwnership.kind !== "unmounted") {
		return Result.fail(
			new Error("The renderer cannot mount in its ownership state."),
		);
	}
	const mounting = { kind: "mounting" } as const;
	ctx.rendererOwnership = mounting;
	const mounted = Result.try(() => ctx.renderer.mountRoot(target));
	const ownership = getRendererOwnership(ctx);
	if (ownership.kind === "closing") {
		Deferred.doneUnsafe(
			ownership.root,
			Effect.succeed(
				Result.isSuccess(mounted) ? mounted.success : undefined,
			),
		);
		return Result.fail(
			new Error("The client was disposed while its renderer mounted."),
		);
	}
	if (Result.isFailure(mounted)) {
		ctx.rendererOwnership = { kind: "unmounted" };
		return Result.fail(mounted.failure);
	}
	ctx.rendererOwnership = { kind: "mounted", unmountFn: mounted.success };
	return Result.succeed(undefined);
}

/** The client starts disposal once. If mountRoot is still running, wait for its return. */
export function closeRendererEffect(ctx: ClientCtx): Effect.Effect<void> {
	return Effect.gen(function* () {
		const ownership = ctx.rendererOwnership;
		if (ownership.kind === "mounting") {
			const root = Deferred.makeUnsafe<MountRootTeardown | undefined>();
			ctx.rendererOwnership = { kind: "closing", root };
			const unmountFn = yield* Deferred.await(root);
			if (unmountFn !== undefined) {
				yield* unmount(unmountFn);
			}
		} else if (ownership.kind === "mounted") {
			yield* unmount(ownership.unmountFn);
		}
		ctx.rendererOwnership = { kind: "closed" };
	});
}
