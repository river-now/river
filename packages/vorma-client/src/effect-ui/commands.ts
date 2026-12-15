import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Schema from "effect/Schema";
import * as Command from "effect/ui/Command";
import type { RuntimeApp } from "../engine/generated-types.ts";
import { VormaClient } from "../engine/public-client.ts";
import type {
	AnyApiEndpointCall,
	ApiEndpointError,
	ApiEndpointSuccess,
	AssetPreloadError,
	InvalidateClientDataOptions,
	NavError,
	NavOptions,
	NavResult,
	NavTarget,
	PrefetchError,
	PrefetchResult,
	RevalidationError,
	RevalidationResult,
} from "../engine/public-client.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { opaqueSchema } from "./schemas.ts";

/** Effect UI Command service that runs `client.navigate`. */
export class VormaNavigate extends Command.Service<VormaNavigate>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.navigate,
	{
		args: {
			target: opaqueSchema<NavTarget<RuntimeApp> & NavOptions>(),
		},
		success: opaqueSchema<NavResult>(),
		error: opaqueSchema<NavError>(),
	},
) {
	/** Layer providing `VormaNavigate` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ target }) => client.navigate(target);
		}),
	);
}

/** Effect UI Command service that runs `client.traverseHistory`. */
export class VormaTraverseHistory extends Command.Service<VormaTraverseHistory>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.traverseHistory,
	{
		args: {
			delta: Schema.Number,
		},
		success: Schema.Void,
		error: opaqueSchema<NavError>(),
	},
) {
	/** Layer providing `VormaTraverseHistory` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ delta }) => client.traverseHistory(delta);
		}),
	);
}

/** Effect UI Command service that runs `client.prefetch` with fiber-interruption cancellation. */
export class VormaPrefetch extends Command.Service<VormaPrefetch>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.prefetch,
	{
		args: {
			target: opaqueSchema<NavTarget<RuntimeApp>>(),
		},
		success: opaqueSchema<PrefetchResult>(),
		error: opaqueSchema<PrefetchError>(),
	},
) {
	/** Layer providing `VormaPrefetch` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ target }) => client.prefetch(target);
		}),
	);
}

/** Effect UI Command service that runs `client.preloadAssets` with fiber-interruption cancellation. */
export class VormaPreloadAssets extends Command.Service<VormaPreloadAssets>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.preloadAssets,
	{
		args: {
			target: opaqueSchema<NavTarget<RuntimeApp>>(),
		},
		success: Schema.Void,
		error: opaqueSchema<AssetPreloadError>(),
	},
) {
	/** Layer providing `VormaPreloadAssets` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ target }) => client.preloadAssets(target);
		}),
	);
}

/** Effect UI Command service that runs `client.revalidate`. */
export class VormaRevalidate extends Command.Service<VormaRevalidate>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.revalidate,
	{
		args: {
			skipWorkIndicator: Schema.optionalKey(Schema.Boolean),
		},
		success: opaqueSchema<RevalidationResult>(),
		error: opaqueSchema<RevalidationError>(),
	},
) {
	/** Layer providing `VormaRevalidate` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ skipWorkIndicator }) => {
				return client.revalidate(
					skipWorkIndicator === undefined
						? undefined
						: { skipWorkIndicator },
				);
			};
		}),
	);
}

/** Effect UI Command service that runs `client.invalidateClientData`. */
export class VormaInvalidateClientData extends Command.Service<VormaInvalidateClientData>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.invalidateClientData,
	{
		args: {
			options:
				Schema.optionalKey(opaqueSchema<InvalidateClientDataOptions>()),
		},
		success: opaqueSchema<RevalidationResult>(),
		error: opaqueSchema<RevalidationError>(),
	},
) {
	/** Layer providing `VormaInvalidateClientData` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ options }) => client.invalidateClientData(options);
		}),
	);
}

/** Effect UI Command service that runs `client.callApiEndpoint` with fiber-interruption cancellation. */
export class VormaCallApiEndpoint extends Command.Service<VormaCallApiEndpoint>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.callApiEndpoint,
	{
		args: {
			call: opaqueSchema<AnyApiEndpointCall<RuntimeApp>>(),
		},
		success: opaqueSchema<ApiEndpointSuccess<RuntimeApp>>(),
		error: opaqueSchema<ApiEndpointError<RuntimeApp>>(),
	},
) {
	/** Layer providing `VormaCallApiEndpoint` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ call }) => client.callApiEndpoint(call as never);
		}),
	);
}

/** Combined Layer providing all Vorma Effect UI Command services from `VormaClient`. */
export const VormaCommandsLayer = Layer.mergeAll(
	VormaNavigate.layer,
	VormaTraverseHistory.layer,
	VormaPrefetch.layer,
	VormaPreloadAssets.layer,
	VormaRevalidate.layer,
	VormaInvalidateClientData.layer,
	VormaCallApiEndpoint.layer,
);

/** Union of all Vorma Command services provided automatically inside a mounted Vorma Effect UI tree. */
export type VormaCommandServices =
	| VormaNavigate
	| VormaTraverseHistory
	| VormaPrefetch
	| VormaPreloadAssets
	| VormaRevalidate
	| VormaInvalidateClientData
	| VormaCallApiEndpoint;

/** Creates a typed navigation Command. Match with `Command.match({ onSuccess, onFailure })` in `update`. */
export function navigateCommand(target: NavTarget<RuntimeApp> & NavOptions) {
	return VormaNavigate.make({ target });
}

/** Creates a history-traversal Command moving by `delta` entries (`0` is a no-op; does not await `popstate`). */
export function traverseHistoryCommand(delta: number) {
	return VormaTraverseHistory.make({ delta });
}

/** Creates a history-traversal Command moving one entry back without awaiting `popstate`. */
export function goBackInHistoryCommand() {
	return VormaTraverseHistory.make({ delta: -1 });
}

/** Creates a history-traversal Command moving one entry forward without awaiting `popstate`. */
export function goForwardInHistoryCommand() {
	return VormaTraverseHistory.make({ delta: 1 });
}

/** Creates a typed prefetch Command. Match with `Command.match({ onSuccess, onFailure })` in `update`. */
export function prefetchCommand(target: NavTarget<RuntimeApp>) {
	return VormaPrefetch.make({ target });
}

/** Creates an asset preload Command. Match with `Command.match({ onSuccess, onFailure })` in `update`. */
export function preloadAssetsCommand(target: NavTarget<RuntimeApp>) {
	return VormaPreloadAssets.make({ target });
}

/** Creates a revalidation Command. Match with `Command.match({ onSuccess, onFailure })` in `update`. */
export function revalidateCommand(options?: {
	readonly skipWorkIndicator?: boolean;
}) {
	return VormaRevalidate.make(
		options?.skipWorkIndicator === undefined
			? {}
			: { skipWorkIndicator: options.skipWorkIndicator },
	);
}

/** Creates a client-data invalidation Command. Match with `Command.match({ onSuccess, onFailure })` in `update`. */
export function invalidateClientDataCommand(
	options?: InvalidateClientDataOptions,
) {
	return VormaInvalidateClientData.make(
		options === undefined ? {} : { options },
	);
}

/** Creates a typed API endpoint Command preserving `vorma.gen.ts` input, output, and declared-error types. */
export function callApiEndpointCommand<
	const Call extends AnyApiEndpointCall<RuntimeApp>,
>(
	call: Call,
): Command.Unmatched<
	ApiEndpointSuccess<RuntimeApp, Call>,
	ApiEndpointError<RuntimeApp, Call>,
	VormaCallApiEndpoint,
	"Effect"
> {
	return VormaCallApiEndpoint.make({
		call: call as AnyApiEndpointCall<RuntimeApp>,
	}) as unknown as Command.Unmatched<
		ApiEndpointSuccess<RuntimeApp, Call>,
		ApiEndpointError<RuntimeApp, Call>,
		VormaCallApiEndpoint,
		"Effect"
	>;
}
