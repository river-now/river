import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import { HTTP_HEADER_LAST_EVENT_ID } from "primitives-ts/__internal";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { streamEndpoint } from "../engine/endpoint-stream.ts";
import type { ApiEndpointStreamOptions } from "../engine/endpoint-stream.ts";
import {
	decodeEndpointResponse,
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
import { sendScopedRequest } from "../engine/http-transport.ts";
import { checkAllowedNavProtocol } from "../engine/targets.ts";
import type { ApiEndpointCallId } from "../engine/types.ts";
import { createRandomId } from "../random-id.ts";
import type { ApiClient, ApiClientOptions } from "./index.ts";

/** An invalid origin prevents any endpoint request from being constructed. */
export class InvalidApiOriginError extends Data.TaggedError(
	"InvalidApiOriginError",
)<{
	/** Why the supplied server origin cannot be used. */
	readonly msg: string;
}> {}

/** Specialized by the generated API module for this server's contract. */
export function createApiClient<App extends ApiContract>(
	apiVersion: string,
	options: ApiClientOptions,
): Result.Result<ApiClient<App>, InvalidApiOriginError> {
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
	const fetchFn = options.fetchFn ?? ((request: Request) => fetch(request));
	function callApiEndpoint(call: RawApiEndpointCall) {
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
					const built = encodeEndpointRequest(
						{ baseHref, apiVersion },
						call,
					);
					if (Result.isFailure(built)) {
						return yield* Effect.fail(
							new InvalidEndpointInputError({
								msg: built.failure,
							}),
						);
					}
					const sent = yield* sendScopedRequest({
						request: built.success.request,
						apiVersion,
						fetchFn,
						onBeforeFetch: () => {
							phase = "sent";
							return true;
						},
					});
					if (sent.kind === "failed") {
						return yield* failTransport(sent.cause);
					}
					const decoded = yield* decodeEndpointResponse({
						response: sent.response,
						apiVersion,
						sentRequestUrl: sent.request.url,
						callId,
					});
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
	function streamApiEndpoint(
		call: RawApiEndpointCall,
		streamOptions?: ApiEndpointStreamOptions,
	) {
		return streamEndpoint(
			{
				baseHref,
				apiVersion,
				sendFn: ({ request, onBeforeFetch }) => {
					return sendScopedRequest({
						request,
						apiVersion,
						fetchFn,
						onBeforeFetch,
						stream: {
							lastEventId: request.headers.get(
								HTTP_HEADER_LAST_EVENT_ID,
							),
						},
					});
				},
			},
			call,
			streamOptions,
		);
	}
	return Result.succeed({
		callApiEndpoint,
		streamApiEndpoint,
	} as ApiClient<App>);
}
