import type * as Scope from "effect/Scope";
import type {
	AttemptExecutor,
	FreshnessAttempt,
	FreshnessDemand,
	FreshnessFacts,
	RefreshRun,
	RevalidationWaiter,
} from "./ctx.ts";
import type { ClientTimerHandle } from "./runtime.ts";
import type { RevalidationState } from "./types.ts";

/*
A freshness demand requires a newer committed page and acknowledgements from
its expected watched queries. A running attempt owns its waiter batch and names
its executor: a revalidation candidate, or the navigation that holds the slot.
Failure settles that batch and suspends the demand until another authorized
trigger renews it. These pure transitions return completions for execution
after their new state is installed.
*/

export type FreshnessTransition = {
	readonly facts: FreshnessFacts;
	readonly completions: ReadonlyArray<RevalidationWaiter>;
};
const IDLE_ATTEMPT: FreshnessAttempt = { phase: "idle" };
export const INITIAL_FRESHNESS: FreshnessFacts = {
	state: { kind: "idle" },
};

export function getFreshnessDemand(
	facts: FreshnessFacts,
): FreshnessDemand | null {
	return facts.state.kind === "outstanding" ? facts.state.demand : null;
}

export function getFreshnessAttempt(facts: FreshnessFacts): FreshnessAttempt {
	return facts.state.kind === "outstanding"
		? facts.state.attempt
		: IDLE_ATTEMPT;
}

export function getDebounceOwner(
	facts: FreshnessFacts,
): ClientTimerHandle | undefined {
	const attempt = getFreshnessAttempt(facts);
	return attempt.phase === "debouncing" ? attempt.owner : undefined;
}

/** The running attempt itself grants permission to publish the page. */
export function getRefreshRun(facts: FreshnessFacts): RefreshRun | undefined {
	const attempt = getFreshnessAttempt(facts);
	return attempt.phase === "running" &&
		attempt.executor.kind === "revalidation"
		? attempt.executor
		: undefined;
}

export function getRefreshOwner(facts: FreshnessFacts): symbol | undefined {
	return getRefreshRun(facts)?.owner;
}

/** Changed owners become cleanup obligations of this transition. A listener
 * may have installed a new attempt by the time cleanup actually runs. */
export function captureFreshnessChange(
	previous: FreshnessFacts,
	transition: FreshnessTransition,
) {
	const run = getRefreshRun(previous);
	const timer = getDebounceOwner(previous);
	const pending = getFreshnessDemand(previous)?.queryReads;
	const retained = getFreshnessDemand(transition.facts)?.queryReads;
	return {
		...transition,
		retiredQueryReads:
			pending === undefined ||
			pending === "failed" ||
			pending === retained
				? []
				: [...pending].filter(
						(scope) =>
							retained === "failed" || !retained?.has(scope),
					),
		retiredRun: run === getRefreshRun(transition.facts) ? undefined : run,
		retiredTimer:
			timer === getDebounceOwner(transition.facts) ? undefined : timer,
	};
}

export type FreshnessChange = ReturnType<typeof captureFreshnessChange>;

function getAttemptWaiters(
	facts: FreshnessFacts,
): ReadonlyArray<RevalidationWaiter> {
	const attempt = getFreshnessAttempt(facts);
	return attempt.phase === "running" || attempt.phase === "awaiting-queries"
		? attempt.waiters
		: [];
}

/** A global demand replaces all pending query reads. A scoped demand adds its own reads. */
export function registerDemand(
	facts: FreshnessFacts,
	input: {
		readonly sequence: number;
		readonly waiter: RevalidationWaiter | undefined;
		readonly skipWorkIndicator: boolean;
		readonly queryRead?: Scope.Closeable;
		readonly scoped?: boolean;
		readonly debounce?: ClientTimerHandle | undefined;
	},
): FreshnessTransition {
	const attempt = getFreshnessAttempt(facts);
	const previous = getFreshnessDemand(facts);
	const queryReads = new Set(
		input.scoped === true &&
			attempt.phase !== "failed" &&
			previous?.queryReads !== "failed"
			? previous?.queryReads
			: undefined,
	);
	if (input.queryRead !== undefined) {
		queryReads.add(input.queryRead);
	}
	const carriedWaiters =
		attempt.phase === "awaiting-queries"
			? [...attempt.waiters, ...(previous?.waiters ?? [])]
			: (previous?.waiters ?? []);
	const demand: FreshnessDemand = {
		// A redirect can register the sequence that it captured before its read.
		afterSequence: Math.max(
			input.sequence,
			previous?.afterSequence ?? input.sequence,
		),
		skipWorkIndicator:
			(previous?.skipWorkIndicator ?? input.skipWorkIndicator) &&
			input.skipWorkIndicator,
		queryReads,
		page: { kind: "awaiting" },
		waiters:
			input.waiter === undefined
				? carriedWaiters
				: [...carriedWaiters, input.waiter],
	};
	return {
		facts: {
			state: {
				kind: "outstanding",
				demand,
				attempt:
					attempt.phase === "running"
						? { ...attempt, renewal: "renewed" }
						: input.debounce === undefined
							? IDLE_ATTEMPT
							: { phase: "debouncing", owner: input.debounce },
			},
		},
		completions: [],
	};
}

/** Transfers the demand's current waiter batch into a running attempt that the executor carries. */
export function startAttempt(
	facts: FreshnessFacts,
	executor: AttemptExecutor,
): FreshnessFacts {
	const state = facts.state;
	if (state.kind === "idle" || !checkStartableAttempt(facts)) {
		return facts;
	}
	return {
		...facts,
		state: {
			kind: "outstanding",
			demand: { ...state.demand, waiters: [] },
			attempt: {
				phase: "running",
				executor,
				coveredSequence: state.demand.afterSequence,
				renewal: "original",
				waiters: state.demand.waiters,
			},
		},
	};
}

/** Hands a running attempt to the candidate that takes the slot, which then executes it. */
export function transferAttemptToNavigation(
	facts: FreshnessFacts,
): FreshnessFacts {
	const state = facts.state;
	if (
		state.kind === "idle" ||
		state.attempt.phase !== "running" ||
		state.attempt.executor.kind === "navigation"
	) {
		return facts;
	}
	return {
		...facts,
		state: {
			...state,
			attempt: { ...state.attempt, executor: { kind: "navigation" } },
		},
	};
}

function completeIfSatisfied(
	facts: FreshnessFacts,
	demand: FreshnessDemand,
): FreshnessTransition {
	if (facts.state.kind === "idle") {
		return { facts, completions: [] };
	}
	if (demand.page.kind === "awaiting") {
		return {
			facts: { ...facts, state: { ...facts.state, demand } },
			completions: [],
		};
	}
	if (demand.queryReads === "failed" || demand.queryReads.size > 0) {
		const suspended = facts.state.attempt.phase === "failed";
		return {
			facts: {
				state: {
					kind: "outstanding",
					demand: { ...demand, waiters: [] },
					attempt: suspended
						? facts.state.attempt
						: {
								phase: "awaiting-queries",
								waiters: [
									...getAttemptWaiters(facts),
									...demand.waiters,
								],
							},
				},
			},
			completions: [],
		};
	}
	return {
		facts: { ...facts, state: { kind: "idle" } },
		completions: [...getAttemptWaiters(facts), ...demand.waiters],
	};
}

/** Observes a page that committed without an error. */
export function satisfyDemand(
	facts: FreshnessFacts,
	input: { readonly sequence: number },
): FreshnessTransition {
	const state = facts.state;
	if (state.kind === "idle") {
		return { facts, completions: [] };
	}
	const { demand, attempt } = state;
	if (input.sequence <= demand.afterSequence) {
		if (attempt.phase === "failed" || attempt.phase === "debouncing") {
			return { facts, completions: [] };
		}
		return {
			facts: {
				...facts,
				state: {
					kind: "outstanding",
					demand: {
						...demand,
						waiters: [
							...getAttemptWaiters(facts),
							...demand.waiters,
						],
					},
					attempt: IDLE_ATTEMPT,
				},
			},
			completions: [],
		};
	}
	return completeIfSatisfied(facts, {
		...demand,
		page: { kind: "read", sequence: input.sequence },
	});
}

/** An accepted query batch completes the demand or settles its waiters with the failure. */
export function settleDemandQueries(
	facts: FreshnessFacts,
	queryRead: Scope.Closeable,
	result: "revalidated" | "failed",
): FreshnessTransition {
	const { state } = facts;
	if (
		state.kind === "idle" ||
		state.demand.queryReads === "failed" ||
		!state.demand.queryReads.has(queryRead)
	) {
		return { facts, completions: [] };
	}
	const { demand } = state;
	if (result === "revalidated") {
		const queryReads = new Set(state.demand.queryReads);
		queryReads.delete(queryRead);
		return completeIfSatisfied(facts, { ...demand, queryReads });
	}
	return {
		facts: {
			...facts,
			state: {
				kind: "outstanding",
				demand: { ...demand, queryReads: "failed", waiters: [] },
				attempt: {
					phase: "failed",
					coveredSequence: demand.afterSequence,
				},
			},
		},
		completions: [...getAttemptWaiters(facts), ...demand.waiters],
	};
}

/** Settles the running batch and permits another attempt only for a renewed demand. */
export function failAttempt(facts: FreshnessFacts): FreshnessTransition {
	const state = facts.state;
	if (state.kind === "idle") {
		return { facts, completions: [] };
	}
	const { demand, attempt } = state;
	const coveredSequence =
		attempt.phase !== "running" && attempt.phase !== "failed"
			? demand.afterSequence
			: attempt.coveredSequence;
	const again =
		(attempt.phase === "running" && attempt.renewal === "renewed") ||
		demand.afterSequence > coveredSequence;
	return {
		facts: {
			...facts,
			state: {
				...state,
				attempt: again
					? IDLE_ATTEMPT
					: { phase: "failed", coveredSequence },
			},
		},
		completions: getAttemptWaiters(facts),
	};
}

/**
 * Returns the running batch to its demand when its candidate cannot settle it.
 * The next attempt starts when the caller finds the slot free and the browser
 * on the page that a revalidation must read.
 */
export function abandonAttempt(facts: FreshnessFacts): FreshnessTransition {
	const state = facts.state;
	if (state.kind === "idle" || state.attempt.phase !== "running") {
		return { facts, completions: [] };
	}
	return {
		facts: {
			...facts,
			state: {
				kind: "outstanding",
				demand: {
					...state.demand,
					waiters: [
						...getAttemptWaiters(facts),
						...state.demand.waiters,
					],
				},
				attempt: IDLE_ATTEMPT,
			},
		},
		completions: [],
	};
}

export function checkStartableAttempt(facts: FreshnessFacts): boolean {
	const state = facts.state;
	return (
		state.kind === "outstanding" &&
		state.attempt.phase !== "running" &&
		state.attempt.phase !== "debouncing" &&
		state.attempt.phase !== "awaiting-queries" &&
		(state.attempt.phase !== "failed" ||
			state.demand.afterSequence > state.attempt.coveredSequence)
	);
}

/** Retires a demand and settles every pending observation with its terminal exit. */
export function retireDemand(facts: FreshnessFacts): FreshnessTransition {
	return {
		facts: { ...facts, state: { kind: "idle" } },
		completions: [
			...getAttemptWaiters(facts),
			...(getFreshnessDemand(facts)?.waiters ?? []),
		],
	};
}

/** Projects the outstanding demand and its attempt into public client state. */
export function deriveRevalidationSlice(input: {
	readonly facts: FreshnessFacts;
	readonly current: RevalidationState;
}): RevalidationState {
	const { facts, current } = input;
	if (facts.state.kind === "idle") {
		return current.phase === "idle"
			? current
			: { phase: "idle", lastResult: current.lastResult };
	}
	const phase =
		facts.state.attempt.phase === "running" ||
		facts.state.attempt.phase === "awaiting-queries"
			? "running"
			: facts.state.attempt.phase === "debouncing" ||
				  checkStartableAttempt(facts)
				? "scheduled"
				: "suspended";
	const { skipWorkIndicator } = facts.state.demand;
	if (
		current.phase === phase &&
		current.skipWorkIndicator === skipWorkIndicator
	) {
		return current;
	}
	return { phase, skipWorkIndicator, lastResult: current.lastResult };
}

export type FreshnessEvent =
	| {
			readonly kind: "debounce-elapsed" | "debounce-failed";
			readonly owner: ClientTimerHandle;
	  }
	| {
			readonly kind: "finish-refresh";
			readonly owner: symbol;
			readonly outcome: "failed" | "redirect" | "destination-changed";
	  }
	| { readonly kind: "satisfy"; readonly sequence: number }
	| {
			readonly kind: "queries";
			readonly queryRead: Scope.Closeable;
			readonly result: "revalidated" | "failed";
	  }
	| { readonly kind: "fail" | "retire" | "abandon" };

export function decideFreshness(
	facts: FreshnessFacts,
	event: FreshnessEvent,
): FreshnessTransition {
	switch (event.kind) {
		case "debounce-failed":
		case "debounce-elapsed":
			if (
				facts.state.kind === "idle" ||
				getDebounceOwner(facts) !== event.owner
			) {
				return { facts, completions: [] };
			}
			if (event.kind === "debounce-failed") {
				return retireDemand(facts);
			}
			return {
				facts: { state: { ...facts.state, attempt: IDLE_ATTEMPT } },
				completions: [],
			};
		case "finish-refresh":
			if (event.owner !== getRefreshOwner(facts)) {
				return { facts, completions: [] };
			}
			switch (event.outcome) {
				case "redirect":
					return retireDemand(facts);
				case "failed":
					return failAttempt(facts);
				case "destination-changed":
					return abandonAttempt(facts);
			}
		case "satisfy":
			return satisfyDemand(facts, event);
		case "queries":
			return settleDemandQueries(facts, event.queryRead, event.result);
		case "fail":
			return failAttempt(facts);
		case "retire":
			return retireDemand(facts);
		case "abandon":
			return abandonAttempt(facts);
	}
}
