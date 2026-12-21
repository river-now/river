import * as Cause from "effect/Cause";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import {
	FETCH_CACHE_NO_STORE,
	readSseChunk,
	SSE_MEDIA_TYPE,
} from "primitives-ts/__internal";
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
import { matchesLiveWatch } from "./live-decisions.ts";
import { registerWriteRevalidation } from "./revalidation.ts";
import { closeScope } from "./runtime.ts";
import { installClientEvent } from "./transitions.ts";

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
	owner: symbol,
): Effect.Effect<Delivery> {
	return Effect.scoped(
		Effect.gen(function* () {
			const metadata = getBootMetadata(ctx);
			const { requestHeaders, responseHeaders, fetch } = HTTP_PROTOCOL;
			const prepared = Result.try(() => {
				return new Request(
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
							[requestHeaders.clientBuildId]:
								metadata.clientBuildId,
							[requestHeaders.protocolVersion]:
								metadata.protocolVersion,
							[requestHeaders.apiVersion]: metadata.liveVersion,
							[requestHeaders.clientAcceptsRedirect]:
								HTTP_PROTOCOL.headerFlagValue,
						},
						body: subscription.body,
					},
				);
			});
			if (Result.isFailure(prepared)) {
				// A host can fail to supply its current location before any
				// request exists. Retrying never needs to replace valid proofs.
				reportFailure(ctx, "live-invalidation", prepared.failure);
				return { kind: "retry" } as const;
			}
			const sent = yield* sendPreparedRequest(ctx, {
				request: prepared.success,
				onBeforeFetchFn: () => {
					const active = ctx.decisions.live;
					return (
						active.kind === "listening" &&
						active.owner === owner &&
						matchesLiveWatch(active.watch, readSubscription(ctx))
					);
				},
				requestKind: "live-invalidation",
				callId: undefined,
				redirect: fetch.redirect.error,
			});
			if (sent.kind === "failed" || sent.response.status >= 500) {
				return { kind: "retry" } as const;
			}
			const { response } = sent;
			const { headers, body } = response;
			if (
				response.status === 401 ||
				response.status === 403 ||
				response.status === 404
			) {
				return { kind: "reauthorize" } as const;
			}
			if (
				response.status !== 200 ||
				response.redirected ||
				headers.get(responseHeaders.protocolVersion) !==
					metadata.protocolVersion ||
				headers.get(responseHeaders.apiVersion) !==
					metadata.liveVersion ||
				[
					responseHeaders.apiVersionRejected,
					responseHeaders.buildSkew,
					responseHeaders.contractVersion,
					responseHeaders.runtimeVersion,
					responseHeaders.apiRedirectVersion,
					responseHeaders.noOutput,
					responseHeaders.coherenceToken,
					responseHeaders.invalidated,
				].some((field) => headers.has(field))
			) {
				return { kind: "refused" } as const;
			}
			const redirect = readClientRedirect(headers);
			if (redirect.kind === "redirect") {
				return { kind: "reauthorize" } as const;
			}
			if (
				redirect.kind === "invalid" ||
				headers.has(responseHeaders.clientRedirectStatus) ||
				body === null ||
				responseMediaType(headers) !== SSE_MEDIA_TYPE ||
				headers.get(responseHeaders.clientBuildId) !==
					metadata.clientBuildId
			) {
				return { kind: "refused" } as const;
			}
			// A new denial after acceptance starts a separate authorization attempt.
			installClientEvent(ctx, {
				kind: "live",
				event: {
					kind: "accepted",
					owner,
					current: readSubscription(ctx),
				},
			});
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
					readSseChunk(reader, (cause) => cause),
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

function readSubscription(
	ctx: ClientCtx,
): Subscription | "idle" | "overflow" | "invalid" {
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
	if (!checkLivePath(frame.coherence.livePath)) {
		return "invalid";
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
	let scheduled = false;
	function synchronize(): void {
		const ctx = getCtxFn();
		const next = readSubscription(ctx);
		// A watch change first detaches the old listener. Its abort handlers
		// can change the proofs again before the replacement is chosen.
		const generation = ctx.generation;
		const previous = ctx.decisions.live;
		const scope =
			previous.kind === "listening"
				? previous.scope
				: Scope.forkUnsafe(generation.scope, "sequential");
		const owner = Symbol();
		const decision = installClientEvent(ctx, {
			kind: "live",
			event: { kind: "sync", scope, owner, current: next },
		});
		const current = ctx.decisions.live;
		if (current.kind !== "listening" || current.scope !== scope) {
			closeScope(scope);
		}
		if (decision === "resync") {
			ctx.syncLiveInvalidation();
			return;
		}
		if (decision === "overflow" || decision === "invalid") {
			reportFailure(
				ctx,
				"live-invalidation",
				new Error(
					decision === "overflow"
						? "The active data exceeds the live subscription limit."
						: "Invalid live subscription path.",
				),
			);
			return;
		}
		if (decision !== "listen" || typeof next === "string") {
			return;
		}
		const listen = Effect.gen(function* () {
			let retryMillis = INITIAL_RETRY_MILLIS;
			while (true) {
				const delivery = yield* subscribe(ctx, next, owner);
				if (delivery.kind !== "retry") {
					return delivery;
				}
				yield* Effect.sleep(Duration.millis(retryMillis));
				retryMillis = Math.min(MAX_RETRY_MILLIS, retryMillis * 2);
			}
		});
		function onExit(exit: Exit.Exit<Delivery>): void {
			const delivery = Exit.isFailure(exit)
				? "failed"
				: exit.value.kind === "refused"
					? "refused"
					: exit.value.kind === "reauthorize"
						? "reauthorize"
						: "refresh";
			const action = installClientEvent(ctx, {
				kind: "live",
				event: {
					kind: "reply",
					owner,
					current: readSubscription(ctx),
					delivery,
				},
			});
			if (action === "ignore") {
				return;
			}
			closeScope(scope);
			if (
				ctx.generation !== generation ||
				ctx.decisions.lifecycle !== "ready"
			) {
				return;
			}
			if (action === "resync") {
				ctx.syncLiveInvalidation();
			}
			if (action === "report" && Exit.isFailure(exit)) {
				reportFailure(
					ctx,
					"live-invalidation",
					Cause.squash(exit.cause),
				);
				return;
			}
			if (action === "reauthorize") {
				const reason = new Error(
					"The server refused the live invalidation subscription.",
				);
				// A retired server key and an identity mismatch both deny
				// admission. Retry once with newly authorized proofs only.
				registerWriteRevalidation(ctx, {
					skipWorkIndicator: true,
					waiter: (result) => {
						const resultAction = installClientEvent(ctx, {
							kind: "live",
							event: {
								kind: "reauthorized",
								owner,
								current: readSubscription(ctx),
								cancelled:
									Exit.isFailure(result) ||
									result.value.kind === "cancelled",
							},
						});
						if (resultAction === "resync") {
							ctx.syncLiveInvalidation();
						}
						if (resultAction === "report") {
							reportFailure(ctx, "live-invalidation", reason);
						}
					},
				});
				return;
			}
			if (action !== "refresh" || Exit.isFailure(exit)) {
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
		}
		const started = Result.try(() =>
			ctx.runtime.forkInScope(scope, listen, { onExit }),
		);
		if (Result.isFailure(started)) {
			onExit(Exit.die(started.failure));
		}
	}
	return () => {
		if (
			!scheduled &&
			(getCtxFn().decisions.live.kind !== "idle" ||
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
