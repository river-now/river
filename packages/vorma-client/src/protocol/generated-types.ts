import type { PATTERN_PROTOCOL, TRANSITION_MODE_PROTOCOL } from "./contract.ts";

/*
Type-level readers of the application's generated types. The build writes a
`declare module "@vorma/client"` augmentation of `VormaGeneratedTypes` with the
fields `views`, `apiEndpoints`, and `assets`; no application file imports it.
Before the first build the interface is empty: patterns accept any string and
outputs are `any`. A client project type-checks in that state only as far as
`any` allows: under `noImplicitAny`, a callback over an output of type `any`
has parameters without a type. Static public assets are imported as `@public/*`
ESM modules declared in the generated ambient declaration file. A project with
strict options runs the build before its typecheck.

`views` maps a pattern to `{ input; output; search; clientLoader: { success };
error }`. `apiEndpoints` maps `"METHOD /pattern"` to
`{ kind; input; output; error }`. `assets` is the union of static public asset names.
*/

type DynamicParamPrefix = (typeof PATTERN_PROTOCOL)["dynamicParamPrefix"];
type SplatSegment = (typeof PATTERN_PROTOCOL)["splatSegment"];
type IndexSegment = (typeof PATTERN_PROTOCOL)["indexSegment"];

/** Reserved wire identity for an application's dedicated in-layout not-found view. */
export type NotFoundViewPattern = (typeof PATTERN_PROTOCOL)["notFoundPattern"];

/**
 * Navigation transition mode declared for a route in Rust (`ViewLoader::immediate`
 * opts into `"immediate"`; all other routes default to `"blocking"`).
 *
 * - `"blocking"`: waits for server loaders, `clientLoader`s, view modules, and
 *   managed stylesheets before committing, passing ready `serverOutput` and
 *   `clientOutput` values directly to views.
 * - `"immediate"`: can commit synchronously when the client can resolve the
 *   route locally and the view modules and stylesheets are ready. Views receive
 *   `LayerDataState` props that update as loaders finish.
 */
export type TransitionMode =
	(typeof TRANSITION_MODE_PROTOCOL)[keyof typeof TRANSITION_MODE_PROTOCOL];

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
	  }
	/** Initial client boot failed before the initial page could mount. */
	| {
			readonly kind: "boot-failure";
			/** HTTP-style status code associated with the boot failure. */
			readonly status: number;
			/** Public error message describing the boot failure. */
			readonly clientMsg: string;
			/** Underlying cause of the boot failure. */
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

/** Augmented by the build's generated file. */
// oxlint-disable-next-line typescript/no-empty-object-type, typescript/consistent-type-definitions -- TypeScript declaration merging requires interface.
export interface VormaGeneratedTypes {}

type UntypedView = {
	readonly input: any;
	readonly output: any;
	readonly search: any;
	readonly clientLoader: { readonly success: any };
	readonly error: any;
	readonly transitionMode: "blocking";
	readonly hasServerLoader: boolean;
};

type UntypedApiEndpoint = {
	readonly kind: "query" | "mutation";
	readonly input: any;
	readonly output: any;
	readonly error: any;
};

/** The application's client Effect services from the client entry's default export; `never` when absent. */
export type ClientServices = VormaGeneratedTypes extends {
	readonly services: infer Services;
}
	? Services
	: never;

/** Generated map of route patterns to their view loader contracts, falling back to untyped views before the first build. */
export type ViewContracts = VormaGeneratedTypes extends {
	readonly views: infer Views;
}
	? Views
	: Readonly<Record<string, UntypedView>>;

/** Generated map of `"METHOD /pattern"` keys to their API endpoint contracts, falling back to untyped endpoints before the first build. */
export type ApiEndpointContracts = VormaGeneratedTypes extends {
	readonly apiEndpoints: infer ApiEndpoints;
}
	? ApiEndpoints
	: Readonly<Record<string, UntypedApiEndpoint>>;

/** The names of the application's static public assets, as relative paths without a leading slash. */
export type StaticPublicAssetName = VormaGeneratedTypes extends {
	readonly assets: infer Asset extends string;
}
	? Asset
	: string;

/** Union of declared route pattern strings in the application, or `string` before the first build. */
export type ViewPattern = Extract<keyof ViewContracts, string>;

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

type RequiredKeys<Value> = Value extends object
	? {
			[Key in keyof Value]-?: {} extends Pick<Value, Key> ? never : Key;
		}[keyof Value]
	: never;

type IsAny<Value> = 0 extends 1 & Value ? true : false;

/** The `input` field: absent for a page without search input, and optional for an application without generated types. */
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
export type ViewSearchOf<Pattern extends ViewPattern> =
	ViewContracts[Pattern] extends {
		readonly search: infer Search;
	}
		? Search
		: undefined;

/**
 * The search input of one view's own loaders, decoded with that view's own
 * contract; `undefined` for a view without a loader. Every read of a view's
 * input has this type.
 */
export type ViewInputOf<Pattern extends ViewPattern> =
	ViewContracts[Pattern] extends { readonly input: infer Input }
		? Input
		: undefined;

/** The server loader output of a page; `undefined` for a page without a loader. */
export type ViewServerOutputOf<Pattern extends ViewPattern> =
	ViewContracts[Pattern] extends { readonly output: infer Output }
		? Output
		: never;

/** The client loader output of a page; `undefined` for a page without a client loader. */
export type ViewClientOutputOf<Pattern extends ViewPattern> =
	ViewContracts[Pattern] extends {
		readonly clientLoader: { readonly success: infer Success };
	}
		? Success
		: undefined;

/** Declared navigation transition mode of a view route (`"blocking"` by default). */
export type ViewTransitionModeOf<Pattern extends ViewPattern> =
	ViewContracts[Pattern] extends {
		readonly transitionMode: infer Mode extends TransitionMode;
	}
		? Mode
		: "blocking";

/** Whether a view route executes a Rust server loader (`false` for `ClientOnly` routes). */
export type ViewHasServerLoaderOf<Pattern extends ViewPattern> =
	ViewContracts[Pattern] extends {
		readonly hasServerLoader: infer HasServerLoader extends boolean;
	}
		? HasServerLoader
		: true;

/** Server output type received by a view component and `PatternMatch` for `Pattern`. */
export type ViewServerOutputPropOf<Pattern extends ViewPattern> =
	ViewTransitionModeOf<Pattern> extends "immediate"
		? [ViewHasServerLoaderOf<Pattern>] extends [false]
			? undefined
			: LayerDataState<ViewServerOutputOf<Pattern>, PageError>
		: ViewServerOutputOf<Pattern>;

/** Client loader output type received by a view component for `Pattern` and `ClientOutput`. */
export type ViewClientOutputPropOf<
	Pattern extends ViewPattern,
	ClientOutput,
	HasClientLoader extends boolean = [ClientOutput] extends [undefined]
		? false
		: true,
> =
	ViewTransitionModeOf<Pattern> extends "immediate"
		? HasClientLoader extends true
			? LayerDataState<ClientOutput, PageError>
			: undefined
		: ClientOutput;

type PatternMatchClientOutputOf<Pattern extends ViewPattern> =
	ViewTransitionModeOf<Pattern> extends "immediate"
		? IsAny<ViewClientOutputOf<Pattern>> extends true
			? OrUndefined<
					LayerDataState<ViewClientOutputOf<Pattern>, PageError>
				>
			: [ViewClientOutputOf<Pattern>] extends [undefined]
				? undefined
				: LayerDataState<ViewClientOutputOf<Pattern>, PageError>
		: OrUndefined<ViewClientOutputOf<Pattern>>;

/**
 * A value or `undefined`. Output types are `any` before the first build, and
 * a union written directly with `any` collapses to `any`, so output types that
 * can be absent go through this generic alias.
 */
export type OrUndefined<Value> = Value | undefined;

/** The patterns for pages with a server loader. */
export type ViewServerLoaderPattern = {
	[Pattern in ViewPattern]: IsAny<ViewServerOutputOf<Pattern>> extends true
		? Pattern
		: [ViewServerOutputOf<Pattern>] extends [undefined]
			? never
			: Pattern;
}[ViewPattern];

/** The declared errors of the server loaders of one or more pages. */
export type ViewDeclaredErrorOf<Pattern extends ViewPattern> = {
	[Each in Pattern]: ViewContracts[Each] extends {
		readonly error: infer DeclaredError;
	}
		? DeclaredError
		: never;
}[Pattern];

type UntypedNotFoundView = {
	/** Server loader output of the not-found view. */
	readonly output: any;
	/** Client loader contract of the not-found view. */
	readonly clientLoader: { readonly success: any };
	/** Declared server loader error of the not-found view. */
	readonly error: any;
};

/** Generated contract for the dedicated in-layout not-found view, falling back to untyped before the first build. */
export type NotFoundViewContract = VormaGeneratedTypes extends {
	readonly views: unknown;
}
	? VormaGeneratedTypes extends {
			readonly notFoundView: infer Contract;
		}
		? Contract
		: never
	: UntypedNotFoundView;

/** Server loader output of the dedicated not-found view; `undefined` when it has no server loader. */
export type NotFoundViewServerOutput = NotFoundViewContract extends {
	readonly output: infer Output;
}
	? Output
	: undefined;

/** Client loader output of the dedicated not-found view; `undefined` when it has no client loader. */
export type NotFoundViewClientOutput = NotFoundViewContract extends {
	readonly clientLoader: { readonly success: infer Success };
}
	? Success
	: undefined;

/** Declared error type of the dedicated not-found view's server loader, or `never` when none is declared. */
export type NotFoundViewDeclaredError = NotFoundViewContract extends {
	readonly error: infer DeclaredError;
}
	? DeclaredError
	: never;

/** Pattern match entry emitted when the server renders the dedicated in-layout not-found view. */
export type NotFoundPatternMatch = [NotFoundViewContract] extends [never]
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
			readonly serverOutput: NotFoundViewServerOutput;
			/** Client loader output for the not-found view, when present. */
			readonly clientOutput: OrUndefined<NotFoundViewClientOutput>;
		};

/** Route patterns that can declare an independent error component. */
export type ErrorViewPattern = AnyPatternMatch["pattern"];

/** The declared server errors that a route can pass to its error component. */
export type ErrorViewDeclaredErrorOf<Pattern extends ErrorViewPattern> =
	Pattern extends NotFoundViewPattern
		? NotFoundViewDeclaredError
		: Pattern extends ViewPattern
			? ViewDeclaredErrorOf<Pattern>
			: never;

/** One page's facts as a view or the state reads them. */
export type PatternMatch<Pattern extends ViewPattern = ViewPattern> = {
	/** Route pattern of this matched position. */
	readonly pattern: Pattern;
	/** Decoded dynamic path parameters declared by this position's pattern. */
	readonly params: ViewParamsOf<Pattern>;
	/** Decoded trailing splat segments captured by this position, or an empty array. */
	readonly splatValues: ReadonlyArray<string>;
	/** Decoded search input for this position's own loader contract, or `undefined` when none is declared. */
	readonly input: ViewInputOf<Pattern>;
	/** Output returned by this position's server loader (wrapped in `LayerDataState` for `"immediate"` routes with a server loader). */
	readonly serverOutput: ViewServerOutputPropOf<Pattern>;
	/** Output returned by this position's client loader (wrapped in `LayerDataState` for `"immediate"` routes with a client loader). */
	readonly clientOutput: PatternMatchClientOutputOf<Pattern>;
};

/** Discriminated union of `PatternMatch` across every route pattern declared in the application (plus the dedicated not-found view when declared). */
export type AnyPatternMatch =
	| {
			[Pattern in ViewPattern]: PatternMatch<Pattern>;
	  }[ViewPattern]
	| NotFoundPatternMatch;

/** A page given by one of the application's patterns, with its params, splat values, search input, and hash. */
export type PageTarget<Pattern extends ViewPattern = ViewPattern> =
	Pattern extends string
		? {
				/** Disallowed on typed pattern targets; use `HrefTarget` for raw URLs. */
				readonly href?: never;
				/** Target route pattern, including a layout pattern addressing its explicit index route. */
				readonly pattern: DestinationPattern<Pattern>;
				/** Optional URL fragment identifier, with or without a leading `#`. */
				readonly hash?: string;
			} & ParamsField<Pattern> &
				SplatField<Pattern> &
				InputField<ViewSearchOf<Pattern>>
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
export type NavTarget = PageTarget | HrefTarget;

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

/** Endpoint request options, which the platform's `fetch` takes. */
export type ApiEndpointRequestOptions = Omit<
	RequestInit,
	"method" | "body" | "signal"
>;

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
	/** A later call with the same key cancels this call while it is unfinished. */
	readonly supersedeKey?: string;
};

type ApiEndpointCallFor<Kind extends ApiEndpointKind> =
	string extends Extract<keyof ApiEndpointContracts, string>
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
					: {})
		: {
				[
					Identity in Extract<keyof ApiEndpointContracts, string>
				]: ApiEndpointContracts[Identity] extends {
					readonly kind: Kind;
				}
					? Identity extends `${infer Method} ${infer Pattern}`
						? ApiEndpointCommon & {
								readonly kind: Kind;
								readonly method: Method;
								readonly pattern: Pattern;
							} & (Kind extends "mutation"
									? { readonly skipAutoRevalidate?: boolean }
									: {}) &
								ParamsField<Pattern> &
								SplatField<Pattern> &
								ApiEndpointInputField<
									ApiEndpointContracts[Identity],
									Method
								>
						: never
					: never;
			}[Extract<keyof ApiEndpointContracts, string>];

/** Typed descriptor for invoking a declared query API endpoint. */
export type QueryApiEndpointCall = ApiEndpointCallFor<"query">;
/** Typed descriptor for invoking a declared mutation API endpoint. */
export type MutationApiEndpointCall = ApiEndpointCallFor<"mutation">;
/** Union of all declared query and mutation API endpoint call descriptors. */
export type AnyApiEndpointCall = QueryApiEndpointCall | MutationApiEndpointCall;

/**
 * Turns every property of `Call` that its own endpoint declaration does not
 * take into `never`. A generic parameter hides excess properties from
 * TypeScript's own check, so a call is checked against its declaration's
 * property names instead. For example, `skipAutoRevalidate` belongs to
 * mutations only, and `body` belongs to no call.
 */
export type RejectUndeclaredOptions<Call extends AnyApiEndpointCall> =
	Call extends unknown
		? {
				readonly [
					Name in Exclude<keyof Call, OptionNamesOfDeclaration<Call>>
				]: never;
			}
		: never;

type ApiEndpointIdentityNames = "kind" | "method" | "pattern";

type OptionNamesOfDeclaration<Call extends AnyApiEndpointCall> =
	AnyApiEndpointCall extends infer Declaration extends AnyApiEndpointCall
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

type ContractOf<Call extends { method: string; pattern: string }> =
	`${Call["method"]} ${Call["pattern"]}` extends infer Identity extends
		keyof ApiEndpointContracts
		? ApiEndpointContracts[Identity]
		: never;

/** Resolved output type for an API endpoint call descriptor, or `any` before the first build. */
export type ApiEndpointOutputOf<
	Call extends { method: string; pattern: string },
> = ContractOf<Call> extends { readonly output: infer Output } ? Output : any;

/** Resolved declared domain error type for an API endpoint call descriptor, or `any` before the first build. */
export type ApiEndpointDeclaredErrorOf<
	Call extends { method: string; pattern: string },
> =
	ContractOf<Call> extends { readonly error: infer DeclaredError }
		? DeclaredError
		: any;
