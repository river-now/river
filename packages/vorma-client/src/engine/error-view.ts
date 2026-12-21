import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import type { ErrorViewReference } from "../protocol/wire.ts";
import type { FrameError } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import type { HostStylesheetSet } from "./host.ts";
import { selectModuleLoader, selectView } from "./modules.ts";
import { checkErrorView } from "./views.ts";

export function resolveBundledErrorView(
	ctx: ClientCtx,
	failure: FrameError,
): FrameError {
	const { host } = ctx;
	if (host.moduleDelivery !== "bundled") {
		return failure;
	}
	const { pattern } = failure;
	if (pattern === undefined) {
		return failure;
	}
	const result = Result.try(() => host.resolveResidentErrorView?.(pattern));
	if (Result.isFailure(result)) {
		reportFailure(ctx, "error-view", result.failure);
		return failure;
	}
	const view = result.success;
	if (!checkErrorView(view) || view.pattern !== pattern) {
		if (view !== undefined) {
			reportFailure(
				ctx,
				"error-view",
				new Error(`Invalid resident error view for ${pattern}.`),
			);
		}
		return failure;
	}
	return {
		...failure,
		presentation: { component: view.component, stylesheets: [] },
	};
}

/** Preserve the original failure if its error module cannot load. */
export function prepareErrorView(
	ctx: ClientCtx,
	failure: FrameError | undefined,
	assets: ErrorViewReference | undefined,
	initialStylesheets?: HostStylesheetSet,
): Effect.Effect<FrameError | undefined, never, Scope.Scope> {
	if (failure === undefined) {
		return Effect.succeed(failure);
	}
	return Effect.gen(function* () {
		if (ctx.host.moduleDelivery === "bundled") {
			return resolveBundledErrorView(ctx, failure);
		}
		if (assets?.importUrl === undefined) {
			return failure;
		}
		const loadModule = selectModuleLoader(
			ctx.host,
			ctx.options.loadModuleFn,
		);
		// The initial document already applied the server error's CSS. Keep
		// those handles even if an edit changed their URLs during boot.
		const bundles = assets.cssBundles ?? [];
		const initial =
			initialStylesheets &&
			new Map(initialStylesheets.map((sheet) => [sheet.bundle, sheet]));
		const css =
			initial && bundles.every((bundle) => initial.has(bundle))
				? {
						stylesheets: [...new Set(bundles)].map((bundle) =>
							initial.get(bundle)!,
						),
						ready: Effect.void,
					}
				: yield* ctx.host.prepareStylesheets(bundles);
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
		const view = selectView({
			imported: imported.success,
			pattern: assets.pattern,
			checkViewFn: checkErrorView,
		});
		if (Result.isFailure(view)) {
			reportFailure(
				ctx,
				"error-view",
				new Error(`${assets.importUrl}: ${view.failure}.`),
			);
			return failure;
		}
		yield* css.ready;
		return {
			...failure,
			presentation: {
				component: view.success.component,
				stylesheets: css.stylesheets,
			},
		};
	});
}
