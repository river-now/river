import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import type { ClientCtx, MountRootTeardown, RendererOwnership } from "./ctx.ts";

function getRendererOwnership(ctx: ClientCtx): RendererOwnership {
	return ctx.rendererOwnership;
}

function unmount(unmountFn: MountRootTeardown): Effect.Effect<void, unknown> {
	return Effect.suspend(() => {
		const result = unmountFn();
		if (result === undefined) {
			return Effect.void;
		}
		return Effect.isEffect(result) ? result : Effect.promise(() => result);
	});
}

function closeMount(scope: Scope.Closeable): Effect.Effect<void> {
	return Scope.close(scope, Exit.void).pipe(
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
	const scope = Scope.makeUnsafe("sequential");
	ctx.rendererOwnership = { kind: "mounting" };
	const mounted = Result.try(() => {
		const teardown = ctx.renderer.mountRoot(target, scope);
		if (teardown !== undefined) {
			Effect.runSync(
				Scope.addFinalizer(scope, unmount(teardown).pipe(Effect.orDie)),
			);
		}
	});
	const ownership = getRendererOwnership(ctx);
	if (ownership.kind === "closing") {
		Deferred.doneUnsafe(ownership.root, Effect.succeed(scope));
		return Result.fail(
			new Error("The client was disposed while its renderer mounted."),
		);
	}
	ctx.rendererOwnership = { kind: "acquired", scope };
	return mounted;
}

/** The client starts disposal once. If mountRoot is still running, wait for its return. */
export function closeRendererEffect(ctx: ClientCtx): Effect.Effect<void> {
	return Effect.gen(function* () {
		const ownership = ctx.rendererOwnership;
		if (ownership.kind === "mounting") {
			const root = Deferred.makeUnsafe<Scope.Closeable>();
			ctx.rendererOwnership = { kind: "closing", root };
			yield* closeMount(yield* Deferred.await(root));
		} else if (ownership.kind === "acquired") {
			yield* closeMount(ownership.scope);
		}
		ctx.rendererOwnership = { kind: "closed" };
	});
}
