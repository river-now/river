import type * as Effect from "effect/Effect";
import type { FETCH_MODE_NO_CORS } from "primitives-ts/__internal";
import type { PATTERN_PROTOCOL, TransitionMode } from "../protocol/contract.ts";
export type { TransitionMode };

// Every application supplies its own generated contract. The shared runtime handles arbitrary wire values.

type DynamicParamPrefix = (typeof PATTERN_PROTOCOL)["dynamicParamPrefix"];
type SplatSegment = (typeof PATTERN_PROTOCOL)["splatSegment"];
type IndexSegment = (typeof PATTERN_PROTOCOL)["indexSegment"];

/** Reserved wire identity for an application's dedicated in-layout not-found view. */
export type NotFoundViewPattern = (typeof PATTERN_PROTOCOL)["notFoundPattern"];

/**
 * A page's failure at its first failing position. A server failure carries a
 * declared error, a rejection with its client message, or neither. A browser
 * or transport failure carries the status and client message that the thrown
 * value gave (an object with a numeric `status` and a string `clientMsg`), or
 * 500 and "An unexpected error occurred.", and the thrown value as `cause`.
 */
export type PageError<DeclaredError = unknown> =
	/** A server loader returned one of its declared domain errors. */
	| {
			readonly kind: "declared-error";
			/** Typed declared error payload returned by the failing server loader. */
			readonly declaredError: DeclaredError;
			/** HTTP status code associated with the declared error. */
			readonly status: number;
	  }
	/** Server middleware or a loader rejected the request with a public client message. */
	| {
			readonly kind: "rejection";
			/** Public rejection message sent by the server. */
			readonly clientMsg: string;
			/** HTTP status code associated with the rejection. */
			readonly status: number;
	  }
	/** A server loader failed without disclosing a declared error payload. */
	| {
			readonly kind: "undeclared-failure";
			/** HTTP status code returned for the failure. */
			readonly status: number;
	  }
	/** A view's `clientLoader` failed during page preparation or immediate reconciliation. */
	| {
			readonly kind: "client-loader-failure";
			/** Route pattern of the view position where the client loader failed. */
			readonly pattern: string;
			/** HTTP-style status code derived from the thrown failure or defaulting to 500. */
			readonly status: number;
			/** Public error message derived from the thrown failure or a generic fallback. */
			readonly clientMsg: string;
			/** Underlying failure value raised by the client loader. */
			readonly cause: unknown;
	  }
	/** Background server reconciliation for an immediate route failed due to a transport or offline error. */
	| {
			readonly kind: "transport-failure";
			/** Route pattern of the view position where the background request failed, or `undefined` when unattributed. */
			readonly pattern: string | undefined;
			/** HTTP-style status code derived from the thrown failure or defaulting to 500. */
			readonly status: number;
			/** Public error message describing the transport failure. */
			readonly clientMsg: string;
			/** Underlying transport or network error value. */
			readonly cause: unknown;
	  }
	/** A view component threw while rendering in the browser. */
	| {
			readonly kind: "render-failure";
			/** Route pattern of the failing view position, or `undefined` for an unattributed root render error. */
			readonly pattern: string | undefined;
			/** HTTP-style status code derived from the thrown failure or defaulting to 500. */
			readonly status: number;
			/** Public error message derived from the thrown failure or a generic fallback. */
			readonly clientMsg: string;
			/** Underlying value thrown during rendering. */
			readonly cause: unknown;
	  };

/**
 * Asynchronous data state exposed to views opted into `"immediate"` transitions
 * (for `props.serverOutput` when the route has a server loader and for
 * `props.clientOutput` when the view defines a `clientLoader`).
 *
 * - `pending`: the view committed without cached data, and
 *   the initial load is in progress.
 * - `ready`: data is available to render. When `revalidating` is `true`, Vorma
 *   committed retained cached data immediately (stale-while-revalidate) or is
 *   refreshing the route in the background; keep rendering `data` and show an
 *   optional subtle refresh indicator.
 * - `error`: background loading failed in place (such as a transport/offline
 *   error or `clientLoader` failure) without unmounting the view; call
 *   `retryFn()` to re-run reconciliation in place. If a server loader fails, Vorma renders that route's error component
 *   or the application fallback at the failed position.
 */
export type LayerDataState<Value, Error = PageError> =
	/** No data is available yet because the initial load is still in progress. */
	| { readonly kind: "pending" }
	/** Data is available for rendering, optionally while a background refresh is in progress. */
	| {
			readonly kind: "ready";
			/** Current loaded value for this layer. */
			readonly data: Value;
			/** Whether a background revalidation request is refreshing this layer. */
			readonly revalidating: boolean;
	  }
	/** Background loading failed in place and can be retried without leaving the view. */
	| {
			readonly kind: "error";
			/** Failure produced by the background load. */
			readonly error: Error;
			/** Triggers a fresh background load attempt for this layer without leaving the view. */
			readonly retryFn: () => void;
	  };

/** Structural contract exported by one generated client module. */
export type AppContract = {
	/** View contracts indexed by route pattern. */
	readonly views: object;
	/** Endpoint declarations indexed by HTTP method and path pattern. */
	readonly apiEndpoints: object;
	/** Public asset names relative to the configured source directory. */
	readonly assets: string;
	/** Effect services that the client entry provides. */
	readonly services: unknown;
};

/** The runtime handles all applications. Only the generated module specializes its public operations. */
export type RuntimeApp = {
	readonly views: Readonly<Record<string, RuntimeView>>;
	readonly notFoundView: RuntimeView;
	readonly apiEndpoints: Readonly<Record<string, RuntimeApiEndpoint>>;
	readonly assets: string;
	readonly services: never;
};

type RuntimeView = {
	readonly input: unknown;
	readonly output: unknown;
	readonly search: unknown;
	readonly clientLoader: () => Effect.Effect<unknown>;
	readonly error: unknown;
	readonly transitionMode: "blocking";
	readonly hasServerLoader: boolean;
};

type RuntimeApiEndpoint = {
	readonly kind: "query" | "mutation";
	readonly input: unknown;
	readonly output: unknown;
	readonly error: unknown;
};

/** Services that the client entry provides. */
export type ClientServices<App extends AppContract> = App["services"];
/** Views declared by the application. */
export type ViewContracts<App extends AppContract> = App["views"];
/** Endpoints declared by the application. */
export type ApiEndpointContracts<App extends AppContract> = App["apiEndpoints"];
/** Names of this application's public assets. */
export type StaticPublicAssetName<App extends AppContract> = App["assets"];
/** Union of declared route pattern strings in the application. */
export type ViewPattern<App extends AppContract> = Extract<
	keyof ViewContracts<App>,
	string
>;

/** Union of dynamic parameter names extracted from a route pattern string. */
export type ParamName<Pattern extends string> =
	Pattern extends `${infer Segment}/${infer Rest}`
		? SegmentParamName<Segment> | ParamName<Rest>
		: SegmentParamName<Pattern>;

type SegmentParamName<Segment extends string> =
	Segment extends `${DynamicParamPrefix}${infer Name}` ? Name : never;

type ViewParamsOf<Pattern extends string> = string extends Pattern
	? Readonly<Record<string, string>>
	: Readonly<Record<ParamName<Pattern>, string>>;

/** The `params` field, required exactly when the pattern declares dynamic params. */
type ParamsField<Pattern extends string> = string extends Pattern
	? {
			/** Dynamic path parameter values keyed by parameter name. */
			readonly params?: Readonly<Record<string, string>>;
		}
	: [ParamName<Pattern>] extends [never]
		? {
				/** Disallowed when the route pattern declares no dynamic parameters. */
				readonly params?: never;
			}
		: {
				/** Required dynamic path parameter values declared by the route pattern. */
				readonly params: {
					readonly [Name in ParamName<Pattern>]: string;
				};
			};

/** The `splatValues` field, required exactly when the pattern ends in a splat. */
type SplatField<Pattern extends string> = string extends Pattern
	? {
			/** Trailing path segments matching a splat route segment. */
			readonly splatValues?: ReadonlyArray<string>;
		}
	: Pattern extends `${string}/${SplatSegment}`
		? {
				/** Required trailing path segments matching the route pattern's splat segment. */
				readonly splatValues: ReadonlyArray<string>;
			}
		: {
				/** Disallowed when the route pattern has no trailing splat segment. */
				readonly splatValues?: never;
			};

/** The patterns that address a page: an explicit index page is also addressed by its layout's pattern. */
type DestinationPattern<Pattern extends string> =
	Pattern extends `${infer Prefix}/${IndexSegment}`
		? Pattern | (Prefix extends "" ? "/" : Prefix)
		: Pattern;

// An explicit index and its layout spell the same URL. Even if the layout
// has its own contract, navigation must satisfy the whole index chain.
type IndexPattern<Pattern extends string> =
	`${Pattern extends "/" ? "" : Pattern}/${IndexSegment}`;
type DestinationSearch<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> =
	IndexPattern<Pattern> extends ViewPattern<App>
		? ViewSearchOf<App, IndexPattern<Pattern>>
		: ViewSearchOf<App, Pattern>;

type RequiredKeys<Value> = Value extends object
	? {
			[Key in keyof Value]-?: {} extends Pick<Value, Key> ? never : Key;
		}[keyof Value]
	: never;

type IsAny<Value> = 0 extends 1 & Value ? true : false;

/** The `input` field: absent for a page without search input. */
type InputField<Search> =
	IsAny<Search> extends true
		? {
				/** Search-parameter input encoded into the destination query string. */
				readonly input?: unknown;
			}
		: [Search] extends [undefined]
			? {
					/** Disallowed when the destination declares no search input. */
					readonly input?: never;
				}
			: RequiredKeys<Search> extends never
				? {
						/** Optional search-parameter input encoded into the destination query string. */
						readonly input?: Search;
					}
				: {
						/** Required search-parameter input encoded into the destination query string. */
						readonly input: Search;
					};

/**
 * The search input of a whole page: the composed input of every loader at or
 * above the page. Targets that write a URL take it.
 */
export type ViewSearchOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = ViewContracts<App>[Pattern] extends {
	readonly search: infer Search;
}
	? Search
	: undefined;

/**
 * The search input of one view's own loaders, decoded with that view's own
 * contract; `undefined` for a view without a client loader. Every read of a view's
 * input has this type.
 */
export type ViewInputOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = ViewContracts<App>[Pattern] extends { readonly input: infer Input }
	? Input
	: undefined;

/** The server loader output of a page; `undefined` for a page without a loader. */
export type ViewServerOutputOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = ViewContracts<App>[Pattern] extends { readonly output: infer Output }
	? Output
	: never;

// A client loader returning undefined or never still has pending, ready and error states.
type ClientLoaderOutput<
	ClientLoader,
	Mode extends TransitionMode,
> = ClientLoader extends (
	ctx: never,
) => Effect.Effect<infer Output, unknown, unknown>
	? Mode extends "immediate"
		? LayerDataState<Output>
		: Output
	: undefined;

type ViewClientLoaderOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = ViewContracts<App>[Pattern] extends {
	readonly clientLoader: infer ClientLoader;
}
	? ClientLoader
	: undefined;

/** The client loader output of a page, or `undefined` without a loader. */
export type ViewClientOutputOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = ClientLoaderOutput<ViewClientLoaderOf<App, Pattern>, "blocking">;

/** Declared navigation transition mode of a view route (`"blocking"` by default). */
export type ViewTransitionModeOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = ViewContracts<App>[Pattern] extends {
	readonly transitionMode: infer Mode extends TransitionMode;
}
	? Mode
	: "blocking";

/** Whether a view route executes a Rust server loader (`false` for `ClientOnly` routes). */
export type ViewHasServerLoaderOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = ViewContracts<App>[Pattern] extends {
	readonly hasServerLoader: infer HasServerLoader extends boolean;
}
	? HasServerLoader
	: true;

/** Server output type received by a view component and `PatternMatch` for `Pattern`. */
export type ViewServerOutputPropOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = Pattern extends string
	? ViewTransitionModeOf<App, Pattern> extends "immediate"
		? [ViewHasServerLoaderOf<App, Pattern>] extends [false]
			? undefined
			: LayerDataState<ViewServerOutputOf<App, Pattern>, PageError>
		: ViewServerOutputOf<App, Pattern>
	: never;

/** Client output received by the component for each generated route pattern. */
export type ViewClientOutputPropOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = Pattern extends string
	? ClientLoaderOutput<
			ViewClientLoaderOf<App, Pattern>,
			ViewTransitionModeOf<App, Pattern>
		>
	: never;

type PatternMatchClientOutputOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> =
	ViewTransitionModeOf<App, Pattern> extends "immediate"
		? ViewClientOutputPropOf<App, Pattern>
		: OrUndefined<ViewClientOutputOf<App, Pattern>>;

/** A value that can also be absent. */
export type OrUndefined<Value> = Value | undefined;

/** Patterns whose server loader produces an output value. A unit loader has no output. */
export type ViewServerOutputPattern<App extends AppContract> = {
	[Pattern in ViewPattern<App>]: IsAny<
		ViewServerOutputOf<App, Pattern>
	> extends true
		? Pattern
		: [ViewServerOutputOf<App, Pattern>] extends [undefined]
			? never
			: Pattern;
}[ViewPattern<App>];

/** The declared errors of the server loaders of one or more pages. */
export type ViewDeclaredErrorOf<
	App extends AppContract,
	Pattern extends ViewPattern<App>,
> = {
	[Each in Pattern]: ViewContracts<App>[Each] extends {
		readonly error: infer DeclaredError;
	}
		? DeclaredError
		: never;
}[Pattern];

/** Contract for the application's optional not-found view. */
export type NotFoundViewContract<App extends AppContract> = App extends {
	readonly notFoundView: infer Contract;
}
	? Contract
	: never;
/** Server loader output of the dedicated not-found view; `undefined` when it has no server loader. */
export type NotFoundViewServerOutput<App extends AppContract> =
	NotFoundViewContract<App> extends {
		readonly output: infer Output;
	}
		? Output
		: undefined;

/** Client loader output of the dedicated not-found view; `undefined` when it has no client loader. */
export type NotFoundViewClientOutput<App extends AppContract> =
	NotFoundViewContract<App> extends {
		readonly clientLoader: infer ClientLoader;
	}
		? ClientLoaderOutput<ClientLoader, "blocking">
		: undefined;

/** Declared error type of the dedicated not-found view's server loader, or `never` when none is declared. */
export type NotFoundViewDeclaredError<App extends AppContract> =
	NotFoundViewContract<App> extends {
		readonly error: infer DeclaredError;
	}
		? DeclaredError
		: never;

/** Pattern match entry emitted when the server renders the dedicated in-layout not-found view. */
export type NotFoundPatternMatch<App extends AppContract> = [
	NotFoundViewContract<App>,
] extends [never]
	? never
	: {
			/** Wire pattern identifying the dedicated not-found view. */
			readonly pattern: NotFoundViewPattern;
			/** Always empty because the not-found view has no path parameters. */
			readonly params: Readonly<Record<never, string>>;
			/** Always empty because the not-found view has no splat segments. */
			readonly splatValues: ReadonlyArray<string>;
			/** Always `undefined` because the not-found view declares no typed search input. */
			readonly input: undefined;
			/** Server loader output for the not-found view. */
			readonly serverOutput: NotFoundViewServerOutput<App>;
			/** Client loader output for the not-found view, when present. */
			readonly clientOutput: OrUndefined<NotFoundViewClientOutput<App>>;
		};

/** Route patterns that can declare an independent error component. */
export type ErrorViewPattern<App extends AppContract> =
	| ViewPattern<App>
	| (App extends { readonly notFoundView: unknown }
			? NotFoundViewPattern
			: never);

/** The declared server errors that a route can pass to its error component. */
export type ErrorViewDeclaredErrorOf<
	App extends AppContract,
	Pattern extends ErrorViewPattern<App>,
> = Pattern extends NotFoundViewPattern
	? NotFoundViewDeclaredError<App>
	: Pattern extends ViewPattern<App>
		? ViewDeclaredErrorOf<App, Pattern>
		: never;

/** One page's facts as a view or the state reads them. */
export type PatternMatch<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = Pattern extends string
	? {
			/** Route pattern of this matched position. */
			readonly pattern: Pattern;
			/** Decoded dynamic path parameters declared by this position's pattern. */
			readonly params: ViewParamsOf<Pattern>;
			/** Decoded trailing splat segments captured by this position, or an empty array. */
			readonly splatValues: ReadonlyArray<string>;
			/** Decoded search input for this position's own loader contract, or `undefined` when none is declared. */
			readonly input: ViewInputOf<App, Pattern>;
			/** Output returned by this position's server loader (wrapped in `LayerDataState` for `"immediate"` routes with a server loader). */
			readonly serverOutput: ViewServerOutputPropOf<App, Pattern>;
			/** Output returned by this position's client loader (wrapped in `LayerDataState` for `"immediate"` routes with a client loader). */
			readonly clientOutput: PatternMatchClientOutputOf<App, Pattern>;
		}
	: never;

/** Discriminated union of `PatternMatch` across every route pattern declared in the application (plus the dedicated not-found view when declared). */
export type AnyPatternMatch<App extends AppContract> =
	| PatternMatch<App>
	| NotFoundPatternMatch<App>;

/** A page given by one of the application's patterns, with its params, splat values, search input, and hash. */
export type PageTarget<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = Pattern extends string
	? {
			/** Disallowed on typed pattern targets; use `HrefTarget` for raw URLs. */
			readonly href?: never;
			/** Target route pattern, including a layout pattern addressing its explicit index route. */
			readonly pattern: DestinationPattern<Pattern>;
			/** Optional URL fragment identifier, with or without a leading `#`. */
			readonly hash?: string;
		} & ParamsField<Pattern> &
			SplatField<Pattern> &
			InputField<DestinationSearch<App, Pattern>>
	: never;

/** A target given by a raw href, which the build does not check. */
export type HrefTarget = {
	/** Raw URL or relative path string. */
	readonly href: string;
	/** Disallowed on raw href targets. */
	readonly pattern?: never;
	/** Disallowed on raw href targets. */
	readonly params?: never;
	/** Disallowed on raw href targets. */
	readonly splatValues?: never;
	/** Disallowed on raw href targets. */
	readonly input?: never;
	/** Disallowed on raw href targets. */
	readonly hash?: never;
};

/** What `navigate` and `Link` accept: a page target or a raw href. */
export type NavTarget<App extends AppContract> = PageTarget<App> | HrefTarget;

/** The runtime form of a target. */
export type RawTarget =
	| HrefTarget
	| {
			readonly href?: never;
			readonly pattern: string;
			readonly params?: Readonly<Record<string, string>> | undefined;
			readonly splatValues?: ReadonlyArray<string> | undefined;
			readonly input?: unknown;
			readonly hash?: string | undefined;
	  };

/** Fetch options for a declared endpoint. Vorma sets the method, body, and cancellation signal. */
export type ApiEndpointRequestOptions = Omit<
	RequestInit,
	"method" | "body" | "signal" | "mode"
> & {
	/** The request mode must permit Vorma's protocol headers. */
	readonly mode?: Exclude<
		RequestMode,
		typeof FETCH_MODE_NO_CORS | "navigate"
	>;
};

type ApiEndpointKind = "query" | "mutation";

/**
 * The input of a call. A form endpoint takes `formInput`: the form's fields
 * as an object, or a `FormData`. Every other endpoint with an input takes
 * `input`.
 */
type ApiEndpointInputField<Contract, Method extends string> = Contract extends {
	readonly formInput: infer Fields;
}
	? { readonly formInput: Fields | FormData; readonly input?: never }
	: Contract extends { readonly input: infer Input }
		? [Input] extends [undefined]
			? { readonly input?: never; readonly formInput?: never }
			: {
					readonly input:
						| Input
						| (Method extends "GET" ? FormData : never);
					readonly formInput?: never;
				}
		: { readonly input?: never; readonly formInput?: never };

type ApiEndpointCommon = {
	/** When true, excludes this endpoint call from the client work indicator. */
	readonly skipWorkIndicator?: boolean;
	/** Native Fetch request options merged into the endpoint request. */
	readonly requestOptions?: ApiEndpointRequestOptions;
	/**
	 * A later call with the same key stops the client from waiting for this call.
	 * A mutation that reached the server can still commit, even after the later
	 * call succeeds. Enforce write ordering on the server when order matters.
	 */
	readonly supersedeKey?: string;
};

type ApiEndpointCallFor<App extends AppContract, Kind extends ApiEndpointKind> =
	string extends Extract<keyof ApiEndpointContracts<App>, string>
		? ApiEndpointCommon & {
				/** Endpoint category (`"query"` or `"mutation"`). */
				readonly kind: Kind;
				/** HTTP method declared by the endpoint. */
				readonly method: string;
				/** Route pattern declared by the endpoint. */
				readonly pattern: string;
				/** Dynamic path parameters for the endpoint pattern. */
				readonly params?: Readonly<Record<string, string>>;
				/** Trailing splat segments for the endpoint pattern. */
				readonly splatValues?: ReadonlyArray<string>;
				/** Structured query or JSON request payload for the endpoint. */
				readonly input?: unknown;
				/** Form or multipart request payload for form endpoints. */
				readonly formInput?: unknown;
			} & (Kind extends "mutation"
					? {
							/** When true, prevents this mutation from scheduling automatic post-dispatch revalidation. */
							readonly skipAutoRevalidate?: boolean;
						}
					: { readonly skipAutoRevalidate?: never })
		: {
				[
					Identity in Extract<keyof ApiEndpointContracts<App>, string>
				]: ApiEndpointContracts<App>[Identity] extends {
					readonly kind: Kind;
				}
					? Identity extends `${infer Method} ${infer Pattern}`
						? ApiEndpointCommon & {
								readonly kind: Kind;
								readonly method: Method;
								readonly pattern: Pattern;
							} & (Kind extends "mutation"
									? { readonly skipAutoRevalidate?: boolean }
									: { readonly skipAutoRevalidate?: never }) &
								ParamsField<Pattern> &
								SplatField<Pattern> &
								ApiEndpointInputField<
									ApiEndpointContracts<App>[Identity],
									Method
								>
						: never
					: never;
			}[Extract<keyof ApiEndpointContracts<App>, string>];

/** Typed descriptor for invoking a declared query API endpoint. */
export type QueryApiEndpointCall<App extends AppContract> = ApiEndpointCallFor<
	App,
	"query"
>;
/** Typed descriptor for invoking a declared mutation API endpoint. */
export type MutationApiEndpointCall<App extends AppContract> =
	ApiEndpointCallFor<App, "mutation">;
/** Union of all declared query and mutation API endpoint call descriptors. */
export type AnyApiEndpointCall<App extends AppContract> =
	| QueryApiEndpointCall<App>
	| MutationApiEndpointCall<App>;

/**
 * Turns every property of `Call` that its own endpoint declaration does not
 * take into `never`. A generic parameter hides excess properties from
 * TypeScript's own check, so a call is checked against its declaration's
 * property names instead. For example, `skipAutoRevalidate` belongs to
 * mutations only, and `body` belongs to no call.
 */
export type RejectUndeclaredOptions<
	App extends AppContract,
	Call extends AnyApiEndpointCall<App>,
> = Call extends unknown
	? {
			readonly [
				Name in Exclude<keyof Call, OptionNamesOfDeclaration<App, Call>>
			]: never;
		}
	: never;

type ApiEndpointIdentityNames = "kind" | "method" | "pattern";

type OptionNamesOfDeclaration<
	App extends AppContract,
	Call extends AnyApiEndpointCall<App>,
> =
	AnyApiEndpointCall<App> extends infer Declaration extends
		AnyApiEndpointCall<App>
		? Declaration extends unknown
			? Pick<Call, ApiEndpointIdentityNames> extends Pick<
					Declaration,
					ApiEndpointIdentityNames
				>
				? keyof Declaration
				: never
			: never
		: never;

/** The runtime form of an endpoint call. */
export type RawApiEndpointCall = ApiEndpointCommon & {
	readonly kind: ApiEndpointKind;
	readonly method: string;
	readonly pattern: string;
	readonly params?: Readonly<Record<string, string>> | undefined;
	readonly splatValues?: ReadonlyArray<string> | undefined;
	readonly input?: unknown;
	readonly formInput?: unknown;
	readonly skipAutoRevalidate?: boolean;
};

type ContractOf<
	App extends AppContract,
	Call extends { method: string; pattern: string },
> = Call extends { method: string; pattern: string }
	? `${Call["method"]} ${Call["pattern"]}` extends infer Identity extends
			keyof ApiEndpointContracts<App>
		? ApiEndpointContracts<App>[Identity]
		: never
	: never;

/** Resolved output type for an API endpoint call descriptor. */
export type ApiEndpointOutputOf<
	App extends AppContract,
	Call extends { method: string; pattern: string },
> = Call extends { method: string; pattern: string }
	? [ContractOf<App, Call>] extends [never]
		? unknown
		: ContractOf<App, Call> extends { readonly output: infer Output }
			? Output
			: unknown
	: never;

/** Resolved declared domain error type for an API endpoint call descriptor. */
export type ApiEndpointDeclaredErrorOf<
	App extends AppContract,
	Call extends { method: string; pattern: string },
> = Call extends { method: string; pattern: string }
	? [ContractOf<App, Call>] extends [never]
		? unknown
		: ContractOf<App, Call> extends { readonly error: infer DeclaredError }
			? DeclaredError
			: unknown
	: never;
