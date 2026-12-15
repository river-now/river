import * as Exit from "effect/Exit";
import type {
	AttemptExecutor,
	FreshnessAttempt,
	FreshnessDemand,
	FreshnessFacts,
	RevalidationExit,
	RevalidationWaiter,
} from "./ctx.ts";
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
	readonly completions: ReadonlyArray<() => void>;
	readonly shouldStartAttempt: boolean;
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

function getAttemptWaiters(
	facts: FreshnessFacts,
): ReadonlyArray<RevalidationWaiter> {
	const attempt = getFreshnessAttempt(facts);
	return attempt.phase === "running" || attempt.phase === "awaiting-queries"
		? attempt.waiters
		: [];
}

function settleWaiters(
	waiters: ReadonlyArray<RevalidationWaiter>,
	exit: RevalidationExit,
): ReadonlyArray<() => void> {
	return waiters.map((waiter) => () => waiter(exit));
}

/** A global demand replaces all pending query reads. A scoped demand adds its own reads. */
export function registerDemand(
	facts: FreshnessFacts,
	input: {
		readonly sequence: number;
		readonly waiter: RevalidationWaiter | undefined;
		readonly skipWorkIndicator: boolean;
		readonly queryRead?: symbol;
		readonly scoped?: boolean;
	},
): FreshnessTransition {
	const attempt = getFreshnessAttempt(facts);
	const previous = getFreshnessDemand(facts);
	const queryReads = new Set(
		input.scoped === true && attempt.phase !== "failed"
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
						: IDLE_ATTEMPT,
			},
		},
		completions: [],
		shouldStartAttempt: attempt.phase !== "running",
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
export function transferAttempt(
	facts: FreshnessFacts,
	executor: AttemptExecutor,
): FreshnessFacts {
	const state = facts.state;
	if (
		state.kind === "idle" ||
		state.attempt.phase !== "running" ||
		state.attempt.executor === executor
	) {
		return facts;
	}
	return {
		...facts,
		state: { ...state, attempt: { ...state.attempt, executor } },
	};
}

function completeIfSatisfied(
	facts: FreshnessFacts,
	demand: FreshnessDemand,
): FreshnessTransition {
	if (facts.state.kind === "idle") {
		return { facts, completions: [], shouldStartAttempt: false };
	}
	if (demand.page.kind === "awaiting") {
		return {
			facts: { ...facts, state: { ...facts.state, demand } },
			completions: [],
			shouldStartAttempt: false,
		};
	}
	if (demand.queryReads.size > 0) {
		const nextAttempt: FreshnessAttempt =
			facts.state.attempt.phase === "running"
				? {
						phase: "awaiting-queries",
						waiters: [
							...getAttemptWaiters(facts),
							...demand.waiters,
						],
					}
				: facts.state.attempt;
		return {
			facts: {
				...facts,
				state: {
					kind: "outstanding",
					demand:
						facts.state.attempt.phase === "running"
							? { ...demand, waiters: [] }
							: demand,
					attempt: nextAttempt,
				},
			},
			completions: [],
			shouldStartAttempt: false,
		};
	}
	return {
		facts: { ...facts, state: { kind: "idle" } },
		completions: settleWaiters(
			[...getAttemptWaiters(facts), ...demand.waiters],
			Exit.succeed({ kind: "revalidated" }),
		),
		shouldStartAttempt: false,
	};
}

/** Observes a page that committed without an error. */
export function satisfyDemand(
	facts: FreshnessFacts,
	input: { readonly sequence: number },
): FreshnessTransition {
	const state = facts.state;
	if (state.kind === "idle") {
		return { facts, completions: [], shouldStartAttempt: false };
	}
	const { demand, attempt } = state;
	if (input.sequence <= demand.afterSequence) {
		if (attempt.phase === "failed") {
			return { facts, completions: [], shouldStartAttempt: false };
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
			shouldStartAttempt: true,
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
	queryRead: symbol,
	exit: RevalidationExit,
): FreshnessTransition {
	const { state } = facts;
	if (state.kind === "idle" || !state.demand.queryReads.has(queryRead)) {
		return { facts, completions: [], shouldStartAttempt: false };
	}
	const { demand } = state;
	if (Exit.isSuccess(exit) && exit.value.kind === "revalidated") {
		const queryReads = new Set(demand.queryReads);
		queryReads.delete(queryRead);
		return completeIfSatisfied(facts, { ...demand, queryReads });
	}
	return {
		facts: {
			...facts,
			state: {
				kind: "outstanding",
				demand: { ...demand, waiters: [] },
				attempt: {
					phase: "failed",
					coveredSequence: demand.afterSequence,
				},
			},
		},
		completions: settleWaiters(
			[...getAttemptWaiters(facts), ...demand.waiters],
			exit,
		),
		shouldStartAttempt: false,
	};
}

/** Settles the running batch and permits another attempt only for a renewed demand. */
export function failAttempt(
	facts: FreshnessFacts,
	exit: RevalidationExit,
): FreshnessTransition {
	const state = facts.state;
	if (state.kind === "idle") {
		return { facts, completions: [], shouldStartAttempt: false };
	}
	const { demand, attempt } = state;
	const coveredSequence =
		attempt.phase === "idle" || attempt.phase === "awaiting-queries"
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
		completions: settleWaiters(getAttemptWaiters(facts), exit),
		shouldStartAttempt: again,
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
		return { facts, completions: [], shouldStartAttempt: false };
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
		shouldStartAttempt: false,
	};
}

export function checkStartableAttempt(facts: FreshnessFacts): boolean {
	const state = facts.state;
	return (
		state.kind === "outstanding" &&
		state.attempt.phase !== "running" &&
		state.attempt.phase !== "awaiting-queries" &&
		(state.attempt.phase !== "failed" ||
			state.demand.afterSequence > state.attempt.coveredSequence)
	);
}

/** Retires a demand and settles every pending observation with its terminal exit. */
export function retireDemand(
	facts: FreshnessFacts,
	exit: RevalidationExit,
): FreshnessTransition {
	return {
		facts: { ...facts, state: { kind: "idle" } },
		completions: settleWaiters(
			[
				...getAttemptWaiters(facts),
				...(getFreshnessDemand(facts)?.waiters ?? []),
			],
			exit,
		),
		shouldStartAttempt: false,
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
			: checkStartableAttempt(facts)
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
