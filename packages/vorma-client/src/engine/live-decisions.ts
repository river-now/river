import type * as Scope from "effect/Scope";

type Watch = { readonly path: string; readonly body: string };
export type WatchSelection = Watch | "idle" | "overflow" | "invalid";
export type LiveState =
	| { readonly kind: "idle" | "overflow" | "refused" }
	| { readonly kind: "awaiting-proofs"; readonly deniedBody: string }
	| {
			readonly kind: "reauthorizing";
			readonly owner: symbol;
			readonly deniedBody: string | undefined;
	  }
	| {
			readonly kind: "listening";
			readonly scope: Scope.Closeable;
			readonly owner: symbol;
			readonly watch: Watch;
			readonly deniedBody: string | undefined;
	  };

export type LiveEvent =
	| {
			readonly kind: "sync";
			readonly scope: Scope.Closeable;
			readonly owner: symbol;
			readonly current: WatchSelection;
	  }
	| {
			readonly kind: "accepted";
			readonly owner: symbol;
			readonly current: WatchSelection;
	  }
	| {
			readonly kind: "reply";
			readonly owner: symbol;
			readonly current: WatchSelection;
			readonly delivery: "refresh" | "reauthorize" | "refused" | "failed";
	  }
	| {
			readonly kind: "reauthorized";
			readonly owner: symbol;
			readonly current: WatchSelection;
			readonly cancelled: boolean;
	  };

export type LiveDecision =
	| "ignore"
	| "resync"
	| "listen"
	| "refresh"
	| "reauthorize"
	| "overflow"
	| "invalid"
	| "report";
const idle: LiveState = { kind: "idle" };

export function matchesLiveWatch(
	watch: Watch,
	current: WatchSelection,
): boolean {
	return (
		typeof current === "object" &&
		current.path === watch.path &&
		current.body === watch.body
	);
}

function detachListener(
	state: Extract<LiveState, { kind: "listening" }>,
): LiveState {
	return state.deniedBody === undefined
		? idle
		: { kind: "awaiting-proofs", deniedBody: state.deniedBody };
}

export function decideLiveEvent(
	state: LiveState,
	event: LiveEvent,
): { readonly state: LiveState; readonly decision: LiveDecision } {
	const unchanged = { state, decision: "ignore" } as const;
	if (event.kind === "sync") {
		if (state.kind === "refused" || state.kind === "reauthorizing") {
			return unchanged;
		}
		const current = event.current;
		if (state.kind === "listening") {
			// Cleanup can change the watch set. Select the next transport after cleanup.
			return matchesLiveWatch(state.watch, current)
				? unchanged
				: {
						state: detachListener(state),
						decision: "resync",
					};
		}
		const deniedBody =
			state.kind === "awaiting-proofs" ? state.deniedBody : undefined;
		if (current === "idle") {
			return deniedBody === undefined
				? { state: idle, decision: "ignore" }
				: unchanged;
		}
		if (current === "overflow") {
			return state.kind === "overflow"
				? unchanged
				: { state: { kind: "overflow" }, decision: "overflow" };
		}
		if (current === "invalid") {
			return { state: { kind: "refused" }, decision: "invalid" };
		}
		if (current.body === deniedBody) {
			return unchanged;
		}
		return {
			state: {
				kind: "listening",
				scope: event.scope,
				owner: event.owner,
				watch: { body: current.body, path: current.path },
				deniedBody,
			},
			decision: "listen",
		};
	}
	if (event.kind === "reauthorized") {
		if (state.kind !== "reauthorizing" || state.owner !== event.owner) {
			return unchanged;
		}
		if (
			state.deniedBody !== undefined &&
			(event.cancelled ||
				typeof event.current === "string" ||
				event.current.body !== state.deniedBody)
		) {
			return {
				state: {
					kind: "awaiting-proofs",
					deniedBody: state.deniedBody,
				},
				decision: "resync",
			};
		}
		return { state: { kind: "refused" }, decision: "report" };
	}
	if (state.kind !== "listening" || state.owner !== event.owner) {
		return unchanged;
	}
	if (event.kind === "accepted") {
		if (!matchesLiveWatch(state.watch, event.current)) {
			return unchanged;
		}
		return {
			state: { ...state, deniedBody: undefined },
			decision: "ignore",
		};
	}
	if (!matchesLiveWatch(state.watch, event.current)) {
		return {
			state: detachListener(state),
			decision: "resync",
		};
	}
	if (event.delivery === "failed") {
		return { state: detachListener(state), decision: "report" };
	}
	if (event.delivery === "refresh") {
		return { state: idle, decision: "refresh" };
	}
	return {
		state: {
			kind: "reauthorizing",
			owner: event.owner,
			deniedBody:
				event.delivery === "reauthorize" &&
				state.deniedBody === undefined
					? state.watch.body
					: undefined,
		},
		decision: "reauthorize",
	};
}
