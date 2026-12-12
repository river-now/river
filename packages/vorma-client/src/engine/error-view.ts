import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import type { ErrorViewAssets } from "../protocol/wire.ts";
import type { FrameError } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import { checkErrorView } from "./views.ts";

/** Preserve the original failure if its error module cannot load. */
export function prepareErrorView(
	ctx: ClientCtx,
	failure: FrameError | undefined,
	assets: ErrorViewAssets | undefined,
): Effect.Effect<FrameError | undefined, never, Scope.Scope> {
	if (failure === undefined || assets === undefined) {
		return Effect.succeed(failure);
	}
	return Effect.gen(function* () {
		const loadModule = ctx.options.loadModuleFn ?? ctx.host.loadModule;
		const css = yield* ctx.host.prepareStylesheets(assets.cssBundles ?? []);
		const imported = yield* Effect.result(
			Effect.tryPromise({
				try: () => loadModule(assets.importUrl),
				catch: (cause) => cause,
			}),
		);
		if (Result.isFailure(imported)) {
			reportFailure(ctx, "error-view", imported.failure);
			return failure;
		}
		const module = imported.success;
		const exported: unknown =
			typeof module === "object" && module !== null && "default" in module
				? module.default
				: undefined;
		const definitions: ReadonlyArray<unknown> = Array.isArray(exported)
			? exported
			: [exported];
		const view = definitions
			.filter(checkErrorView)
			.find((candidate) => candidate.pattern === assets.pattern);
		if (view === undefined) {
			reportFailure(
				ctx,
				"error-view",
				new Error(
					`Missing error view for ${assets.pattern} in ${assets.importUrl}.`,
				),
			);
			return failure;
		}
		yield* css.ready;
		return {
			...failure,
			presentation: {
				component: view.component,
				stylesheets: css.stylesheets,
			},
		};
	});
}
