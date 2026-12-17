import * as Deferred from "effect/Deferred";
import type * as Effect from "effect/Effect";
import type { Candidate, ClientCtx, NavMachine } from "./ctx.ts";
import type { NavError } from "./errors.ts";
import type { NavResult } from "./types.ts";

/** Join a running navigation without claiming its preparation or changing its intent. */
export function awaitCandidate(
	candidate: Candidate,
): Effect.Effect<NavResult, NavError> {
	const { completion } = candidate;
	if (completion.kind === "ended") {
		return completion.exit;
	}
	const waiter = (completion.waiter ??= Deferred.makeUnsafe<
		NavResult,
		NavError
	>());
	return Deferred.await(waiter);
}

/** Projects the candidate that owns the running navigation state. */
export function getActiveCandidate(ctx: ClientCtx): Candidate | undefined {
	const machine = ctx.navMachine;
	return machine.kind === "running" ? machine.candidate : undefined;
}

/** Checks whether the core navigation slot is idle. */
export function checkNavIdle(ctx: ClientCtx): boolean {
	return ctx.navMachine.kind === "idle";
}

type NavEvent =
	| { readonly kind: "activate"; readonly candidate: Candidate }
	| { readonly kind: "vacate" }
	| { readonly kind: "dispose" };

/** A disposed slot is terminal. Browser-specific rollback and document-leave states live in `NavigationHost`. */
export function transitionNav(
	machine: NavMachine,
	event: NavEvent,
): NavMachine {
	if (machine.kind === "disposed") {
		return machine;
	}
	switch (event.kind) {
		case "activate":
			return { kind: "running", candidate: event.candidate };
		case "vacate":
			return machine.kind === "idle" ? machine : { kind: "idle" };
		case "dispose":
			return { kind: "disposed" };
	}
}
