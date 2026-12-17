import * as Cause from "effect/Cause";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { FETCH_CACHE_NO_STORE, SSE_MEDIA_TYPE } from "primitives-ts/__internal";
import { createSseParser } from "primitives-ts/http/sse";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import { checkLivePath } from "../protocol/wire.ts";
import { getBootMetadata } from "./boot-metadata.ts";
import { activeTokens, readUnaffectedTokens } from "./coherence.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import {
	readClientRedirect,
	responseMediaType,
	sendPreparedRequest,
} from "./http-transport.ts";
import { registerWriteRevalidation } from "./revalidation.ts";
import { closeScope } from "./runtime.ts";

const { live } = HTTP_PROTOCOL.coherence;
const INITIAL_RETRY_MILLIS = 1000;
const MAX_RETRY_MILLIS = 30000;

type Subscription = {
	readonly path: string;
	readonly tokens: ReadonlyArray<string>;
	readonly body: string;
};

type Delivery =
	| { readonly kind: "retry" }
	| { readonly kind: "invalidate"; readonly unaffected: ReadonlySet<string> }
	| { readonly kind: "reset" }
	| { readonly kind: "reauthorize" }
	| { readonly kind: "refused" };

/** Each request carries the complete watch set. The server verifies all
 * proofs against current state at admission, including after a reconnect. */
function subscribe(
	ctx: ClientCtx,
	subscription: Subscription,
	onAcceptedFn: () => void,
): Effect.Effect<Delivery> {
	return Effect.scoped(
		Effect.gen(function* () {
			const metadata = getBootMetadata(ctx);
			const { requestHeaders, responseHeaders, fetch } = HTTP_PROTOCOL;
			const request = new Request(
				new URL(subscription.path, ctx.host.getCurrentHref()),
				{
					method: live.method,
					cache: FETCH_CACHE_NO_STORE,
					redirect: fetch.redirect.error,
					headers: {
						[requestHeaders.accept]: SSE_MEDIA_TYPE,
						[requestHeaders.contentType]:
							HTTP_PROTOCOL.mediaTypes.json,
						[requestHeaders.coherence]: live.header,
						[requestHeaders.clientBuildId]: metadata.clientBuildId,
						[requestHeaders.protocolVersion]:
							metadata.protocolVersion,
						[requestHeaders.apiVersion]: metadata.apiVersion,
						[requestHeaders.clientAcceptsRedirect]:
							HTTP_PROTOCOL.headerFlagValue,
					},
					body: subscription.body,
				},
			);
			const sent = yield* sendPreparedRequest(ctx, {
				request,
				requestKind: "live-invalidation",
				callId: undefined,
				liveBody: subscription.body,
				redirect: fetch.redirect.error,
			});
			if (sent.kind === "failed" || sent.response.status >= 500) {
				return { kind: "retry" } as const;
			}
			const { response } = sent;
			const { headers, body } = response;
			if (response.status === 403) {
				return { kind: "reauthorize" } as const;
			}
			if (
				response.status !== 200 ||
				response.redirected ||
				headers.get(responseHeaders.protocolVersion) !==
					metadata.protocolVersion ||
				headers.get(responseHeaders.apiVersion) !==
					metadata.apiVersion ||
				headers.has(responseHeaders.apiVersionRejected) ||
				headers.has(responseHeaders.buildSkew)
			) {
				return { kind: "refused" } as const;
			}
			const redirect = readClientRedirect(headers);
			if (redirect.kind === "redirect") {
				return { kind: "reauthorize" } as const;
			}
			if (
				redirect.kind === "invalid" ||
				body === null ||
				responseMediaType(headers) !== SSE_MEDIA_TYPE ||
				headers.get(responseHeaders.clientBuildId) !==
					metadata.clientBuildId
			) {
				return { kind: "refused" } as const;
			}
			onAcceptedFn();
			const parser = Result.getOrThrow(
				createSseParser({ maxFrameSize: live.maxFrameBytes }),
			);
			const reader = yield* Effect.acquireRelease(
				Effect.sync(() => body.getReader()),
				(owned) => {
					return Effect.sync(() => {
						void owned.cancel().catch(() => undefined);
						owned.releaseLock();
					});
				},
			);
			while (true) {
				const chunk = yield* Effect.result(
					Effect.tryPromise(() => reader.read()),
				);
				if (Result.isFailure(chunk) || chunk.success.done) {
					return { kind: "retry" } as const;
				}
				const bytes = chunk.success.value;
				let offset = 0;
				while (offset < bytes.length) {
					const parsed = parser.readFrame({ chunk: bytes, offset });
					if (Result.isFailure(parsed)) {
						return { kind: "refused" } as const;
					}
					offset = parsed.success.offset;
					const event = parsed.success.frame?.event;
					if (event === undefined) {
						continue;
					}
					if (event.eventType === live.reset) {
						return { kind: "reset" } as const;
					}
					const unaffected = readUnaffectedTokens(
						subscription.tokens,
						event.data,
					);
					if (
						event.eventType !== live.invalidate ||
						unaffected === undefined ||
						unaffected.size === subscription.tokens.length
					) {
						return { kind: "refused" } as const;
					}
					return { kind: "invalidate", unaffected } as const;
				}
			}
		}),
	);
}

type PendingRetry = {
	readonly kind: "awaiting-proofs";
	readonly generation: ClientCtx["generation"];
	readonly deniedBody: string;
};

type LiveState =
	| { readonly kind: "idle" | "overflow" }
	| {
			readonly kind: "refused" | "reauthorizing";
			readonly generation: ClientCtx["generation"];
	  }
	| PendingRetry
	| {
			readonly kind: "listening";
			readonly subscription: Subscription;
			readonly scope: Scope.Closeable;
			retry: PendingRetry | undefined;
	  };

function readSubscription(ctx: ClientCtx): Subscription | "idle" | "overflow" {
	const { lifecycle, frame, revalidation } = ctx.coreState;
	if (
		lifecycle !== "ready" ||
		frame.coherence?.livePath === undefined ||
		frame.generation !== ctx.generation ||
		revalidation.phase === "running" ||
		revalidation.phase === "scheduled"
	) {
		return "idle";
	}
	const tokens = activeTokens(ctx);
	if (tokens.length === 0) {
		return "idle";
	}
	if (tokens.length > live.maxTokens) {
		return "overflow";
	}
	const body = JSON.stringify(tokens);
	return body.length > live.maxBytes
		? "overflow"
		: { tokens, body, path: frame.coherence.livePath };
}

/** A single scoped listener per mounted client. Coalesce synchronous atom
 * changes, close the old transport before replacement, and compare against
 * the current watch set before accepting even a late synchronous reply. */
export function createLiveInvalidation(getCtxFn: () => ClientCtx): () => void {
	let state: LiveState = { kind: "idle" };
	let scheduled = false;
	function synchronize(): void {
		const ctx = getCtxFn();
		if (
			(state.kind === "refused" || state.kind === "reauthorizing") &&
			state.generation === ctx.generation
		) {
			return;
		}
		const next = readSubscription(ctx);
		if (state.kind === "listening") {
			if (
				typeof next === "object" &&
				next.path === state.subscription.path &&
				next.body === state.subscription.body
			) {
				return;
			}
			const previous = state;
			state = previous.retry ?? { kind: "idle" };
			closeScope(previous.scope);
		}
		const retry =
			state.kind === "awaiting-proofs" &&
			state.generation === ctx.generation
				? state
				: undefined;
		if (
			retry !== undefined &&
			(next === "idle" ||
				(typeof next === "object" && next.body === retry.deniedBody))
		) {
			return;
		}
		if (typeof next === "string") {
			if (next === "overflow" && state.kind !== "overflow") {
				reportFailure(
					ctx,
					"live-invalidation",
					new Error(
						"The active data exceeds the live subscription limit.",
					),
				);
			}
			state = { kind: next };
			return;
		}
		// A host may supply a pre-parsed page outside the wire reader.
		if (!checkLivePath(next.path)) {
			state = { kind: "refused", generation: ctx.generation };
			reportFailure(
				ctx,
				"live-invalidation",
				new Error("Invalid live subscription path."),
			);
			return;
		}
		const scope = Scope.forkUnsafe(ctx.scope, "sequential");
		const listening: Extract<LiveState, { kind: "listening" }> = {
			kind: "listening",
			subscription: next,
			scope,
			retry,
		};
		state = listening;
		ctx.runtime.forkInScope(
			scope,
			Effect.gen(function* () {
				let retryMillis = INITIAL_RETRY_MILLIS;
				while (true) {
					const delivery = yield* subscribe(ctx, next, () => {
						// A new denial after acceptance starts a separate authorization attempt.
						listening.retry = undefined;
					});
					if (delivery.kind !== "retry") {
						return delivery;
					}
					yield* Effect.sleep(Duration.millis(retryMillis));
					retryMillis = Math.min(MAX_RETRY_MILLIS, retryMillis * 2);
				}
			}),
			{
				onExit: (exit) => {
					if (state !== listening) {
						return;
					}
					state = listening.retry ?? { kind: "idle" };
					closeScope(scope);
					const current = readSubscription(ctx);
					if (
						typeof current === "string" ||
						current.path !== next.path ||
						current.body !== next.body
					) {
						ctx.syncLiveInvalidation();
						return;
					}
					if (
						Exit.isFailure(exit) ||
						exit.value.kind === "refused" ||
						exit.value.kind === "reauthorize"
					) {
						const canRetry =
							Exit.isSuccess(exit) &&
							exit.value.kind === "reauthorize" &&
							listening.retry === undefined;
						const admission = {
							kind: canRetry ? "reauthorizing" : "refused",
							generation: ctx.generation,
						} as const;
						state = admission;
						const reason = Exit.isFailure(exit)
							? Cause.squash(exit.cause)
							: new Error(
									"The server refused the live invalidation subscription.",
								);
						// A retired server key and an identity mismatch both deny
						// admission. Retry once with newly authorized proofs only.
						registerWriteRevalidation(ctx, {
							skipWorkIndicator: true,
							waiter: (result) => {
								if (
									state !== admission ||
									ctx.generation !== admission.generation
								) {
									return;
								}
								const fresh = readSubscription(ctx);
								if (
									canRetry &&
									(Exit.isFailure(result) ||
										result.value.kind === "cancelled" ||
										typeof fresh === "string" ||
										fresh.body !== next.body)
								) {
									// Redirects can leave the tab without a subscription until
									// another navigation returns to a tracked page.
									state = {
										kind: "awaiting-proofs",
										generation: ctx.generation,
										deniedBody: next.body,
									};
									ctx.syncLiveInvalidation();
									return;
								}
								state = {
									kind: "refused",
									generation: ctx.generation,
								};
								reportFailure(ctx, "live-invalidation", reason);
							},
						});
						return;
					}
					registerWriteRevalidation(ctx, {
						skipWorkIndicator: true,
						waiter: undefined,
						...(exit.value.kind === "invalidate"
							? {
									invalidation: {
										source: "live",
										unaffected: exit.value.unaffected,
									} as const,
								}
							: {}),
					});
				},
			},
		);
	}
	return () => {
		if (
			!scheduled &&
			(state.kind !== "idle" ||
				getCtxFn().coreState.frame?.coherence?.livePath !== undefined)
		) {
			scheduled = true;
			queueMicrotask(() => {
				scheduled = false;
				synchronize();
			});
		}
	};
}
