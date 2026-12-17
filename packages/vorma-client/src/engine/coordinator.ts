import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import { CLIENT_SERVICE_IDS } from "../protocol/contract.ts";
import { applicationContextsAtom } from "./atoms.ts";
import type { ClientCtx } from "./ctx.ts";
import type { ApiEndpointStreamOptions } from "./endpoint-stream.ts";
import { clientUnavailableError } from "./errors.ts";
import type {
	ApiEndpointError,
	AssetPreloadError,
	ClientUnavailableError,
	InvalidTargetError,
	NavError,
	PrefetchError,
	RevalidationError,
} from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type {
	AnyApiEndpointCall,
	ApiEndpointSelector,
	CheckedStreamApiEndpointCall,
	NavTarget,
} from "./generated-types.ts";
import { toTargetHref } from "./targets.ts";
import type {
	ApiEndpointSuccess,
	ClientEvent,
	InvalidateClientDataOptions,
	RevalidationOptions,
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
	VormaClientService<RuntimeApp>
>()(CLIENT_SERVICE_IDS.vormaClient) {}

/** Internal service exposing `ClientCtx` to `createQueryAtom` and UI adapters inside the same `AtomRegistry`. */
export class VormaInternalCtx extends Context.Service<
	VormaInternalCtx,
	ClientCtx
>()(CLIENT_SERVICE_IDS.clientCtx) {}

/**
 * Each registry has an Effect `AtomRuntime` that provides `VormaClient`, `AtomRegistry`,
 * and the application's configured `services`. It reads its context from the
 * active `AtomRegistry` (with zero module globals) and fails with
 * `ClientUnavailableError` when run outside a mounted Vorma client.
 */
export const clientRuntime: Atom.AtomRuntime<
	VormaClient | AtomRegistry.AtomRegistry,
	ClientUnavailableError
> = Atom.runtime((get) => {
	return Option.match(get(applicationContextsAtom), {
		onNone: () => {
			return Layer.effectContext(Effect.fail(clientUnavailableError()));
		},
		onSome: (contexts) => Layer.succeedContext(contexts),
	}) as Layer.Layer<
		VormaClient | AtomRegistry.AtomRegistry,
		ClientUnavailableError
	>;
});

/** Navigates the mounted Vorma client to a typed route target or raw href. */
export function navigate(
	target: NavTarget<RuntimeApp> & NavOptions,
): Effect.Effect<NavResult, NavError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.navigate(target);
	});
}

/** Moves by a signed 32-bit integer delta without awaiting `popstate`. Zero does nothing. */
export function traverseHistory(
	delta: number,
): Effect.Effect<void, NavError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.traverseHistory(delta);
	});
}

/** Moves one entry back in browser history without awaiting `popstate`. */
export function goBackInHistory(): Effect.Effect<void, NavError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.goBackInHistory();
	});
}

/** Moves one entry forward in browser history without awaiting `popstate`. */
export function goForwardInHistory(): Effect.Effect<
	void,
	NavError,
	VormaClient
> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.goForwardInHistory();
	});
}

/** Prefetches a destination and can run server and client loaders.
 * Interrupt the fiber to cancel the prefetch. */
export function prefetch(
	target: NavTarget<RuntimeApp>,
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
	target: NavTarget<RuntimeApp>,
): Effect.Effect<void, AssetPreloadError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.preloadAssets(target);
	});
}

/** Triggers a revalidation of the committed page and all active query atoms. */
export function revalidate(
	options?: RevalidationOptions,
): Effect.Effect<RevalidationResult, RevalidationError, VormaClient> {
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

/**
 * Calls a declared API query or mutation. Unless `skipAutoRevalidate` is set,
 * successful mutations started after the first page commit trigger revalidation.
 * With coherence enabled, Vorma keeps results that the server confirms are
 * current and refreshes if a dispatched mutation fails or is cancelled.
 * Mutations started before the first commit only evict cached results on
 * success, failure, or cancellation after dispatch. Call `revalidate` after
 * boot to refresh the displayed page after an early write.
 */
export function callApiEndpoint<
	const Call extends AnyApiEndpointCall<RuntimeApp>,
>(
	call: Call,
): Effect.Effect<
	ApiEndpointSuccess<RuntimeApp, Call>,
	ApiEndpointError<RuntimeApp, Call>,
	VormaClient
> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.callApiEndpoint(call as never) as Effect.Effect<
			ApiEndpointSuccess<RuntimeApp, Call>,
			ApiEndpointError<RuntimeApp, Call>
		>;
	});
}

/** One subscription issues one request. The consuming scope owns its lifetime. */
export function streamApiEndpoint<const Call extends ApiEndpointSelector>(
	call: CheckedStreamApiEndpointCall<RuntimeApp, Call>,
	options?: ApiEndpointStreamOptions,
) {
	return Stream.unwrap(
		Effect.map(VormaClient, (client) =>
			client.streamApiEndpoint<Call>(call, options),
		),
	);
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

/** Subscribes to page targets after boot. Independent navigation cancels pending debounces and disposal ends the subscription. */
export function syncUrl<E, R>(
	options: SyncUrlOptions<RuntimeApp, E, R>,
): Effect.Effect<void, E | NavError, R | VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		return yield* client.syncUrl(options);
	});
}

/** Pure stateless href encoder for a navigation target. */
export function toHref(
	target: NavTarget<RuntimeApp>,
): Result.Result<string, InvalidTargetError> {
	return toTargetHref(target);
}
