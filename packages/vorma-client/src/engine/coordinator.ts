import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import { CLIENT_SERVICE_IDS } from "../protocol/contract.ts";
import type {
	AnyApiEndpointCall,
	ClientServices,
	NavTarget,
	RejectUndeclaredOptions,
} from "../protocol/generated-types.ts";
import { applicationContextsAtom } from "./atoms.ts";
import type { ClientCtx } from "./ctx.ts";
import { ClientUnavailableError } from "./errors.ts";
import type {
	ApiEndpointError,
	AssetPreloadError,
	InvalidTargetError,
	NavError,
	PrefetchError,
	RevalidationError,
} from "./errors.ts";
import { toTargetHref } from "./targets.ts";
import type {
	ApiEndpointSuccess,
	ClientEvent,
	InvalidateClientDataOptions,
	NavOptions,
	NavResult,
	PrefetchResult,
	RevalidationResult,
	SyncUrlOptions,
	VormaClientService,
} from "./types.ts";

/**
 * Effect service representing the mounted Vorma browser client.
 * Supplied automatically by `createVormaClient(...).layer`, `clientRuntime`,
 * and Effect UI mounts.
 */
export class VormaClient extends Context.Service<
	VormaClient,
	VormaClientService
>()(CLIENT_SERVICE_IDS.vormaClient) {}

/** Internal service exposing `ClientCtx` to `createQueryAtom` and adapters inside the same `AtomRegistry`. */
export class VormaInternalCtx extends Context.Service<
	VormaInternalCtx,
	ClientCtx
>()(CLIENT_SERVICE_IDS.clientCtx) {}

/**
 * Per-registry Effect `AtomRuntime` providing `VormaClient`, `AtomRegistry`,
 * and the application's configured `services`. Reads its context from the
 * active `AtomRegistry` (with zero module globals) and fails with
 * `ClientUnavailableError` when run outside a mounted Vorma client.
 */
export const clientRuntime: Atom.AtomRuntime<
	// oxlint-disable-next-line typescript/no-redundant-type-constituents -- ClientServices is augmented in generated app types.
	VormaClient | AtomRegistry.AtomRegistry | ClientServices,
	ClientUnavailableError
> = Atom.runtime((get) => {
	return Option.match(get(applicationContextsAtom), {
		onNone: () => {
			return Layer.effectContext(
				Effect.fail(
					new ClientUnavailableError({
						msg: "No mounted Vorma client is available in this AtomRegistry.",
					}),
				),
			);
		},
		onSome: (contexts) => Layer.succeedContext(contexts),
	}) as Layer.Layer<
		// oxlint-disable-next-line typescript/no-redundant-type-constituents -- ClientServices is augmented in generated app types.
		VormaClient | AtomRegistry.AtomRegistry | ClientServices,
		ClientUnavailableError
	>;
});

/** Navigates the mounted Vorma client to a typed route target or raw href. */
export function navigate(
	target: NavTarget & NavOptions,
): Effect.Effect<NavResult, NavError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.navigate(target);
	});
}

/** Moves browser history by `delta` entries (`0` is a no-op; does not await `popstate`). */
export function go(delta: number): Effect.Effect<void, NavError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.go(delta);
	});
}

/** Moves one entry back in browser history without awaiting `popstate`. */
export function back(): Effect.Effect<void, NavError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.back();
	});
}

/** Moves one entry forward in browser history without awaiting `popstate`. */
export function forward(): Effect.Effect<void, NavError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.forward();
	});
}

/** Prefetches a destination and can run server and client loaders.
 * Interrupt the fiber to cancel the prefetch. */
export function prefetch(
	target: NavTarget,
): Effect.Effect<PrefetchResult, PrefetchError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.prefetch(target);
	});
}

/**
 * Starts low-priority downloads without running server or client loaders.
 * The server must opt in with `AppBuilder::enable_asset_preloading()`.
 * Otherwise the request completes without starting downloads.
 * Middleware and strict search checks still apply when enabled. A server loader can
 * later reject a view even if the browser has downloaded its assets.
 * Interrupt the fiber to cancel the server request.
 */
export function preloadAssets(
	target: NavTarget,
): Effect.Effect<void, AssetPreloadError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.preloadAssets(target);
	});
}

/** Triggers a revalidation of the committed page and all active query atoms. */
export function revalidate(options?: {
	readonly skipWorkIndicator?: boolean;
}): Effect.Effect<RevalidationResult, RevalidationError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.revalidate(options);
	});
}

/** Invalidates cached client data (full or scoped) and revalidates unless `skipRevalidate` is set. */
export function invalidateClientData(
	options?: InvalidateClientDataOptions,
): Effect.Effect<RevalidationResult, RevalidationError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.invalidateClientData(options);
	});
}

/** Calls a declared API query or mutation endpoint with typed output and error channels. */
export function callApiEndpoint<const Call extends AnyApiEndpointCall>(
	call: Call & RejectUndeclaredOptions<Call>,
): Effect.Effect<
	ApiEndpointSuccess<Call>,
	ApiEndpointError<Call>,
	VormaClient
> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.callApiEndpoint(call as never) as Effect.Effect<
			ApiEndpointSuccess<Call>,
			ApiEndpointError<Call>
		>;
	});
}

/** Includes any Effect in the mounted client's work indicator until it succeeds, fails, or is interrupted. */
export function trackWork<A, E, R>(
	effect: Effect.Effect<A, E, R>,
): Effect.Effect<A, E, R | VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.trackWork(effect);
	});
}

/** Streams settled API endpoint calls and reported client failures from the mounted client. */
export function observeClientEvents(): Stream.Stream<
	ClientEvent,
	never,
	VormaClient
> {
	return Stream.unwrap(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return client.events;
		}),
	);
}

/** Synchronizes the browser URL to a stream of page targets; independent navigation cancels pending debounces. */
export function syncUrl<E, R>(
	options: SyncUrlOptions<E, R>,
): Effect.Effect<void, E | NavError, R | VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.syncUrl(options);
	});
}

/** Pure stateless href encoder for a navigation target. */
export function toHref(
	target: NavTarget,
): Result.Result<string, InvalidTargetError> {
	return toTargetHref(target);
}
