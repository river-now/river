import * as Exit from "effect/Exit";
import type { ConfirmedInvalidation } from "./coherence.ts";
import type {
	ActiveQueryHandle,
	CachedQueryAnswer,
	RetiredQuery,
} from "./ctx.ts";
import type { RawApiEndpointCall } from "./generated-types.ts";
import type { NavigationIntent } from "./navigation-intent.ts";
import type { ApiEndpointCallId } from "./types.ts";

type QueryIdentity = {
	readonly kind: "request";
	readonly requestKey: string;
	readonly policy: RawApiEndpointCall["cachePolicy"];
	readonly supersedeKey: string | undefined;
	readonly skipWorkIndicator: boolean;
	readonly fields:
		| ReadonlyArray<readonly [string, FormDataEntryValue]>
		| undefined;
};

type InvalidQuery = {
	readonly kind: "invalid";
	readonly reason: string;
	readonly pattern: string;
	readonly method: string;
};

export type CapturedQueryIdentity = QueryIdentity | InvalidQuery;
function matchesQueryIdentity(
	left: CapturedQueryIdentity,
	right: CapturedQueryIdentity,
): boolean {
	if (left.kind === "invalid" || right.kind === "invalid") {
		return (
			left.kind === "invalid" &&
			right.kind === "invalid" &&
			left.reason === right.reason &&
			left.method === right.method &&
			left.pattern === right.pattern
		);
	}
	if (
		left.requestKey !== right.requestKey ||
		left.policy !== right.policy ||
		left.supersedeKey !== right.supersedeKey ||
		left.skipWorkIndicator !== right.skipWorkIndicator
	) {
		return false;
	}
	// Preserve order and duplicate fields. Files compare by identity only.
	const fields = right.fields;
	return (
		left.fields === fields ||
		(fields !== undefined &&
			left.fields?.length === fields.length &&
			left.fields.every(
				([name, value], index) =>
					name === fields[index]![0] && value === fields[index]![1],
			))
	);
}

type Read = {
	readonly handle: ActiveQueryHandle;
	readonly pattern: string;
	readonly identity?: CapturedQueryIdentity | undefined;
	readonly delivery: "preparing" | "pending" | "published" | "retired";
	readonly proof:
		| { readonly kind: "current"; readonly token: string | undefined }
		| { readonly kind: "retired" };
	readonly retirement?: number;
};
export type QueryInputOwner = {
	readonly retire: (sequence: number) => RetiredQuery;
};
type Input = { readonly pattern: string; readonly handle: QueryInputOwner } & (
	| { readonly kind: "preparing" }
	| { readonly kind: "retired"; readonly sequence: number }
);
type Request = {
	readonly owner: number;
	readonly pattern: string;
};
// A restricted request can still answer its existing subscribers. Only the
// request in the sharing map can accept new subscribers or cache its answer.
type QueryRequest = Request & {
	readonly cancel: (() => void) | undefined;
	readonly key: string;
	readonly callId: ApiEndpointCallId | undefined;
	readonly includeWork: boolean;
	readonly subscribers: ReadonlyMap<number, boolean>;
};
type Answer = Request &
	CachedQueryAnswer & {
		readonly token: string | undefined;
		readonly settledAtMillis: number;
	};

export type QueryDecisions = {
	readonly sequence: number;
	readonly inputs: ReadonlyMap<number, Input>;
	readonly reads: ReadonlyMap<number, Read>;
	readonly shared: ReadonlyMap<string, number>;
	readonly requests: ReadonlyMap<number, QueryRequest>;
	readonly answers: ReadonlyMap<string, Answer>;
};
export const INITIAL_QUERY_DECISIONS: QueryDecisions = {
	sequence: 0,
	inputs: new Map(),
	reads: new Map(),
	shared: new Map(),
	requests: new Map(),
	answers: new Map(),
};
const ANSWER_CAPACITY = 64;

/** Each copy keeps its own equivalent read, including any pending refresh.
 * An application getter can produce different inputs for different copies. */
export function canKeepQueryInput(
	state: QueryDecisions,
	comparison: {
		readonly subscriber: number;
		readonly input: number;
		readonly identity: CapturedQueryIdentity | undefined;
	},
): boolean {
	const read = state.reads.get(comparison.subscriber);
	return (
		state.inputs.get(comparison.input)?.kind === "preparing" &&
		read?.identity !== undefined &&
		comparison.identity !== undefined &&
		matchesQueryIdentity(read.identity, comparison.identity)
	);
}

export type QueryTransport = {
	readonly kind: "private" | "shared";
	readonly owner: number;
	readonly redirectIntent:
		| Exclude<NavigationIntent, { kind: "deferred" }>
		| "blocked";
};

/** A shared request can outlive its first subscriber. A redirect can also
 * prevent new subscribers while existing subscribers still need the reply. */
export function canDispatchQuery(
	state: QueryDecisions,
	transport: QueryTransport,
): boolean {
	if (transport.kind === "private") {
		return state.reads.get(transport.owner)?.delivery === "pending";
	}
	const request = state.requests.get(transport.owner);
	if (request !== undefined) {
		for (const subscriber of request.subscribers.keys()) {
			if (state.reads.get(subscriber)?.delivery === "pending") {
				return true;
			}
		}
	}
	return false;
}

/** The application clock can reenter the client. Check cache authority again
 * when the timestamp arrives, even if it was needed when requested. */
export function canRetainQueryAnswer(
	state: QueryDecisions,
	owner: number,
): boolean {
	const request = state.requests.get(owner);
	return (
		request !== undefined &&
		state.shared.get(request.key) === owner &&
		Array.from(request.subscribers.values()).some(Boolean)
	);
}

export type QuerySelection =
	| ReadonlySet<string>
	| "pending"
	| ConfirmedInvalidation;
export type QueryEvent =
	| {
			readonly kind: "compare";
			readonly pattern: string;
			readonly handle: QueryInputOwner;
	  }
	| { readonly kind: "release-input"; readonly owner: number }
	| { readonly kind: "skip-refresh"; readonly owner: number }
	| {
			readonly kind: "mount";
			readonly handle: ActiveQueryHandle;
			readonly pattern: string;
			readonly input?: number | undefined;
	  }
	| {
			readonly kind: "prepared";
			readonly owner: number;
			readonly identity?: CapturedQueryIdentity | undefined;
			readonly key: string | undefined;
			readonly nowMillis: number;
			readonly staleTimeMillis: number;
			readonly refresh: boolean;
			readonly includeWork: boolean;
	  }
	| {
			readonly kind: "unmount" | "publish" | "preparation-failed";
			readonly owner: number;
	  }
	| {
			readonly kind: "proof";
			readonly owner: number;
			readonly token: string | undefined;
	  }
	| {
			readonly kind: "started";
			readonly owner: number;
			readonly callId: ApiEndpointCallId;
	  }
	| {
			readonly kind: "bind";
			readonly owner: number;
			readonly cancel: () => void;
	  }
	| { readonly kind: "restrict"; readonly owner: number }
	| {
			readonly kind: "detach";
			readonly owner: number;
			readonly subscriber: number;
	  }
	| {
			readonly kind: "finish";
			readonly owner: number;
			readonly exit: CachedQueryAnswer["exit"];
			readonly token: string | undefined;
			readonly nowMillis: number | undefined;
	  }
	| {
			readonly kind: "invalidate" | "evict";
			readonly selection: QuerySelection | undefined;
	  };

type Retirement = {
	readonly kind: "retire";
	readonly sequence: number;
	readonly scope: "all" | "selected";
	readonly revalidate: boolean;
	readonly inputs: ReadonlyArray<number>;
	readonly reads: ReadonlyArray<number>;
	readonly requests: ReadonlyArray<number>;
};
export type QueryDecision =
	| Retirement
	| { readonly kind: "compare"; readonly owner: number }
	| {
			readonly kind: "mount";
			readonly owner: number;
			readonly preparation: "encode" | "captured";
	  }
	| {
			readonly kind: "mount";
			readonly owner: number;
			readonly preparation: "retired";
			readonly sequence: number;
	  }
	| { readonly kind: "cached"; readonly answer: CachedQueryAnswer }
	| { readonly kind: "private" }
	| {
			readonly kind: "join";
			readonly owner: number;
			readonly show: ApiEndpointCallId | undefined;
	  }
	| { readonly kind: "started"; readonly includeWork: boolean }
	| { readonly kind: "start" | "bound"; readonly owner: number }
	| {
			readonly kind: "cancel";
			readonly owner: number;
			readonly cancel: (() => void) | undefined;
	  }
	| { readonly kind: "restrict" }
	| {
			readonly kind: "deliver";
			readonly subscribers: ReadonlyArray<number>;
			readonly allowReuse: boolean;
			readonly retain: boolean;
	  }
	| { readonly kind: "publish" | "ignored" };

type Result = {
	readonly state: QueryDecisions;
	readonly decision: QueryDecision;
};

function retire(
	state: QueryDecisions,
	event: Extract<QueryEvent, { kind: "invalidate" | "evict" }>,
): Result {
	const { selection } = event;
	const confirmation =
		selection !== "pending" &&
		selection !== undefined &&
		"unaffected" in selection
			? selection
			: undefined;
	const endpoints =
		selection !== "pending" && selection !== undefined && "has" in selection
			? selection
			: undefined;
	const sequence = state.sequence + 1;
	const inputs = new Map(state.inputs);
	const affectedInputs: Array<number> = [];
	for (const [owner, input] of inputs) {
		if (
			event.kind === "invalidate" &&
			(endpoints === undefined || endpoints.has(input.pattern))
		) {
			inputs.set(owner, {
				kind: "retired",
				pattern: input.pattern,
				handle: input.handle,
				sequence,
			});
			affectedInputs.push(owner);
		}
	}
	const reads = new Map(state.reads);
	const affected: Array<number> = [];
	const retained = new Set<string>();
	for (const [owner, read] of reads) {
		if (endpoints !== undefined && !endpoints.has(read.pattern)) {
			continue;
		}
		const token =
			read.proof.kind === "current" ? read.proof.token : undefined;
		const pending =
			read.delivery === "preparing" || read.delivery === "pending";
		if (confirmation !== undefined) {
			if (token !== undefined && confirmation.unaffected.has(token)) {
				retained.add(token);
				continue;
			}
			if (
				token === undefined &&
				confirmation.source === "live" &&
				!pending
			) {
				continue;
			}
		}
		if (event.kind === "evict" || (selection === "pending" && !pending)) {
			reads.set(owner, {
				...read,
				identity: undefined,
				proof: { kind: "retired" },
			});
		} else {
			affected.push(owner);
			reads.set(owner, {
				...read,
				// An equivalent input must still wait for this refresh. Dropping
				// the proof and cached answer prevents reuse of the old response.
				proof: { kind: "retired" },
				retirement: sequence,
				delivery: pending ? "retired" : read.delivery,
			});
		}
	}
	const answers = new Map(state.answers);

	for (const [key, answer] of answers) {
		if (
			(endpoints === undefined || endpoints.has(answer.pattern)) &&
			(answer.token === undefined || !retained.has(answer.token))
		) {
			answers.delete(key);
		}
	}
	const shared = new Map(state.shared);
	const requests: Array<number> = [];
	for (const [key, owner] of shared) {
		const request = state.requests.get(owner)!;
		if (endpoints === undefined || endpoints.has(request.pattern)) {
			shared.delete(key);
			requests.push(request.owner);
		}
	}
	return {
		state: { ...state, sequence, inputs, reads, shared, answers },
		decision: {
			kind: "retire",
			sequence,
			scope: selection === undefined ? "all" : "selected",
			revalidate: confirmation === undefined && endpoints?.size !== 0,
			inputs: affectedInputs,
			reads: affected,
			requests,
		},
	};
}

/** Display, proof, sharing and cache membership can end independently. */
export function decideQueryEvent(
	state: QueryDecisions,
	event: QueryEvent,
): Result {
	const ignored = { state, decision: { kind: "ignored" } } as const;
	switch (event.kind) {
		case "invalidate":
		case "evict":
			return retire(state, event);
		case "compare": {
			const owner = state.sequence + 1;
			const inputs = new Map(state.inputs).set(owner, {
				kind: "preparing",
				pattern: event.pattern,
				handle: event.handle,
			} as const);
			return {
				state: { ...state, sequence: owner, inputs },
				decision: { kind: "compare", owner },
			};
		}
		case "release-input": {
			const inputs = new Map(state.inputs);
			if (!inputs.delete(event.owner)) {
				return ignored;
			}
			return { state: { ...state, inputs }, decision: ignored.decision };
		}
		case "mount": {
			const owner = state.sequence + 1;
			const reads = new Map(state.reads);
			const input =
				event.input === undefined
					? undefined
					: state.inputs.get(event.input);
			if (event.input !== undefined && input?.pattern !== event.pattern) {
				return ignored;
			}
			// Atom can retire an input while it is finalizing previous
			// subscribers, before any of their replacement reads have mounted.
			reads.set(
				owner,
				input?.kind === "retired"
					? {
							pattern: event.pattern,
							handle: event.handle,
							delivery: "retired",
							proof: { kind: "retired" },
							retirement: input.sequence,
						}
					: {
							pattern: event.pattern,
							handle: event.handle,
							delivery: "preparing",
							proof: { kind: "current", token: undefined },
						},
			);
			return {
				state: { ...state, sequence: owner, reads },
				decision:
					input?.kind === "retired"
						? {
								kind: "mount",
								owner,
								preparation: "retired",
								sequence: input.sequence,
							}
						: {
								kind: "mount",
								owner,
								preparation:
									input === undefined ? "encode" : "captured",
							},
			};
		}
		case "skip-refresh":
		case "unmount":
		case "preparation-failed":
		case "publish":
		case "proof": {
			const read = state.reads.get(event.owner);
			if (read === undefined) {
				return ignored;
			}
			const reads = new Map(state.reads);
			if (event.kind === "unmount") {
				reads.delete(event.owner);
			} else if (event.kind === "skip-refresh") {
				reads.set(event.owner, { ...read, identity: undefined });
			} else if (
				read.delivery !==
				(event.kind === "preparation-failed" ? "preparing" : "pending")
			) {
				return ignored;
			} else if (
				event.kind === "publish" ||
				event.kind === "preparation-failed"
			) {
				reads.set(event.owner, { ...read, delivery: "published" });
				return {
					state: { ...state, reads },
					decision: { kind: "publish" },
				};
			} else if (
				event.kind === "proof" &&
				read.proof.kind === "current"
			) {
				reads.set(event.owner, {
					...read,
					proof: { kind: "current", token: event.token },
				});
			} else {
				return ignored;
			}
			return { state: { ...state, reads }, decision: ignored.decision };
		}
		case "prepared": {
			const read = state.reads.get(event.owner);
			if (read?.delivery !== "preparing") {
				return ignored;
			}
			const reads = new Map(state.reads);
			const identity = event.identity;
			reads.set(event.owner, { ...read, identity, delivery: "pending" });
			if (event.key === undefined || read.proof.kind === "retired") {
				return {
					state: { ...state, reads },
					decision: { kind: "private" },
				};
			}
			const candidate = state.answers.get(event.key);
			const cache = event.staleTimeMillis > 0;
			if (
				!event.refresh &&
				cache &&
				candidate !== undefined &&
				event.nowMillis - candidate.settledAtMillis <
					event.staleTimeMillis
			) {
				const answers = new Map(state.answers);
				answers.delete(event.key);
				answers.set(event.key, candidate);
				reads.set(event.owner, {
					...read,
					identity,
					delivery: "published",
					proof: { kind: "current", token: candidate.token },
				});
				return {
					state: { ...state, reads, answers },
					decision: { kind: "cached", answer: candidate },
				};
			}
			const owner = state.shared.get(event.key) ?? event.owner;
			const previous = state.requests.get(owner);
			const request: QueryRequest = {
				owner,
				pattern: read.pattern,
				key: event.key,
				subscribers: new Map(previous?.subscribers).set(
					event.owner,
					cache,
				),
				includeWork:
					event.includeWork || previous?.includeWork === true,
				callId: previous?.callId,
				cancel: previous?.cancel,
			};
			const requests = new Map(state.requests).set(owner, request);
			if (previous !== undefined) {
				return {
					state: { ...state, reads, requests },
					decision: {
						kind: "join",
						owner,
						show:
							request.includeWork && !previous.includeWork
								? request.callId
								: undefined,
					},
				};
			}
			return {
				state: {
					...state,
					reads,
					requests,
					shared: new Map(state.shared).set(event.key, owner),
				},
				decision: { kind: "start", owner },
			};
		}
		case "bind": {
			const request = state.requests.get(event.owner);
			if (request === undefined || request.cancel !== undefined) {
				return ignored;
			}
			const requests = new Map(state.requests).set(event.owner, {
				...request,
				cancel: event.cancel,
			});
			return {
				state: { ...state, requests },
				decision: { kind: "bound", owner: event.owner },
			};
		}
		case "started": {
			const request = state.requests.get(event.owner);
			if (request === undefined || request.callId !== undefined) {
				return ignored;
			}
			const requests = new Map(state.requests).set(request.owner, {
				...request,
				callId: event.callId,
			});
			return {
				state: { ...state, requests },
				decision: { kind: "started", includeWork: request.includeWork },
			};
		}
		case "detach":
		case "restrict":
		case "finish": {
			const request = state.requests.get(event.owner);
			if (request === undefined) {
				return ignored;
			}
			const { owner, key, pattern } = request;
			const shared = new Map(state.shared);
			const eligible = shared.get(key) === owner;
			const requests = new Map(state.requests);
			if (event.kind === "detach") {
				const subscribers = new Map(request.subscribers);
				if (!subscribers.delete(event.subscriber)) {
					return ignored;
				}
				if (subscribers.size > 0) {
					requests.set(owner, { ...request, subscribers });
					return {
						state: { ...state, requests },
						decision: ignored.decision,
					};
				}
				if (eligible) {
					shared.delete(key);
				}
				requests.delete(owner);
				return {
					state: { ...state, requests, shared },
					decision: { kind: "cancel", owner, cancel: request.cancel },
				};
			}
			if (event.kind === "finish") {
				requests.delete(owner);
			}
			const answers = new Map(state.answers);

			if (eligible) {
				shared.delete(key);
				answers.delete(key);
			}
			if (event.kind === "restrict") {
				return {
					state: { ...state, shared, answers },
					decision: { kind: "restrict" },
				};
			}
			const retain =
				event.nowMillis !== undefined &&
				Exit.isSuccess(event.exit) &&
				canRetainQueryAnswer(state, owner);
			if (retain) {
				answers.set(key, {
					owner,
					pattern,
					token: event.token,
					exit: event.exit,
					settledAtMillis: event.nowMillis,
				});
				if (answers.size > ANSWER_CAPACITY) {
					const oldest = answers.entries().next().value!;
					answers.delete(oldest[0]);
				}
			}
			return {
				state: { ...state, requests, shared, answers },
				decision: {
					kind: "deliver",
					subscribers: [...request.subscribers.keys()],

					retain,
					allowReuse: eligible,
				},
			};
		}
	}
}
