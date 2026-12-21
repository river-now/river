import type * as Stream from "effect/Stream";
import type { WatchProjection } from "../engine/projection.ts";
export type { ProjectionState } from "../engine/projection.ts";
import type {
	ApiEndpointEvent,
	ApiEndpointStreamError,
	ApiEndpointStreamOptions,
} from "../engine/endpoint-stream.ts";
export type {
	ApiEndpointEvent,
	ApiEndpointStreamError,
	ApiEndpointStreamOptions,
} from "../engine/endpoint-stream.ts";
export {
	EndpointStreamInterruptedError,
	EndpointStreamRedirectedError,
} from "../engine/endpoint-stream.ts";
import type * as Effect from "effect/Effect";
import type {
	EndpointResponse,
	EndpointResponseError,
} from "../engine/endpoint-transport.ts";
import type { InvalidEndpointInputError } from "../engine/errors.ts";
import type {
	AnyApiEndpointCall,
	ApiContract,
	ApiEndpointDeclaredErrorOf,
	ApiEndpointIdentity,
	ApiEndpointOutputOf,
	ApiEndpointSelector,
	CheckedApiEndpointCall,
	CheckedStreamApiEndpointCall,
	StreamApiEndpointCall as StreamCall,
} from "../engine/generated-types.ts";

export type {
	ApiEndpointIdentity,
	ApiEndpointOutputOf,
	ApiEndpointDeclaredErrorOf,
	ApiEndpointRequestOptions,
} from "../engine/generated-types.ts";
export type { ApiEndpointCallId } from "../engine/types.ts";
export {
	ApiVersionRejectedError,
	DeclaredEndpointError,
	EndpointRejectedError,
	EndpointTransportError,
	InvalidEndpointInputError,
	UndeclaredEndpointError,
} from "../engine/errors.ts";
export { InvalidApiOriginError, InvalidApiTransportError } from "./runtime.ts";

/** A client needs an explicit HTTP(S) origin even in environments without a document. */
export type ApiClientOptions = {
	/** Absolute server origin without credentials, path, query, or fragment. */
	readonly origin: URL | string;
	/** Vorma calls this function once per hop. Preserve the request headers,
	 * cache mode, and abort signal. The default is native Fetch, which may
	 * transmit a request more than once. Cache-only reads require a custom
	 * transport that never uses the network for those reads. The client captures
	 * the function at construction and calls custom methods on this options object. */
	readonly fetchFn?: (request: Request) => Promise<Response>;
};

import type { StandaloneOptions } from "./runtime.ts";

/** A typed endpoint call includes per-attempt options that can contain credentials. */
export type ApiEndpointCall<
	App extends ApiContract,
	Identity extends ApiEndpointIdentity<App> = ApiEndpointIdentity<App>,
> = AnyApiEndpointCall<App, Identity> & StandaloneOptions;

/** Streams have no page, work indicator or supersession key. */
export type StreamApiEndpointCall<
	App extends ApiContract,
	Identity extends ApiEndpointIdentity<App> = ApiEndpointIdentity<App>,
> = StreamCall<App, Identity> & StandaloneOptions;

/** A navigation redirect is reported to the caller. No page or cache is changed. */
export type ApiClient<App extends ApiContract> = {
	/** Follow an authorized projection from a snapshot or from the stream itself. */
	readonly watchProjection: WatchProjection<App>;
	/** Vorma never reconnects automatically. Fetch may retransmit the opening request. */
	readonly streamApiEndpoint: <const Call extends ApiEndpointSelector>(
		call: CheckedStreamApiEndpointCall<App, Call> & StandaloneOptions,
		options?: ApiEndpointStreamOptions,
	) => Stream.Stream<
		ApiEndpointEvent<ApiEndpointOutputOf<App, Call>>,
		ApiEndpointStreamError<ApiEndpointDeclaredErrorOf<App, Call>>
	>;
	/** Vorma never retries the mutation automatically. A single Fetch call may send
	 * multiple requests. A refusal or interruption cannot rule out a committed write. */
	readonly callApiEndpoint: <const Call extends ApiEndpointSelector>(
		call: CheckedApiEndpointCall<App, Call> & StandaloneOptions,
	) => Effect.Effect<
		EndpointResponse<ApiEndpointOutputOf<App, Call>>,
		| EndpointResponseError<ApiEndpointDeclaredErrorOf<App, Call>>
		| InvalidEndpointInputError
	>;
};
