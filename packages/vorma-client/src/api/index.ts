import type * as Stream from "effect/Stream";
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
export { InvalidApiOriginError } from "./runtime.ts";

/** A client needs an explicit HTTP(S) origin even in environments without a document. */
export type ApiClientOptions = {
	/** Absolute server origin without credentials, path, query, or fragment. */
	readonly origin: URL | string;
	/** Called once per dispatched request. Forward its headers and abort signal unchanged. Defaults to native Fetch. */
	readonly fetchFn?: (request: Request) => Promise<Response>;
};

type StandaloneOptions = {
	/** A standalone client has no work indicator. */
	readonly skipWorkIndicator?: never;
	/** A standalone client never revalidates a page. */
	readonly skipAutoRevalidate?: never;
	/** Interrupt the effect directly to stop waiting. */
	readonly supersedeKey?: never;
};

/** Whole calls can be stored or forwarded while preserving each endpoint's input. */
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
	/** Each consumption opens one connection. Interruption closes it without replay. */
	readonly streamApiEndpoint: <const Call extends ApiEndpointSelector>(
		call: CheckedStreamApiEndpointCall<App, Call> & StandaloneOptions,
		options?: ApiEndpointStreamOptions,
	) => Stream.Stream<
		ApiEndpointEvent<ApiEndpointOutputOf<App, Call>>,
		ApiEndpointStreamError<ApiEndpointDeclaredErrorOf<App, Call>>
	>;
	/** Dispatch once per effect execution. Interruption aborts Fetch but the server may already have acted. */
	readonly callApiEndpoint: <const Call extends ApiEndpointSelector>(
		call: CheckedApiEndpointCall<App, Call> & StandaloneOptions,
	) => Effect.Effect<
		EndpointResponse<ApiEndpointOutputOf<App, Call>>,
		| EndpointResponseError<ApiEndpointDeclaredErrorOf<App, Call>>
		| InvalidEndpointInputError
	>;
};
