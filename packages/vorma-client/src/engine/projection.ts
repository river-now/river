import * as Cause from "effect/Cause";
import * as Clock from "effect/Clock";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import * as Schedule from "effect/Schedule";
import * as Stream from "effect/Stream";
import { HTTP_METHOD_GET } from "primitives-ts/__internal";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import { checkPlainObject } from "../protocol/search.ts";
import type {
	ApiEndpointEvent,
	ApiEndpointStreamError,
	ApiEndpointStreamOptions,
	StreamEndpointOperation,
	StreamSubscription,
} from "./endpoint-stream.ts";
import { EndpointStreamInterruptedError } from "./endpoint-stream.ts";
import {
	captureEndpointCall,
	endpointPreparationError,
} from "./endpoint-transport.ts";
import { InvalidEndpointInputError } from "./errors.ts";
import type {
	ApiContract,
	ApiEndpointDeclaredErrorOf,
	ApiEndpointOutputOf,
	ApiEndpointSelector,
	CheckedStreamApiEndpointCall,
	RawApiEndpointCall,
} from "./generated-types.ts";

const frames = HTTP_PROTOCOL.eventStream.projection;

/** Authorized public state and the last event it incorporates. */
type Snapshot<Projection> = {
	/** Data exposed by this authorization scope. */
	readonly projection: Projection;
	/** Opaque resume position for this value alone. */
	readonly cursor: string;
};

/** Only a ready state holds data. Replace the displayed state on every
 * emission, including reconnects, permission failures, and resynchronization. */
export type ProjectionState<Projection, DeclaredError> =
	/** Awaiting a newly authorized projection. Clear any previous controls. */
	| { readonly kind: "connecting" }
	/** Authorized to display this snapshot. */
	| {
			readonly kind: "ready";
			/** The last fully applied value. */
			readonly snapshot: Snapshot<Projection>;
	  }
	/** The subscription has stopped without a confirmed final value. */
	| {
			readonly kind: "failed";
			/** Permission, transport, update, or protocol failure. */
			readonly error:
				| ApiEndpointStreamError<DeclaredError>
				| IncompleteProjectionError;
	  };

/** The endpoint reported success without authorizing a projection or after
 * clearing it without supplying the replacement. */
type IncompleteProjectionError = {
	/** Discriminates a missing projection from an interrupted response. */
	readonly _tag: "IncompleteProjectionError";
};

type ProjectionOf<Frame> = unknown extends Frame
	? unknown
	: Frame extends {
				readonly kind: typeof frames.snapshot;
				readonly projection: infer Projection;
		  }
		? Projection
		: never;

type UpdateOf<Frame> = unknown extends Frame
	? unknown
	: Frame extends {
				readonly kind: typeof frames.update;
				readonly update: infer Update;
		  }
		? Update
		: never;

/** A projection subscription and its pure application reducer. */
type Options<Projection, Update> = {
	/** A coherent loader or query result. Hidden until reauthorized by the stream. */
	readonly initial?: Snapshot<Projection>;
	/** Apply a contiguous update without mutating the previous value. */
	readonly applyUpdateFn: (input: {
		/** Most recently applied authorized value. */
		readonly projection: Projection;
		/** Increment at the next sequence in the same authorization scope. */
		readonly update: Update;
	}) => Projection;
	/** Encoded bytes per frame. Defaults to 1 MiB. */
	readonly maxFrameSize?: number;
};

/** Only a query with a safe HTTP method may reconnect. */
export type ProjectionSelector = ApiEndpointSelector & {
	readonly method: typeof HTTP_METHOD_GET;
	readonly kind: "query";
};

// Check each selected endpoint before combining its output with the others.
// A union can appear in the call itself or in a single call's pattern.
type NonProjectionPatterns<
	App extends ApiContract,
	Pattern extends string,
> = Pattern extends string
	? [
			ProjectionOf<
				ApiEndpointOutputOf<
					App,
					{ method: typeof HTTP_METHOD_GET; pattern: Pattern }
				>
			>,
		] extends [never]
		? Pattern
		: never
	: never;

/** The endpoint's projection and update types determine its reducer. */
export type ProjectionArguments<
	App extends ApiContract,
	Call extends ProjectionSelector,
> = [
	call: CheckedStreamApiEndpointCall<App, Call> &
		([NonProjectionPatterns<App, Call["pattern"]>] extends [never]
			? unknown
			: never),
	options: Options<
		ProjectionOf<ApiEndpointOutputOf<App, Call>>,
		UpdateOf<ApiEndpointOutputOf<App, Call>>
	>,
];

/** Follow a GET query projection. Each consumption owns its own cursor
 * and encoded query. Reconnection runs request preparation again.
 * Consecutive network failures reconnect at 250, 500, and 1000 milliseconds.
 * The budget resets on contiguous progress or one minute of authorized use.
 * Access denials and invalid events end the stream with a failed state.
 * Interrupt consumption when leaving the view. Ending a mounted client's
 * session also interrupts the watch, including any reconnect delay. */
export type WatchProjection<App extends ApiContract, Service = never> = <
	const Call extends ProjectionSelector,
>(
	...args: ProjectionArguments<App, Call>
) => Stream.Stream<
	ProjectionState<
		ProjectionOf<ApiEndpointOutputOf<App, Call>>,
		ApiEndpointDeclaredErrorOf<App, Call>
	>,
	never,
	Service
>;

const connecting = { kind: "connecting" } as const;
const delaysMillis = [250, 500, 1000] as const;
const stableConnectionNanos = 60_000_000_000n;

function parseCursor(cursor: string) {
	if (typeof cursor !== "string") {
		return undefined;
	}
	const match = frames.cursorPattern.exec(cursor);
	if (
		!match ||
		BigInt(match[1]!) >= 1n << 128n ||
		BigInt(match[2]!) >= 1n << 63n
	) {
		return undefined;
	}
	return { scope: match[1]!, sequence: BigInt(match[2]!) };
}

type Connection =
	| { readonly kind: "opening" }
	| { readonly kind: "authorized"; readonly sinceNanos: bigint }
	| { readonly kind: "reconnecting"; readonly delayMillis: number };

type AppliedFrame =
	| { readonly kind: typeof frames.reset }
	| {
			readonly kind:
				| typeof frames.update
				| typeof frames.snapshot
				| typeof frames.current;
			readonly snapshot: Snapshot<unknown>;
	  };

function applyFrame(input: {
	readonly event: ApiEndpointEvent<unknown>;
	readonly applied: Snapshot<unknown> | undefined;
	readonly applyUpdateFn: Options<unknown, unknown>["applyUpdateFn"];
}): Result.Result<AppliedFrame, unknown> {
	const {
		applied,
		event: { data, explicitId: cursor },
	} = input;
	if (!checkPlainObject(data) || cursor === undefined) {
		return Result.fail("Invalid projection frame.");
	}
	const kind = data[frames.kind];
	if (kind === frames.reset && cursor === "") {
		return Result.succeed({ kind });
	}
	const position = parseCursor(cursor);
	if (!position) {
		return Result.fail("Invalid projection cursor.");
	}
	if (
		!applied &&
		kind === frames.snapshot &&
		Object.hasOwn(data, frames.value)
	) {
		return Result.succeed({
			kind,
			snapshot: { projection: data[frames.value], cursor },
		});
	}
	if (applied && kind === frames.current && cursor === applied.cursor) {
		return Result.succeed({ kind, snapshot: applied });
	}
	if (
		!applied ||
		kind !== frames.update ||
		data[frames.after] !== applied.cursor ||
		!Object.hasOwn(data, frames.update)
	) {
		return Result.fail(
			"Projection frame does not follow the applied snapshot.",
		);
	}
	const previous = parseCursor(applied.cursor);
	if (
		!previous ||
		previous.scope !== position.scope ||
		previous.sequence + 1n !== position.sequence
	) {
		return Result.fail("Non-contiguous projection update.");
	}
	const reduced = Result.try(() => {
		return input.applyUpdateFn({
			projection: applied.projection,
			update: data[frames.update],
		});
	});
	if (Result.isFailure(reduced)) {
		return Result.fail(reduced.failure);
	}
	if (reduced.success === undefined) {
		return Result.fail(
			"A projection update must return the next projection.",
		);
	}
	return Result.succeed({
		kind,
		snapshot: { projection: reduced.success, cursor },
	});
}

function canReconnect(error: ApiEndpointStreamError<unknown>) {
	return (
		error._tag === "EndpointStreamInterruptedError" &&
		(error.reason === "connect" ||
			error.reason === "read" ||
			error.reason === "truncated")
	);
}

/** The generated endpoint contract specializes the wire values at the boundary. */
export function createStreamOperations<App extends ApiContract>(
	streamEndpointFn: (
		subscription: StreamSubscription,
		options?: ApiEndpointStreamOptions,
	) => Stream.Stream<
		ApiEndpointEvent<unknown>,
		ApiEndpointStreamError<unknown>
	>,
	subscribeFn: <A, E>(
		openFn: () => Stream.Stream<A, E>,
	) => Stream.Stream<A, E>,
) {
	function streamApiEndpoint(
		call: RawApiEndpointCall,
		options?: ApiEndpointStreamOptions,
	) {
		return subscribeFn(() => {
			const captured = Result.try(() => {
				const { lastEventId, maxFrameSize } = options ?? {};
				return {
					call: captureEndpointCall(call),
					options:
						options === undefined
							? undefined
							: {
									...(lastEventId === undefined
										? {}
										: { lastEventId }),
									...(maxFrameSize === undefined
										? {}
										: { maxFrameSize }),
								},
				};
			});
			if (Result.isFailure(captured)) {
				return Stream.fail(endpointPreparationError(captured.failure));
			}
			return streamEndpointFn(
				{ call: captured.success.call, delivery: "single" },
				captured.success.options,
			);
		});
	}

	function watchProjection(
		call: RawApiEndpointCall,
		options: Options<unknown, unknown>,
	) {
		type State = ProjectionState<unknown, unknown>;
		// Keep one subscription across attempts, including time spent
		// waiting to reconnect before the next connection exists.
		return subscribeFn((): Stream.Stream<State> => {
			const captured = Result.try(() => {
				const { initial, applyUpdateFn, maxFrameSize } = options;
				return {
					query: captureEndpointCall(call),
					applyUpdateFn,
					maxFrameSize,
					initial:
						initial === undefined
							? undefined
							: {
									cursor: initial.cursor,
									projection: initial.projection,
								},
				};
			});
			if (Result.isFailure(captured)) {
				return Stream.succeed({
					kind: "failed",
					error: endpointPreparationError(captured.failure),
				});
			}
			const { query, initial, applyUpdateFn, maxFrameSize } =
				captured.success;
			if (query.kind !== "query" || query.method !== HTTP_METHOD_GET) {
				return Stream.succeed({
					kind: "failed",
					error: new InvalidEndpointInputError({
						msg: "Projections require a GET query.",
					}),
				});
			}
			let applied = initial;
			let cursorOwner: "source" | "destination" = "source";
			const source: StreamSubscription = {
				call: query,
				delivery: "projection",
				onRedirectFn: () => {
					// The new endpoint must authorize a fresh snapshot. Its cursor
					// cannot resume the source when a reconnect starts there.
					applied = undefined;
					cursorOwner = "destination";
				},
			};
			if (
				applied !== undefined &&
				(applied.projection === undefined ||
					!parseCursor(applied.cursor))
			) {
				return Stream.succeed({
					kind: "failed",
					error: new InvalidEndpointInputError({
						msg: "Invalid initial projection or cursor.",
					}),
				});
			}
			let connection: Connection = { kind: "opening" };
			let failures = 0;
			function receive(event: ApiEndpointEvent<unknown>) {
				const frame = applyFrame({
					event,
					applied,
					applyUpdateFn,
				});
				if (Result.isFailure(frame)) {
					return Effect.fail(
						new EndpointStreamInterruptedError({
							callId: event.callId,
							lastEventId: applied?.cursor ?? "",
							reason: "invalid-event",
							cause: frame.failure,
						}),
					);
				}
				if (frame.success.kind === frames.reset) {
					applied = undefined;
					connection = { kind: "opening" };
					return Effect.succeed<State>(connecting);
				}
				if (frame.success.kind === frames.update) {
					failures = 0;
				}
				applied = frame.success.snapshot;
				const ready: State = {
					kind: "ready",
					snapshot: { ...applied },
				};
				if (connection.kind === "authorized") {
					return Effect.succeed<State>(ready);
				}
				return Effect.map(
					Clock.monotonicTimeNanos,
					(sinceNanos): State => {
						connection = { kind: "authorized", sinceNanos };
						return ready;
					},
				);
			}
			function onFailure(error: ApiEndpointStreamError<unknown>) {
				return Stream.unwrap(
					Effect.map(
						Clock.monotonicTimeNanos,
						(nowNanos): Stream.Stream<State> => {
							if (
								connection.kind === "authorized" &&
								nowNanos - connection.sinceNanos >=
									stableConnectionNanos
							) {
								failures = 0;
							}
							const delayMillis = delaysMillis[failures];
							if (
								delayMillis !== undefined &&
								canReconnect(error)
							) {
								failures++;
								connection = {
									kind: "reconnecting",
									delayMillis,
								};
								return Stream.succeed(connecting);
							}
							applied = undefined;
							return Stream.succeed({ kind: "failed", error });
						},
					),
				);
			}
			const subscription = Stream.suspend(() => {
				connection = { kind: "opening" };
				if (cursorOwner === "destination") {
					applied = undefined;
					cursorOwner = "source";
				}
				return streamEndpointFn(source, {
					...(applied ? { lastEventId: applied.cursor } : {}),
					...(maxFrameSize === undefined ? {} : { maxFrameSize }),
				});
			}).pipe(
				Stream.mapEffect(receive),
				Stream.concat(
					Stream.suspend((): Stream.Stream<State> => {
						if (connection.kind === "authorized") {
							return Stream.empty;
						}
						applied = undefined;
						return Stream.succeed({
							kind: "failed",
							error: { _tag: "IncompleteProjectionError" },
						});
					}),
				),
				Stream.catch(onFailure),
				Stream.repeat(
					Schedule.fromStep(
						Effect.succeed(() => {
							return connection.kind === "reconnecting"
								? Effect.succeed<[void, Duration.Duration]>([
										undefined,
										Duration.millis(connection.delayMillis),
									])
								: Cause.done(undefined);
						}),
					),
				),
			);
			return Stream.concat(Stream.succeed(connecting), subscription);
		});
	}
	return { streamApiEndpoint, watchProjection } as {
		readonly streamApiEndpoint: StreamEndpointOperation<App>;
		readonly watchProjection: WatchProjection<App>;
	};
}
