import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import {
	captureFetchTransport,
	captureGlobalFetchTransport,
	FETCH_CACHE_ONLY_IF_CACHED,
} from "primitives-ts/__internal";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { streamEndpoint } from "../engine/endpoint-stream.ts";
import {
	captureEndpointCall,
	decodeEndpointResponse,
	followEndpointRedirects,
	encodeEndpointRequest,
} from "../engine/endpoint-transport.ts";
import {
	EndpointTransportError,
	InvalidEndpointInputError,
} from "../engine/errors.ts";
import type {
	ApiContract,
	RawApiEndpointCall,
} from "../engine/generated-types.ts";
import type {
	EndpointArguments as ClientArguments,
	ApiEndpointIdentity,
} from "../engine/generated-types.ts";
import { sendScopedRequest } from "../engine/http-transport.ts";
import { createStreamOperations } from "../engine/projection.ts";
import { checkAllowedNavProtocol } from "../engine/targets.ts";
import type { ApiEndpointCallId } from "../engine/types.ts";
import { createRandomId } from "../random-id.ts";
import type { ApiClient, ApiClientOptions } from "./index.ts";
export { bindEndpointCall } from "../engine/endpoint-binding.ts";
export type StandaloneOptions = {
	/** A standalone client has no work indicator. */
	readonly skipWorkIndicator?: never;
	/** A standalone client never revalidates a page. */
	readonly skipAutoRevalidate?: never;
	/** Interrupt the effect directly to stop waiting. */
	readonly supersedeKey?: never;
};
export type EndpointArguments<
	App extends ApiContract,
	Identity extends ApiEndpointIdentity<App>,
> = ClientArguments<App, Identity, StandaloneOptions>;

/** An invalid origin prevents any endpoint request from being constructed. */
export class InvalidApiOriginError extends Data.TaggedError(
	"InvalidApiOriginError",
)<{
	/** Why the supplied server origin cannot be used. */
	readonly msg: string;
}> {}

/** An unreadable or invalid transport prevents client construction. */
export class InvalidApiTransportError extends Data.TaggedError(
	"InvalidApiTransportError",
)<{
	/** Why the client could not obtain a callable transport. */
	readonly cause: unknown;
}> {}

/** Specialized by the generated API module for this server's contract. */
export function createApiClient<App extends ApiContract>(
	options: ApiClientOptions,
): Result.Result<
	ApiClient<App>,
	InvalidApiOriginError | InvalidApiTransportError
> {
	const origin = Result.try(() => new URL(options.origin));
	if (
		Result.isFailure(origin) ||
		!checkAllowedNavProtocol(origin.success) ||
		origin.success.href !== origin.success.origin + "/"
	) {
		return Result.fail(
			new InvalidApiOriginError({
				msg: "An API client requires an HTTP(S) origin without credentials, a path, a query or a fragment.",
			}),
		);
	}
	const baseHref = origin.success.origin;
	const transport = Result.try({
		try: () => {
			return (
				captureFetchTransport(options) ?? captureGlobalFetchTransport()
			);
		},
		catch: (cause) => new InvalidApiTransportError({ cause }),
	});
	if (Result.isFailure(transport)) {
		return Result.fail(transport.failure);
	}
	const { fetchFn, kind: transportKind } = transport.success;
	function callApiEndpoint(source: RawApiEndpointCall) {
		return Effect.suspend(() => {
			const callId = createRandomId() as ApiEndpointCallId;
			let phase: "preparing" | "sent" = "preparing";
			function failTransport(cause: unknown) {
				return Effect.fail(
					new EndpointTransportError({
						cause,
						phase,
						callId,
						msg: getErrorMsg(cause) ?? "The request failed.",
					}),
				);
			}
			return Effect.scoped(
				Effect.gen(function* () {
					const call = captureEndpointCall(source);
					const built = encodeEndpointRequest({ baseHref }, call);
					if (Result.isFailure(built)) {
						return yield* Effect.fail(
							new InvalidEndpointInputError({
								msg: built.failure,
							}),
						);
					}
					const apiVersion = call.apiVersion;
					if (
						transportKind !== "custom" &&
						built.success.request.cache ===
							FETCH_CACHE_ONLY_IF_CACHED
					) {
						return yield* failTransport(
							new TypeError(
								"A cache-only request requires a custom fetchFn that honors cache-only mode.",
							),
						);
					}
					const sent = yield* sendScopedRequest({
						request: built.success.request,
						apiVersion,
						fetchFn,
						onBeforeFetchFn: () => {
							phase = "sent";
							return true;
						},
					});
					if (sent.kind === "failed") {
						return yield* failTransport(sent.cause);
					}
					const resolved = yield* followEndpointRedirects({
						sent,
						apiVersion,
						callId,
						sendFn: (request, version) => {
							return sendScopedRequest({
								request,
								apiVersion: version,
								fetchFn,
								bypassCache: true,
							});
						},
					});
					if (Exit.isFailure(resolved)) {
						return yield* Effect.failCause(resolved.cause);
					}
					const decoded = yield* decodeEndpointResponse(
						resolved.value,
					);
					if (Exit.isFailure(decoded)) {
						return yield* Effect.failCause(decoded.cause);
					}
					return decoded.value;
				}),
			).pipe(Effect.catchDefect(failTransport));
		});
	}
	// The wire carries no runtime type table. The generator checks both
	// sides of this boundary and admission verifies the contract version.
	const streams = createStreamOperations<App>(
		(subscription, streamOptions) => {
			return streamEndpoint(
				{
					getTargetFn: () => {
						return { baseHref };
					},
					sendFn: ({ request, onBeforeFetchFn, apiVersion }) => {
						return sendScopedRequest({
							request,
							apiVersion,
							fetchFn,
							onBeforeFetchFn,
							stream: true,
						});
					},
				},
				subscription,
				streamOptions,
			);
		},
		Stream.suspend,
	);
	return Result.succeed({
		callApiEndpoint,
		...streams,
	} as ApiClient<App>);
}
