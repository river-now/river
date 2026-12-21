import * as Effect from "effect/Effect";
import * as Fiber from "effect/Fiber";
import type { ClientCtx } from "./ctx.ts";
import { AssetPreloadError } from "./errors.ts";
import { readAssetPreload } from "./read-page.ts";
import { recordBuildSkewAndRetire } from "./route-cache.ts";

/**
 * Asks the server for the assets that it discloses for the page at `url` and
 * starts their low-priority downloads. The client skips downloads for
 * redirects, non-Vorma responses, and pages with no disclosed assets. Build skew
 * retires the route caches, as it does for a prefetch, and fails the preload.
 */
export function preloadAssetsEffect(
	ctx: ClientCtx,
	input: { readonly url: URL },
): Effect.Effect<void, AssetPreloadError> {
	return Effect.gen(function* () {
		if (ctx.host.moduleDelivery === "bundled") {
			return;
		}
		const scope = ctx.generation.scope;
		const read = yield* Effect.acquireUseRelease(
			Effect.forkIn(readAssetPreload(ctx, input), scope),
			Fiber.join,
			(fiber) => Fiber.interrupt(fiber),
		);
		if (
			scope !== ctx.generation.scope ||
			ctx.decisions.lifecycle === "disposed"
		) {
			return yield* Effect.interrupt;
		}
		switch (read.kind) {
			case "payload":
				ctx.host.preloadAssets(read.payload);
				return;
			case "redirect":
			case "document":
				return;
			case "build-skew":
				recordBuildSkewAndRetire(ctx, read.skew);
				ctx.replacePendingPageReads();
				return yield* new AssetPreloadError({
					reason: "failed",
					msg: "The server runs another build.",
					cause: read.skew,
				});
			case "failure":
				return yield* new AssetPreloadError({
					reason: "failed",
					msg: "The asset preload request failed.",
					cause: read.cause,
				});
		}
	});
}
