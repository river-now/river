import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type { RedirectStatus } from "../protocol/contract.ts";
import {
	HTTP_PROTOCOL,
	PATTERN_PROTOCOL,
	TRANSPORT_QUERY_KEYS,
} from "../protocol/contract.ts";
import { searchWithoutKeys } from "../protocol/search.ts";
import type {
	AssetPreloadPayload,
	NavPayload,
	BootstrapPayload,
	PagePayload,
} from "../protocol/wire.ts";
import { readAssetPreloadPayload, readNavPayload } from "../protocol/wire.ts";
import { getBootMetadata } from "./boot-metadata.ts";
import { pageSubmission } from "./coherence.ts";
import type { BootMetadata, ClientCtx } from "./ctx.ts";
import {
	prohibitsResponseReuse,
	readClientRedirect,
	readResponseText,
	responseMediaType,
	sendPreparedRequest,
} from "./http-transport.ts";
import { readDestination } from "./targets.ts";
import type { BuildSkew, PageRequestKind } from "./types.ts";

export type PageRead<Payload = NavPayload> =
	| {
			readonly kind: "payload";
			readonly payload: Payload;
			readonly prohibitsReuse: boolean;
			readonly assetBuildId: string;
	  }
	/** Vorma's redirect of the read. */
	| {
			readonly kind: "redirect";
			readonly prohibitsReuse: boolean;
			readonly location: string;
			readonly baseUrl: URL;
			readonly status: RedirectStatus;
	  }
	| { readonly kind: "build-skew"; readonly skew: BuildSkew }
	/**
	 * The response is not Vorma's page payload: a redirect that Vorma did not
	 * make, a response without Vorma's build ID, or a response that is not
	 * successful and carries no JSON payload.
	 */
	| { readonly kind: "document" }
	| { readonly kind: "failure"; readonly cause: unknown };

const REQUEST_HEADERS = HTTP_PROTOCOL.requestHeaders;
const RESPONSE_HEADERS = HTTP_PROTOCOL.responseHeaders;
const QUERY_KEYS = HTTP_PROTOCOL.queryKeys;

const TRANSPORT_KEYS: ReadonlySet<string> = new Set(TRANSPORT_QUERY_KEYS);

function applicationSearch(url: URL): string {
	return searchWithoutKeys(url, TRANSPORT_KEYS);
}

/** The URL without Vorma's transport query parameters (`vorma-json` and `vorma-assets`). */
export function stripTransportKeys(url: URL): URL {
	const stripped = new URL(url.href);
	stripped.search = applicationSearch(url);
	return stripped;
}

/**
 * The page request's URL: the destination without its hash and without
 * Vorma's transport keys, with the transport key `queryKey` appended, which
 * names the client's build.
 */
function buildPageRequestUrl(input: {
	readonly url: URL;
	readonly metadata: BootMetadata;
	readonly queryKey: string;
}): URL {
	const kept = applicationSearch(input.url);
	const appended = `${encodeURIComponent(input.queryKey)}=${encodeURIComponent(input.metadata.clientBuildId)}`;
	const requestUrl = new URL(input.url.href);
	requestUrl.hash = "";
	requestUrl.search = kept === "" ? `?${appended}` : `${kept}&${appended}`;
	return requestUrl;
}

/** A page answer's JSON body, with the response that carried it. */
type PageJson = {
	readonly value: unknown;
	readonly response: Response;
};

/**
 * Builds the page request for a destination with the transport key
 * `queryKey`, runs the application's request preparation, sends it inside an
 * isolated request `Scope`, and classifies the response. The request never
 * follows an HTTP redirect itself: a redirect that Vorma did not make, such
 * as an authentication proxy's, makes the read a `document` read, so that a
 * navigation loads the requested URL as a document and the browser follows
 * the redirect.
 */
function sendPageRead(
	ctx: ClientCtx,
	input: {
		readonly url: URL;
		readonly queryKey: string;
		readonly submission?: ReturnType<typeof pageSubmission>;
		readonly bypassCache?: boolean | undefined;
		readonly requestKind: PageRequestKind;
	},
): Effect.Effect<PageRead<PageJson>> {
	return Effect.scoped(
		Effect.gen(function* () {
			const metadata = getBootMetadata(ctx);
			const requestUrl = buildPageRequestUrl({
				url: input.url,
				metadata,
				queryKey: input.queryKey,
			});
			const built = Result.try(() => {
				return new Request(requestUrl, {
					headers: {
						...(input.submission === undefined
							? {}
							: {
									[REQUEST_HEADERS.coherence]:
										input.submission.header,
								}),
						[REQUEST_HEADERS.accept]: HTTP_PROTOCOL.mediaTypes.json,
						[REQUEST_HEADERS.protocolVersion]:
							metadata.protocolVersion,
						[REQUEST_HEADERS.runtimeVersion]:
							metadata.runtimeVersion,
						[REQUEST_HEADERS.contractVersion]:
							metadata.contractVersion,
						[REQUEST_HEADERS.clientAcceptsRedirect]:
							HTTP_PROTOCOL.headerFlagValue,
					},
					redirect: HTTP_PROTOCOL.fetch.redirect.manual,
				});
			});
			if (Result.isFailure(built)) {
				return { kind: "failure", cause: built.failure };
			}
			const sent = yield* sendPreparedRequest(ctx, {
				request: built.success,
				requestKind: input.requestKind,
				callId: undefined,
				// A required refresh must reach the server even after every proof
				// was retired, or when the mounted proofs exceed one header.
				bypassCache:
					input.bypassCache === true ||
					input.requestKind === "revalidation" ||
					ctx.decisions.freshness.state.kind === "outstanding" ||
					(input.requestKind === "nav" &&
						ctx.coreState.frame?.coherence !== undefined),
				redirect: HTTP_PROTOCOL.fetch.redirect.manual,
			});
			if (sent.kind !== "ok") {
				return { kind: "failure", cause: sent.cause };
			}
			const response = sent.response;
			if (response.type === HTTP_PROTOCOL.fetch.opaqueRedirect) {
				return { kind: "document" };
			}
			const strippedRequestUrl = stripTransportKeys(requestUrl);
			const requestedHref = readDestination(strippedRequestUrl);
			const serverBuildId = response.headers.get(
				RESPONSE_HEADERS.clientBuildId,
			);
			const runtimeVersion = response.headers.get(
				RESPONSE_HEADERS.runtimeVersion,
			);
			if (
				response.headers.has(RESPONSE_HEADERS.buildSkew) ||
				(serverBuildId !== null &&
					(response.headers.get(RESPONSE_HEADERS.protocolVersion) !==
						metadata.protocolVersion ||
						response.headers.get(
							RESPONSE_HEADERS.contractVersion,
						) !== metadata.contractVersion ||
						!runtimeVersion ||
						(metadata.runtimeVersion !==
							HTTP_PROTOCOL.bundledRuntime &&
							runtimeVersion !== metadata.runtimeVersion)))
			) {
				return {
					kind: "build-skew",
					skew: {
						clientBuildId: metadata.clientBuildId,
						serverBuildId: serverBuildId ?? undefined,
						requestedHref,
						requestKind: input.requestKind,
						status: response.status,
					},
				};
			}
			if (!serverBuildId) {
				return { kind: "document" };
			}
			const prohibitsReuse =
				ctx.options.prepareRequestFn !== undefined ||
				prohibitsResponseReuse(response.headers);
			const redirect = readClientRedirect(response.headers);
			if (redirect.kind === "invalid") {
				return { kind: "failure", cause: redirect.error };
			}
			if (redirect.kind === "redirect") {
				// Resolve references against the destination without transport query keys.
				const baseUrl = Result.try(() => {
					const stripped = stripTransportKeys(
						new URL(response.url || requestUrl.href),
					);
					stripped.hash = "";
					return stripped;
				});
				return Result.isSuccess(baseUrl)
					? {
							kind: "redirect",
							prohibitsReuse,
							location: redirect.location,
							baseUrl: baseUrl.success,
							status: redirect.status,
						}
					: { kind: "failure", cause: baseUrl.failure };
			}

			const isJson =
				responseMediaType(response.headers) ===
				HTTP_PROTOCOL.mediaTypes.json;
			if (!response.ok && !isJson) {
				// The document request for the same URL shows the server's answer.
				return { kind: "document" };
			}
			if (!isJson) {
				return {
					kind: "failure",
					cause: new Error(
						`The page request answered with the content type ${JSON.stringify(response.headers.get(RESPONSE_HEADERS.contentType))}.`,
					),
				};
			}
			const body = yield* readResponseText(response);
			if (body.kind !== "ok") {
				return { kind: "failure", cause: body.cause };
			}
			const parsed = Result.try(() => JSON.parse(body.text) as unknown);
			if (Result.isFailure(parsed)) {
				return { kind: "failure", cause: parsed.failure };
			}
			return {
				kind: "payload",
				payload: { value: parsed.success, response },
				prohibitsReuse,
				// A bundled UI keeps its local asset generation across compatible
				// server releases. Only browser modules follow the deployment.
				assetBuildId:
					ctx.host.moduleDelivery === "bundled"
						? metadata.clientBuildId
						: serverBuildId,
			};
		}),
	);
}

/** A bundled host resolves views locally by pattern. Preserve which routes require a view. */
export function pageForHost(
	ctx: Pick<ClientCtx, "host">,
	page: BootstrapPayload,
): BootstrapPayload;
export function pageForHost(
	ctx: Pick<ClientCtx, "host">,
	page: NavPayload,
): NavPayload;
export function pageForHost(
	ctx: Pick<ClientCtx, "host">,
	page: NavPayload | BootstrapPayload,
): NavPayload | BootstrapPayload {
	if (ctx.host.moduleDelivery !== "bundled") {
		return page;
	}
	const local: PagePayload = {
		guaranteedPrefixLength: page.guaranteedPrefixLength,
		immediatePacks: [],
		routes: page.routes.map(
			({ moduleUrl, errorView, requiresResidentView, ...record }) => {
				return {
					...record,
					moduleUrl: null,
					cssBundles: [],
					...(moduleUrl !== null || requiresResidentView
						? { requiresResidentView: true as const }
						: {}),
					...(errorView === undefined
						? {}
						: { errorView: { pattern: errorView.pattern } }),
				};
			},
		),
		failure:
			page.failure?.errorView === undefined
				? page.failure
				: {
						...page.failure,
						errorView: { pattern: page.failure.errorView.pattern },
					},
	};
	return "modulePreloadUrls" in page
		? { ...page, ...local, modulePreloadUrls: [], cssBundles: [] }
		: { ...page, ...local };
}

/** Reads a page's navigation payload for a navigation, a prefetch, or a revalidation. */
export function readPage(
	ctx: ClientCtx,
	input: {
		readonly url: URL;
		readonly requestKind: Exclude<PageRequestKind, "asset-preload">;
		readonly bypassCache?: boolean | undefined;
	},
): Effect.Effect<PageRead> {
	const submission =
		input.requestKind === "prefetch" ? undefined : pageSubmission(ctx);
	return Effect.map(
		sendPageRead(ctx, {
			...input,
			submission,
			queryKey: QUERY_KEYS.viewPayload,
		}),
		(read): PageRead => {
			if (read.kind !== "payload") {
				return read;
			}
			const { value, response } = read.payload;
			const exactBuild =
				response.headers.get(RESPONSE_HEADERS.clientBuildId) ===
				getBootMetadata(ctx).clientBuildId;
			const payload = readNavPayload(
				value,
				exactBuild ? submission?.records : undefined,
			);
			if (Result.isFailure(payload)) {
				return { kind: "failure", cause: payload.failure };
			}
			const failure = payload.success.failure;
			const isNotFoundPage =
				failure === undefined &&
				payload.success.routes.at(-1)?.pattern ===
					PATTERN_PROTOCOL.notFoundPattern;
			if (
				failure === undefined
					? isNotFoundPage
						? response.status !== 404
						: !response.ok
					: failure.status !== response.status
			) {
				return {
					kind: "failure",
					cause: new Error(
						"The page payload does not match the HTTP response status.",
					),
				};
			}
			// A compatible build may serve a complete answer. It cannot extend
			// the running build's proofs or negotiate a live subscription.
			const page = payload.success;
			return {
				kind: "payload",
				prohibitsReuse:
					read.prohibitsReuse ||
					page.routes.some(
						(record) => record.requiresServerRead === true,
					),
				payload: pageForHost(
					ctx,
					exactBuild || page.coherence === undefined
						? page
						: {
								...page,
								coherence: {},
								routes: page.routes.map(
									({ coherenceToken: _proof, ...record }) =>
										record,
								),
							},
				),
				assetBuildId: read.assetBuildId,
			};
		},
	);
}

/**
 * Reads the assets that the server discloses for preloading a page. The
 * server answers a page that its task middleware rejects with that status and
 * no assets, and an unmatched page with status 404 and the assets of the
 * not-found page.
 */
export function readAssetPreload(
	ctx: ClientCtx,
	input: { readonly url: URL },
): Effect.Effect<PageRead<AssetPreloadPayload>> {
	return Effect.map(
		sendPageRead(ctx, {
			url: input.url,
			queryKey: QUERY_KEYS.assetPreload,
			requestKind: "asset-preload",
		}),
		(read): PageRead<AssetPreloadPayload> => {
			if (read.kind !== "payload") {
				return read;
			}
			const payload = readAssetPreloadPayload(read.payload.value);
			return Result.isFailure(payload)
				? { kind: "failure", cause: payload.failure }
				: {
						kind: "payload",
						payload: payload.success,
						prohibitsReuse: read.prohibitsReuse,
						assetBuildId: read.assetBuildId,
					};
		},
	);
}
