import * as Deferred from "effect/Deferred";
import type * as Effect from "effect/Effect";
import type { Candidate, ClientCtx, NavMachine, NavPlan } from "./ctx.ts";
import type { NavError } from "./errors.ts";
import type { HostHistoryEntry, HostHistoryFailure } from "./host.ts";
import type { NavStop } from "./navigation-history.ts";
import {
	decideNavRecovery,
	inheritMovement,
	redirectPlan,
	recordWrittenEntry,
	restoreOrFinish,
} from "./navigation-history.ts";
import type { FrameSource } from "./presentation.ts";
import type { PageSelection } from "./route-cache.ts";
import { readDestination } from "./targets.ts";
import type { NavResult } from "./types.ts";

type InvalidatedNavAction = "restart" | "cancel";

/** A page can lose permission to commit even when its response was never cacheable.
 * The server identifies the matched patterns. Keep unresolved selections with
 * the read until the server supplies that information. */
type NavRoutes =
	| {
			readonly kind: "awaiting-routes";
			readonly exclusions?: ReadonlyMap<string, InvalidatedNavAction>;
	  }
	| { readonly kind: "matched"; readonly patterns: ReadonlySet<string> };

export type NavRead =
	| NavRoutes
	| {
			readonly kind: "invalidated";
			readonly routes: NavRoutes;
			readonly action: InvalidatedNavAction;
	  };

export function prepareNavRetirement(
	ctx: ClientCtx,
	action: InvalidatedNavAction,
	selection?: PageSelection,
): Extract<NavEvent, { kind: "invalidate" }> | undefined {
	const slot = ctx.decisions.navigation;
	if (slot.kind !== "running") {
		return undefined;
	}
	return {
		kind: "invalidate",
		action,
		selection,
		destination: readDestination(new URL(slot.plan.intent.href)),
	};
}

export function invalidateNavRead(
	read: NavRead,
	input: {
		readonly destination: string;
		readonly selection: PageSelection | undefined;
		readonly action: InvalidatedNavAction;
	},
): NavRead {
	const { selection, action } = input;
	const routes = read.kind === "invalidated" ? read.routes : read;
	if (
		read.kind === "invalidated" &&
		(read.action === "cancel" || action === "restart")
	) {
		return read;
	}
	if (
		selection === undefined ||
		selection.destinations.has(input.destination)
	) {
		return { kind: "invalidated", action, routes };
	}
	if (selection.patterns.size === 0) {
		return read;
	}
	if (routes.kind === "matched") {
		for (const pattern of selection.patterns) {
			if (routes.patterns.has(pattern)) {
				return { kind: "invalidated", action, routes };
			}
		}
		return read;
	}
	if (read.kind === "invalidated") {
		return read;
	}
	const exclusions = new Map(routes.exclusions);
	for (const pattern of selection.patterns) {
		if (exclusions.get(pattern) !== "cancel") {
			exclusions.set(pattern, action);
		}
	}
	return { kind: "awaiting-routes", exclusions };
}

export function matchNavRead(
	read: NavRead,
	patterns: ReadonlySet<string>,
): NavRead {
	if (read.kind !== "awaiting-routes") {
		return read;
	}
	const routes = { kind: "matched", patterns } as const;
	let restart = false;
	if (read.exclusions !== undefined) {
		// Cancellation ends this navigation even if another selection would
		// refresh a different layer of the same page.
		for (const pattern of patterns) {
			const action = read.exclusions.get(pattern);
			if (action === "cancel") {
				return { kind: "invalidated", action, routes };
			}
			restart ||= action === "restart";
		}
	}
	return restart
		? { kind: "invalidated", action: "restart", routes }
		: routes;
}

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

export function getActiveCandidate(ctx: ClientCtx): Candidate | undefined {
	const slot = ctx.decisions.navigation;
	return slot.kind === "running" ? slot.candidate : undefined;
}

export function navOwner(
	machine: Exclude<NavMachine, { kind: "idle" | "handoff" | "unrestored" }>,
): symbol {
	return machine.kind === "running" ? machine.candidate.owner : machine.owner;
}

export function getNavPlan(
	ctx: ClientCtx,
	candidate: Candidate,
): NavPlan | undefined {
	const slot = ctx.decisions.navigation;
	return slot.kind === "running" && slot.candidate === candidate
		? slot.plan
		: undefined;
}

export function getNavRead(
	ctx: ClientCtx,
	candidate: Candidate,
): NavRead | undefined {
	const slot = ctx.decisions.navigation;
	return slot.kind === "running" && slot.candidate === candidate
		? slot.read
		: undefined;
}

export function checkNavIdle(ctx: ClientCtx): boolean {
	return (
		ctx.decisions.lifecycle === "ready" &&
		ctx.decisions.navigation.kind === "idle"
	);
}

export type NavEvent =
	| {
			readonly kind: "activate";
			readonly candidate: Candidate;
			readonly adopt: boolean;
			readonly plan: NavPlan;
	  }
	| {
			readonly kind: "vacate";
			readonly owner: symbol;
	  }
	| {
			readonly kind: "match";
			readonly owner: symbol;
			readonly patterns: ReadonlySet<string>;
	  }
	| {
			readonly kind: "redirect";
			readonly owner: symbol;
			readonly href: string;
	  }
	| { readonly kind: "retry"; readonly owner: symbol }
	| {
			readonly kind: "join";
			readonly owner: symbol;
			readonly intent: NavPlan["intent"];
	  }
	| {
			readonly kind: "direct";
			readonly owner: symbol;
			readonly plan: NavPlan;
			readonly source: Extract<
				FrameSource,
				{ kind: "local" | "immediate" }
			>;
	  }
	| {
			readonly kind: "departing";
			readonly owner: symbol;
			readonly plan: NavPlan;
	  }
	| { readonly kind: "restored" }
	| {
			readonly kind: "written";
			readonly owner: symbol;
			readonly departed: HostHistoryEntry;
			readonly arrived: HostHistoryEntry;
	  }
	| {
			readonly kind: "stop";
			readonly owner: symbol;
			readonly outcome: NavStop;
	  }
	| {
			readonly kind: "recovered";
			readonly owner: symbol;
			readonly outcome:
				| { readonly kind: "accepted" }
				| ({ readonly kind: "refused" } & HostHistoryFailure);
	  }
	| ({ readonly kind: "invalidate" } & Parameters<
			typeof invalidateNavRead
	  >[1]);

/** The host owns physical history. The client owns each movement until the host settles it or a frame publishes. */
export function transitionNav(
	machine: NavMachine,
	event: NavEvent,
): NavMachine {
	switch (event.kind) {
		case "activate":
			return {
				kind: "running",
				candidate: event.candidate,
				plan: inheritMovement(machine, event.plan),
				read:
					event.adopt && machine.kind === "running"
						? machine.read
						: { kind: "awaiting-routes" },
			};
		case "direct":
		case "departing":
			return {
				kind: event.kind,
				owner: event.owner,
				plan: inheritMovement(machine, event.plan),
			};
		case "written":
			return (machine.kind === "direct" || machine.kind === "running") &&
				navOwner(machine) === event.owner
				? { ...machine, plan: recordWrittenEntry(machine.plan, event) }
				: machine;
		case "restored": {
			if (machine.kind === "idle") {
				return machine;
			}
			if (machine.kind === "handoff" || machine.kind === "unrestored") {
				return { kind: "idle" };
			}
			const { role } = machine.plan;
			if (
				machine.kind === "running" &&
				(role.kind === "push" || role.kind === "replace")
			) {
				return role.inherited === undefined
					? machine
					: {
							...machine,
							plan: {
								...machine.plan,
								role: { ...role, inherited: undefined },
							},
						};
			}
			return { kind: "idle" };
		}
		case "join": {
			if (
				machine.kind !== "running" ||
				machine.candidate.owner !== event.owner
			) {
				return machine;
			}
			const { intent } = machine.plan;
			// A synchronizer may only cancel work that it still owns alone.
			const syncOwner =
				intent.syncOwner === event.intent.syncOwner
					? intent.syncOwner
					: undefined;
			const skipWorkIndicator =
				intent.skipWorkIndicator && event.intent.skipWorkIndicator;
			return syncOwner === intent.syncOwner &&
				skipWorkIndicator === intent.skipWorkIndicator
				? machine
				: {
						...machine,
						plan: {
							...machine.plan,
							intent: { ...intent, syncOwner, skipWorkIndicator },
						},
					};
		}
		case "stop":
			if (
				machine.kind === "idle" ||
				machine.kind === "handoff" ||
				machine.kind === "unrestored" ||
				machine.kind === "settling" ||
				navOwner(machine) !== event.owner
			) {
				return machine;
			}
			return {
				kind: "settling",
				owner: event.owner,
				plan: machine.plan,
				recovery: decideNavRecovery(machine.plan, event.outcome),
			};
		case "recovered":
			if (
				machine.kind !== "settling" ||
				machine.owner !== event.owner ||
				(machine.recovery.kind !== "depart" &&
					machine.recovery.kind !== "reload")
			) {
				return machine;
			}
			return {
				...machine,
				recovery:
					event.outcome.kind === "accepted"
						? { kind: "finish" }
						: event.outcome.unrestored === undefined
							? restoreOrFinish(machine.recovery.movement)
							: {
									kind: "unrestored",
									movement: event.outcome.unrestored,
									cause: event.outcome.cause,
								},
			};
		case "vacate":
			return machine.kind !== "idle" &&
				machine.kind !== "handoff" &&
				machine.kind !== "unrestored" &&
				navOwner(machine) === event.owner
				? { kind: "idle" }
				: machine;
		case "invalidate": {
			if (machine.kind !== "running") {
				return machine;
			}
			const read = invalidateNavRead(machine.read, event);
			return machine.read === read ? machine : { ...machine, read };
		}
		case "match":
		case "retry":
		case "redirect": {
			if (
				machine.kind !== "running" ||
				event.owner !== machine.candidate.owner ||
				machine.read.kind === "invalidated"
			) {
				return machine;
			}
			if (event.kind === "redirect") {
				return {
					...machine,
					plan: redirectPlan(machine.plan, event.href),
					read: { kind: "awaiting-routes" },
				};
			}
			const read: NavRead =
				event.kind === "match"
					? matchNavRead(machine.read, event.patterns)
					: { kind: "awaiting-routes" };
			return machine.read === read ? machine : { ...machine, read };
		}
	}
}
