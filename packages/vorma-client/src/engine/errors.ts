import * as Data from "effect/Data";
import type * as Effect from "effect/Effect";
import type { RedirectStatus } from "../protocol/contract.ts";
import type { AppContract } from "./generated-types.ts";
import type {
	AnyApiEndpointCall,
	ApiEndpointDeclaredErrorOf,
	MutationApiEndpointCall,
	QueryApiEndpointCall,
	ApiEndpointSelector,
} from "./generated-types.ts";
import type {
	ActiveApiEndpointCall,
	ApiEndpointCallId,
	NavResult,
	RevalidationFailureReason,
} from "./types.ts";

/** Raised when an Effect or `clientRuntime` runs outside a mounted Vorma client. */
export class ClientUnavailableError extends Data.TaggedError(
	"ClientUnavailableError",
)<{
	/** Human-readable explanation of why the client is unavailable. */
	readonly msg: string;
}> {}

export function clientUnavailableError(): ClientUnavailableError {
	return new ClientUnavailableError({
		msg: "No mounted Vorma client is available in this AtomRegistry.",
	});
}

/** Raised when booting a Vorma client fails. */
export class ClientBootError extends Data.TaggedError("ClientBootError")<{
	/** Whether startup failed, the client closed, or the browser started a document navigation. */
	readonly reason: "failure" | "disposed" | "leaving-document";
	/** Human-readable summary of the boot failure. */
	readonly msg: string;
	/** Underlying cause of the boot failure. */
	readonly cause: unknown;
}> {}

/** Raised when a navigation or link target cannot be encoded to a valid href. */
export class InvalidTargetError extends Data.TaggedError("InvalidTargetError")<{
	/** Human-readable explanation of why the target is invalid. */
	readonly msg: string;
}> {}

/** Raised when a navigation fails at target resolution, history state validation, request, module load, commit, or document update. */
export class NavError extends Data.TaggedError("NavError")<{
	/** Navigation stage at which the failure occurred. */
	readonly stage:
		| "target"
		| "history-state"
		| "request"
		| "modules"
		| "commit"
		| "document";
	/** Human-readable summary of the navigation failure. */
	readonly msg: string;
	/** Underlying cause of the navigation failure. */
	readonly cause: unknown;
}> {}

/** Raised when a route prefetch fails. */
export class PrefetchError extends Data.TaggedError("PrefetchError")<{
	/** Category of the prefetch failure. */
	readonly reason: "invalid-target" | "failed";
	/** Human-readable summary of the prefetch failure. */
	readonly msg: string;
	/** Underlying cause of the prefetch failure. */
	readonly cause: unknown;
}> {}

/** Raised when an asset preload fails. */
export class AssetPreloadError extends Data.TaggedError("AssetPreloadError")<{
	/** Category of the asset preload failure. */
	readonly reason: "invalid-target" | "failed";
	/** Human-readable summary of the asset preload failure. */
	readonly msg: string;
	/** Underlying cause of the asset preload failure. */
	readonly cause: unknown;
}> {}

/** Raised when page or query revalidation fails. */
export class RevalidationError extends Data.TaggedError("RevalidationError")<{
	/** Category of the revalidation failure. */
	readonly reason: RevalidationFailureReason;
	/** Underlying cause of the revalidation failure. */
	readonly cause: unknown;
}> {}

type EndpointResponseMeta = {
	/** Opaque identifier assigned to this API endpoint call. */
	readonly callId: ApiEndpointCallId;
	/** HTTP status code returned by the server. */
	readonly status: number;
	/** HTTP response headers returned by the server. */
	readonly headers: Headers;
};

/** Raised when an API endpoint returns one of its declared domain errors. */
export class DeclaredEndpointError<
	DeclaredError = unknown,
> extends Data.TaggedError("DeclaredEndpointError")<
	EndpointResponseMeta & {
		/** Typed declared error payload returned by the endpoint. */
		readonly declaredError: DeclaredError;
	}
> {}

/** Raised when server middleware rejects an API endpoint call with a public message. */
export class EndpointRejectedError extends Data.TaggedError(
	"EndpointRejectedError",
)<
	EndpointResponseMeta & {
		/** Public rejection message returned by server middleware. */
		readonly clientMsg: string;
	}
> {}

/** Raised when an API endpoint fails without disclosing a declared error payload. */
export class UndeclaredEndpointError extends Data.TaggedError(
	"UndeclaredEndpointError",
)<EndpointResponseMeta> {}

/** Raised when a query endpoint responds with a client redirect instead of query output. */
export class QueryRedirectedError extends Data.TaggedError(
	"QueryRedirectedError",
)<{
	/** Opaque identifier assigned to this query call. */
	readonly callId: ApiEndpointCallId;
	/** Destination URL returned by the redirect response. */
	readonly href: string;
	/** HTTP redirect status code returned by the server, when present. */
	readonly redirectStatus: RedirectStatus | undefined;
	/** Effect that executes the client navigation to `href`. */
	readonly nav: Effect.Effect<NavResult, NavError>;
}> {}

/** Raised when a later call with the same `supersedeKey` replaces an in-flight call. */
export class EndpointSupersededError extends Data.TaggedError(
	"EndpointSupersededError",
)<{
	/** Opaque identifier assigned to the superseded call. */
	readonly callId: ApiEndpointCallId;
	/** Vorma did not dispatch a preparing call. A sent mutation can still commit after its replacement. */
	readonly phase: ActiveApiEndpointCall["phase"];
	/** Supersede key shared by the replaced call and its replacement. */
	readonly supersedeKey: string;
}> {}

/** Raised when an API endpoint call's input or request options cannot be encoded. */
export class InvalidEndpointInputError extends Data.TaggedError(
	"InvalidEndpointInputError",
)<{
	/** Human-readable explanation of why the endpoint input or options are invalid. */
	readonly msg: string;
}> {}

/** Raised when an API endpoint call fails at transport, request preparation, or response decoding. */
export class EndpointTransportError extends Data.TaggedError(
	"EndpointTransportError",
)<{
	/** Vorma did not dispatch a preparing call. For a sent mutation, failure does not imply rollback. */
	readonly phase: ActiveApiEndpointCall["phase"];
	/** Opaque identifier assigned to the failed call. */
	readonly callId: ApiEndpointCallId;
	/** Human-readable summary of the transport or decoding failure. */
	readonly msg: string;
	/** Underlying cause of the transport or decoding failure. */
	readonly cause: unknown;
}> {}

/** The responding server refused this transmission before Vorma middleware ran.
 * Fetch can transmit the same write more than once without a redirect.
 * Recover the original outcome before deciding whether to repeat the write. */
export class ApiVersionRejectedError extends Data.TaggedError(
	"ApiVersionRejectedError",
)<
	EndpointResponseMeta & {
		/** The endpoint version that the client sent on the refused request. */
		readonly clientApiVersion: string;
		/** The server's primary endpoint version, absent endpoint marker or unversioned marker. */
		readonly serverApiVersion: string;
		/** Vorma wire version sent with the request. */
		readonly clientProtocolVersion: string;
		/** Vorma wire version expected by this server. */
		readonly serverProtocolVersion: string;
		/** Whether the request followed a redirect. This flag cannot detect retransmission. */
		readonly redirected: boolean;
	}
> {}

/** Union of all typed errors that a query endpoint call can fail with. */
export type QueryEndpointError<
	App extends AppContract,
	Call extends ApiEndpointSelector & { readonly kind: "query" } =
		QueryApiEndpointCall<App>,
> =
	| DeclaredEndpointError<ApiEndpointDeclaredErrorOf<App, Call>>
	| EndpointRejectedError
	| UndeclaredEndpointError
	| QueryRedirectedError
	| EndpointSupersededError
	| InvalidEndpointInputError
	| EndpointTransportError
	| ApiVersionRejectedError;

/** Union of all typed errors that a mutation endpoint call can fail with. */
export type MutationEndpointError<
	App extends AppContract,
	Call extends ApiEndpointSelector & { readonly kind: "mutation" } =
		MutationApiEndpointCall<App>,
> =
	| DeclaredEndpointError<ApiEndpointDeclaredErrorOf<App, Call>>
	| EndpointRejectedError
	| UndeclaredEndpointError
	| EndpointSupersededError
	| InvalidEndpointInputError
	| EndpointTransportError
	| ApiVersionRejectedError;

/** Typed error union for an API endpoint call, narrowed by query versus mutation. */
export type ApiEndpointError<
	App extends AppContract,
	Call extends ApiEndpointSelector = AnyApiEndpointCall<App>,
> = Call extends ApiEndpointSelector & { readonly kind: "mutation" }
	? MutationEndpointError<App, Call>
	: Call extends ApiEndpointSelector & { readonly kind: "query" }
		? QueryEndpointError<App, Call>
		: never;
