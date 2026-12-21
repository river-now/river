import type * as Deferred from "effect/Deferred";
import type * as Effect from "effect/Effect";
import { checkOnlyClientOnlySearchChanged } from "../protocol/search.ts";
import type { CommittedFrame } from "./core-state.ts";
import type { NavIntent, NavPlan, CandidateRole } from "./ctx.ts";
import type { NavError } from "./errors.ts";
import { sameHistoryState } from "./history.ts";
import type { NavInput } from "./nav.ts";
import { hostCommitInProgress } from "./presentation.ts";
import { readDestination } from "./targets.ts";
import type { ClientDecisions } from "./transitions.ts";
import type { NavResult } from "./types.ts";

export type NavRequest =
	| { readonly kind: "traversal" }
	| {
			readonly kind: "link";
			readonly input: NavInput;
			readonly enteringApplication: boolean;
	  };

/** A background observer may wait for dispatch, but only the caller runs
 * the operation. An interceptor can supply a lazy Effect with side effects. */
export type NavigationDispatch = Deferred.Deferred<
	Effect.Effect<NavResult, NavError>
>;

/** Keep only the latest validated request. Once dispatched its snapshot
 * belongs to the active plan and its identity guards synchronous handoffs. */
export type NavigationIntent =
	| { readonly kind: "idle" }
	| {
			readonly kind: "deferred";
			readonly owner: symbol;
			readonly request: NavRequest;
			readonly dispatch: NavigationDispatch;
	  }
	| { readonly kind: "accepted"; readonly owner: symbol };

export const INITIAL_NAVIGATION_INTENT: NavigationIntent = { kind: "idle" };

export type IntentEvent = {
	readonly kind: "intent";
	readonly owner: symbol;
} & (
	| {
			readonly action: "submit";
			readonly returningHistory: boolean;
			readonly previous: NavigationIntent;
			readonly request: NavRequest;
			readonly dispatch: NavigationDispatch;
	  }
	| { readonly action: "resume"; readonly returningHistory: boolean }
	| { readonly action: "withdraw" }
);

export type IntentDecision =
	| {
			readonly kind: "start";
			readonly owner: symbol;
			readonly request: NavRequest;
	  }
	| { readonly kind: "defer"; readonly interruptWriter: symbol | undefined }
	| { readonly kind: "superseded" | "disposed" | "withdrawn" };

export function decideIntent(
	state: ClientDecisions,
	event: IntentEvent,
): {
	readonly state: ClientDecisions;
	readonly decision: IntentDecision;
} {
	const current = state.navigationIntent;
	if (state.lifecycle !== "ready") {
		return { state, decision: { kind: "disposed" } };
	}
	let request: NavRequest;
	if (event.action !== "submit") {
		if (current.kind !== "deferred" || current.owner !== event.owner) {
			return { state, decision: { kind: "superseded" } };
		}
		if (event.action === "withdraw") {
			return {
				state: { ...state, navigationIntent: { kind: "idle" } },
				decision: { kind: "withdrawn" },
			};
		}
		request = current.request;
	} else {
		// Reading user state for a clone can synchronously request another navigation.
		if (current !== event.previous) {
			return { state, decision: { kind: "superseded" } };
		}
		request = event.request;
	}
	const slot = state.navigation;
	const recovering =
		slot.kind === "settling" &&
		(slot.recovery.kind === "restore" ||
			slot.recovery.kind === "unrestored" ||
			(slot.recovery.kind === "reload" && slot.recovery.damagedDocument));
	// An interrupted write already moved the browser without publishing a
	// page. A new link must start at the mounted entry. A traversal already
	// changed the browser position and must use its actual arrival.
	const blocked =
		hostCommitInProgress(state.presentation) ||
		recovering ||
		event.returningHistory;
	const interruptWriter =
		!blocked &&
		request.kind === "link" &&
		slot.kind === "running" &&
		(slot.plan.role.kind === "written" ||
			slot.plan.role.kind === "redirected-write")
			? slot.candidate.owner
			: undefined;
	if (blocked || interruptWriter !== undefined) {
		return {
			state:
				event.action === "resume"
					? state
					: {
							...state,
							navigationIntent: {
								kind: "deferred",
								owner: event.owner,
								dispatch: event.dispatch,
								request,
							},
						},
			decision: { kind: "defer", interruptWriter },
		};
	}
	return {
		state: {
			...state,
			navigationIntent: { kind: "accepted", owner: event.owner },
		},
		decision: { kind: "start", owner: event.owner, request },
	};
}

export type InitialRole = Extract<
	CandidateRole,
	{ kind: "push" | "replace" | "traversal" }
>;

export type NavStart = NavPlan & {
	readonly owner: symbol;
	readonly role: InitialRole;
	readonly url: URL;
	readonly frame: CommittedFrame;
	readonly read: "own" | "shared";
	readonly enteringApplication: boolean;
};

type StartDecision =
	| { readonly kind: "superseded" | "depart" | "inspect-pack" | "immediate" }
	| { readonly kind: "local"; readonly cancelRevalidation: boolean }
	| { readonly kind: "join" }
	| { readonly kind: "prepare"; readonly adopt: boolean };

/** A host lookup supplies the pack's availability. Eligibility and read
 * sharing depend on the installed frame, intent and active candidate. */
export function decideNavStart(
	state: ClientDecisions,
	input: NavStart,
	facts: {
		readonly pack: "unchecked" | "ineligible" | "available";
		readonly canShare: boolean;
	},
): StartDecision {
	if (
		state.lifecycle !== "ready" ||
		state.navigationIntent.kind !== "accepted" ||
		state.navigationIntent.owner !== input.owner ||
		state.presentation.visible !== input.frame.revision
	) {
		return { kind: "superseded" };
	}
	if (!input.enteringApplication) {
		return { kind: "depart" };
	}
	const { intent, role, frame, url } = input;
	if (role.kind === "traversal" || role.source === "navigate") {
		if (
			frame.generation === state.generation &&
			checkLocalNavigationEligible({
				frame,
				url,
				forceServerPreparation: intent.forceServerPreparation,
			})
		) {
			return {
				kind: "local",
				cancelRevalidation: role.kind === "traversal",
			};
		}
		if (facts.pack === "unchecked") {
			return { kind: "inspect-pack" };
		}
		if (facts.pack === "available") {
			return { kind: "immediate" };
		}
	}
	const slot = state.navigation;
	if (
		input.read === "shared" &&
		facts.canShare &&
		slot.kind === "running" &&
		slot.read.kind !== "invalidated"
	) {
		const previous = slot.plan;
		if (
			previous.role.kind === role.kind &&
			checkSameIntent({ left: previous.intent, right: intent })
		) {
			return { kind: "join" };
		}
		if (
			(intent.forceServerPreparation !== true ||
				previous.intent.forceServerPreparation === true) &&
			readDestination(url) ===
				readDestination(new URL(previous.intent.href))
		) {
			return { kind: "prepare", adopt: true };
		}
	}
	return { kind: "prepare", adopt: false };
}
function checkLocalNavigationEligible(input: {
	readonly frame: CommittedFrame;
	readonly url: URL;
	readonly forceServerPreparation: boolean | undefined;
}): boolean {
	if (input.forceServerPreparation === true) {
		return false;
	}
	const currentUrl = new URL(input.frame.href);
	return (
		readDestination(input.url) === readDestination(currentUrl) ||
		checkOnlyClientOnlySearchChanged({
			currentUrl,
			nextUrl: input.url,
			clientOnlySearchShapes: input.frame.clientOnlySearchShapes,
		})
	);
}

function checkSameIntent(input: {
	readonly left: NavIntent;
	readonly right: NavIntent;
}): boolean {
	const { left, right } = input;
	return (
		left.href === right.href &&
		left.scrollToTop === right.scrollToTop &&
		left.scrollToHash === right.scrollToHash &&
		(left.forceServerPreparation === true) ===
			(right.forceServerPreparation === true) &&
		sameHistoryState({
			left: left.historyState,
			right: right.historyState,
		})
	);
}
