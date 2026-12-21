import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Schema from "effect/Schema";
import * as Command from "effect/ui/Command";
import { READABLE_FETCH_MODES } from "primitives-ts/__internal";
import {
	AssetPreloadError,
	PrefetchError,
	NavError,
	RevalidationError,
	DeclaredEndpointError,
	EndpointRejectedError,
	UndeclaredEndpointError,
	QueryRedirectedError,
	EndpointSupersededError,
	InvalidEndpointInputError,
	EndpointTransportError,
	ApiVersionRejectedError,
} from "../engine/errors.ts";
import type {
	ApiEndpointRequestOptions,
	RuntimeApp,
} from "../engine/generated-types.ts";
import { VormaClient } from "../engine/public-client.ts";
import type {
	AnyApiEndpointCall,
	ApiEndpointCallId,
	ApiEndpointError,
	ApiEndpointSuccess,
	InvalidateClientDataOptions,
	RevalidationOptions,
	NavOptions,
	NavResult,
	NavTarget,
	RevalidationResult,
} from "../engine/public-client.ts";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { NavigationTarget, NavigationRequest, pathFields } from "./schemas.ts";

const NavigationOutcome = Schema.Union([
	Schema.Struct({ kind: Schema.Literal("committed"), href: Schema.String }),
	Schema.Struct({ kind: Schema.Literal("unchanged"), href: Schema.String }),
	Schema.Struct({
		kind: Schema.Literal("document-nav"),
		href: Schema.String,
	}),
	Schema.Struct({ kind: Schema.Literal("superseded") }),
	Schema.Struct({ kind: Schema.Literal("cancelled") }),
]);

const RevalidationOutcome = Schema.Union([
	Schema.Struct({ kind: Schema.Literal("revalidated") }),
	Schema.Struct({ kind: Schema.Literal("cancelled") }),
]);

const InvalidationOptions = Schema.Struct({
	patterns: Schema.optional(Schema.Array(Schema.String)),
	destinations: Schema.optional(Schema.Array(Schema.String)),
	endpoints: Schema.optional(Schema.Array(Schema.String)),
	skipRevalidate: Schema.optional(Schema.Boolean),
});

// Native Fetch values (including Headers) stay intact. The transport owns
// method, body, and signal and requires a mode that permits protocol headers.
const FetchOptions = Schema.declare<ApiEndpointRequestOptions>(
	(value): value is ApiEndpointRequestOptions => {
		return (
			typeof value === "object" &&
			value !== null &&
			!Array.isArray(value) &&
			(!("method" in value) || value.method === undefined) &&
			(!("body" in value) || value.body === undefined) &&
			(!("signal" in value) || value.signal === undefined) &&
			(!("redirect" in value) ||
				value.redirect === undefined ||
				value.redirect === HTTP_PROTOCOL.fetch.redirect.error) &&
			(!("mode" in value) ||
				value.mode === undefined ||
				value.mode === READABLE_FETCH_MODES.cors ||
				value.mode === READABLE_FETCH_MODES.sameOrigin)
		);
	},
);

const endpointFields = {
	...pathFields,
	method: Schema.String,
	apiVersion: Schema.String,
	responseKind: Schema.Literal(HTTP_PROTOCOL.responseKind.json),
	cachePolicy: Schema.Literals(Object.values(HTTP_PROTOCOL.cachePolicy)),
	formInput: Schema.optional(Schema.Unknown),
	skipWorkIndicator: Schema.optional(Schema.Boolean),
	skipAutoRevalidate: Schema.optional(Schema.Boolean),
	requestOptions: Schema.optional(FetchOptions),
	supersedeKey: Schema.optional(Schema.String),
};

const EndpointCall = Schema.Union([
	Schema.Struct({ kind: Schema.Literal("query"), ...endpointFields }),
	Schema.Struct({ kind: Schema.Literal("mutation"), ...endpointFields }),
]);

const callId = Schema.declare<ApiEndpointCallId>(
	(value): value is ApiEndpointCallId =>
		typeof value === "string" && value.length > 0,
);
const revalidation = Schema.Option(
	Schema.declare<Effect.Effect<RevalidationResult, RevalidationError>>(
		(
			value,
		): value is Effect.Effect<RevalidationResult, RevalidationError> =>
			Effect.isEffect(value),
		{ toEquivalence: () => Object.is },
	),
);
const successFields = {
	kind: Schema.Literal("success"),
	callId,
	headers: Schema.instanceOf(Headers),
	status: Schema.Number,
	output: Schema.Unknown,
};
const EndpointSuccess = Schema.Union([
	Schema.Struct({ ...successFields, revalidation }),
	Schema.Struct({
		...successFields,
		revalidation: Schema.optionalKey(Schema.Never),
	}),
	Schema.Struct({
		kind: Schema.Literal("redirect"),
		callId,
		href: Schema.String,
		redirectStatus: Schema.UndefinedOr(
			Schema.Literals(HTTP_PROTOCOL.redirectStatuses),
		),
		nav: Schema.declare<Effect.Effect<NavResult, NavError>>(
			(value): value is Effect.Effect<NavResult, NavError> =>
				Effect.isEffect(value),
			{ toEquivalence: () => Object.is },
		),
		revalidation,
	}),
]);

const EndpointFailure = Schema.Union([
	Schema.instanceOf(DeclaredEndpointError),
	Schema.instanceOf(EndpointRejectedError),
	Schema.instanceOf(UndeclaredEndpointError),
	Schema.instanceOf(QueryRedirectedError),
	Schema.instanceOf(EndpointSupersededError),
	Schema.instanceOf(InvalidEndpointInputError),
	Schema.instanceOf(EndpointTransportError),
	Schema.instanceOf(ApiVersionRejectedError),
]);

// Each command closes over its own client. Effect memoizes both individual
// layers and the merged layer by identity, independently of the input client.

/** Effect UI Command service that runs `client.navigate`. */
export class VormaNavigate extends Command.Service<VormaNavigate>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.navigate,
	{
		args: {
			target: NavigationRequest,
		},
		success: NavigationOutcome,
		error: Schema.instanceOf(NavError),
	},
) {
	/** Layer providing `VormaNavigate` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ target }) => client.navigate(target);
		}),
	).pipe(Layer.fresh);
}

/** Effect UI Command service that runs `client.traverseHistory`. */
export class VormaTraverseHistory extends Command.Service<VormaTraverseHistory>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.traverseHistory,
	{
		args: {
			delta: Schema.Number,
		},
		success: Schema.Void,
		error: Schema.instanceOf(NavError),
	},
) {
	/** Layer providing `VormaTraverseHistory` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ delta }) => client.traverseHistory(delta);
		}),
	).pipe(Layer.fresh);
}

/** Effect UI Command service that runs `client.prefetch` with fiber-interruption cancellation. */
export class VormaPrefetch extends Command.Service<VormaPrefetch>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.prefetch,
	{
		args: {
			target: NavigationTarget,
		},
		success: Schema.Union([
			Schema.Struct({ kind: Schema.Literal("ready") }),
			Schema.Struct({ kind: Schema.Literal("not-needed") }),
			Schema.Struct({ kind: Schema.Literal("superseded") }),
			Schema.Struct({ kind: Schema.Literal("taken-by-nav") }),
		]),
		error: Schema.instanceOf(PrefetchError),
	},
) {
	/** Layer providing `VormaPrefetch` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ target }) => client.prefetch(target);
		}),
	).pipe(Layer.fresh);
}

/** Effect UI Command service that runs `client.preloadAssets` with fiber-interruption cancellation. */
export class VormaPreloadAssets extends Command.Service<VormaPreloadAssets>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.preloadAssets,
	{
		args: {
			target: NavigationTarget,
		},
		success: Schema.Void,
		error: Schema.instanceOf(AssetPreloadError),
	},
) {
	/** Layer providing `VormaPreloadAssets` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ target }) => client.preloadAssets(target);
		}),
	).pipe(Layer.fresh);
}

/** Effect UI Command service that runs `client.revalidate`. */
export class VormaRevalidate extends Command.Service<VormaRevalidate>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.revalidate,
	{
		args: {
			skipWorkIndicator: Schema.optional(Schema.Boolean),
		},
		success: RevalidationOutcome,
		error: Schema.instanceOf(RevalidationError),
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
	).pipe(Layer.fresh);
}

/** End the session when the application observes an access or account change. */
export class VormaEndSession extends Command.Service<VormaEndSession>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.endSession,
	{ args: {}, success: Schema.Void, error: Schema.Never },
) {
	/** Bind session teardown to the mounted client. */
	static readonly layer = this.toLayer(
		Effect.map(VormaClient, (client) => () => client.endSession()),
	).pipe(Layer.fresh);
}

/** Effect UI Command service that runs `client.invalidateClientData`. */
export class VormaInvalidateClientData extends Command.Service<VormaInvalidateClientData>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.invalidateClientData,
	{
		args: {
			options: Schema.optional(InvalidationOptions),
		},
		success: RevalidationOutcome,
		error: Schema.instanceOf(RevalidationError),
	},
) {
	/** Layer providing `VormaInvalidateClientData` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ options }) => client.invalidateClientData(options);
		}),
	).pipe(Layer.fresh);
}

/** Effect UI Command service that runs `client.callApiEndpoint` with fiber-interruption cancellation. */
export class VormaCallApiEndpoint extends Command.Service<VormaCallApiEndpoint>()(
	EFFECT_UI_CONTRACT.serviceIds.commands.callApiEndpoint,
	{
		args: {
			call: EndpointCall,
		},
		success: EndpointSuccess,
		error: EndpointFailure,
	},
) {
	/** Layer providing `VormaCallApiEndpoint` from `VormaClient`. */
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const client = yield* VormaClient;
			return ({ call }) => client.callApiEndpoint<typeof call>(call);
		}),
	).pipe(Layer.fresh);
}

/** Builds all Effect UI commands for the supplied client, isolated from other clients in the same layer graph. */
export const VormaCommandsLayer = Layer.mergeAll(
	VormaNavigate.layer,
	VormaTraverseHistory.layer,
	VormaPrefetch.layer,
	VormaPreloadAssets.layer,
	VormaRevalidate.layer,
	VormaEndSession.layer,
	VormaInvalidateClientData.layer,
	VormaCallApiEndpoint.layer,
).pipe(Layer.fresh);

/** Union of all Vorma Command services provided automatically inside a mounted Vorma Effect UI tree. */
export type VormaCommandServices =
	| VormaNavigate
	| VormaTraverseHistory
	| VormaPrefetch
	| VormaPreloadAssets
	| VormaRevalidate
	| VormaEndSession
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
export function revalidateCommand(options?: RevalidationOptions) {
	return VormaRevalidate.make(
		options?.skipWorkIndicator === undefined
			? {}
			: { skipWorkIndicator: options.skipWorkIndicator },
	);
}

/** Permanently retire this client. Its own commands can be interrupted during teardown. */
export function endSessionCommand() {
	return VormaEndSession.make({});
}

/** Creates a client-data invalidation Command. Match with `Command.match({ onSuccess, onFailure })` in `update`. */
export function invalidateClientDataCommand(
	options?: InvalidateClientDataOptions,
) {
	return VormaInvalidateClientData.make(
		options === undefined ? {} : { options },
	);
}

/** Creates a typed API endpoint Command preserving `vorma.gen.app.ts` input, output, and declared-error types. */
export function callApiEndpointCommand<
	const Call extends AnyApiEndpointCall<RuntimeApp>,
>(
	call: Call,
): Command.Unmatched<
	ApiEndpointSuccess<RuntimeApp, Call>,
	ApiEndpointError<RuntimeApp, Call>,
	VormaCallApiEndpoint,
	"Effect"
>;
export function callApiEndpointCommand(call: AnyApiEndpointCall<RuntimeApp>) {
	return VormaCallApiEndpoint.make({ call });
}
