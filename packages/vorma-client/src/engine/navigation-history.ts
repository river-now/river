import type { CandidateRole, NavMachine, NavPlan } from "./ctx.ts";
import type {
	HostDocumentLoad,
	HostHistoryEntry,
	HostHistoryFailure,
	HostHistoryWrite,
	HostUnsettledTraversal,
} from "./host.ts";
import type { NavSource } from "./types.ts";

export function selectNavSource(role: CandidateRole): NavSource {
	switch (role.kind) {
		case "push":
		case "replace":
		case "written":
		case "redirected-write":
			return role.source;
		case "traversal":
			return "popstate";
		case "redirected-traversal":
			return "redirect";
	}
}

export function selectCommitReason(role: CandidateRole): "nav" | "popstate" {
	switch (role.kind) {
		case "written":
		case "redirected-write":
			return role.reason;
		case "push":
		case "replace":
			return "nav";
		case "traversal":
		case "redirected-traversal":
			return "popstate";
	}
}

/** How a commit for the role writes history. */
export function selectHistoryEntryWrite(role: CandidateRole): HostHistoryWrite {
	switch (role.kind) {
		case "push":
			return { kind: "write", placement: "push" };
		case "replace":
			return { kind: "write", placement: "replace" };
		case "redirected-traversal":
		case "redirected-write":
			return {
				kind: "write",
				placement: "replace",
				expected: role.arrived,
			};
		case "traversal":
		case "written":
			return { kind: "adopt", expected: role.arrived };
	}
}

export function selectDocumentLoad(input: {
	readonly role: CandidateRole;
	readonly href: string;
}): HostDocumentLoad {
	switch (input.role.kind) {
		case "push":
			return { kind: "push", href: input.href };
		case "replace":
		case "redirected-traversal":
		case "redirected-write":
			return { kind: "replace", href: input.href };
		case "traversal":
		case "written":
			return { kind: "reload" };
	}
}

export function redirectPlan(plan: NavPlan, href: string): NavPlan {
	const { role } = plan;
	const intent = { ...plan.intent, href };
	switch (role.kind) {
		case "push":
		case "replace":
			return { intent, role: { ...role, source: "redirect" } };
		case "written":
		case "redirected-write":
			return {
				intent,
				role: { ...role, kind: "redirected-write", source: "redirect" },
			};
		case "traversal":
		case "redirected-traversal":
			return {
				intent,
				role: {
					kind: "redirected-traversal",
					departed: role.departed,
					arrived: role.arrived,
				},
			};
	}
}

export function readUnsettledTraversal(
	role: CandidateRole,
): HostUnsettledTraversal | undefined {
	switch (role.kind) {
		case "push":
		case "replace":
			return role.inherited;
		case "traversal":
			return { departed: role.departed, arrived: role.arrived };
		case "written":
		case "redirected-write":
		case "redirected-traversal":
			return {
				departed: role.departed,
				arrived: role.arrived,
				placement: role.placement,
			};
	}
}

export function inheritMovement(machine: NavMachine, plan: NavPlan): NavPlan {
	const { role } = plan;
	if (role.kind !== "push" && role.kind !== "replace") {
		return plan;
	}
	const inherited =
		machine.kind === "idle"
			? undefined
			: machine.kind === "handoff" || machine.kind === "unrestored"
				? machine.traversal !== undefined &&
					"arrived" in machine.traversal
					? machine.traversal
					: role.inherited
				: readUnsettledTraversal(machine.plan.role);
	if (role.inherited === inherited) {
		return plan;
	}
	return {
		...plan,
		role: { ...role, inherited },
	};
}

/** The host owns physical movement. Once it accepts a document departure,
 * only this client knows which pending traversal a later link must inherit. */
export function departNavigation(
	machine: NavMachine,
	movement?: HostUnsettledTraversal,
): NavMachine {
	if (
		machine.kind === "idle" ||
		machine.kind === "handoff" ||
		machine.kind === "unrestored"
	) {
		return machine;
	}
	const { role, intent } = machine.plan;
	const traversal = movement ?? readUnsettledTraversal(role);
	if (traversal === undefined) {
		return { kind: "idle" };
	}
	return {
		kind: "handoff",
		traversal,
		nav: {
			href: intent.href,
			source: selectNavSource(role),
			skipWorkIndicator: intent.skipWorkIndicator,
		},
	};
}

/** A restart must adopt the actual entry. A subsequent redirect may only
 * replace that entry and retains the original reason for recovery. */
export function recordWrittenEntry(
	plan: NavPlan,
	input: {
		readonly departed: HostHistoryEntry;
		readonly arrived: HostHistoryEntry;
	},
): NavPlan {
	const { role } = plan;
	const write = selectHistoryEntryWrite(role);
	const previous = readUnsettledTraversal(role);
	if (role.kind === "traversal") {
		return { ...plan, role: { ...role, arrived: input.arrived } };
	}
	return {
		...plan,
		role: {
			departed: input.departed,
			arrived: input.arrived,
			kind: "written",
			source: selectNavSource(role),
			reason: selectCommitReason(role),
			placement:
				previous?.placement === "push"
					? "push"
					: write.kind === "write"
						? write.placement
						: previous?.placement,
		},
	};
}

export type NavStop =
	| {
			readonly kind:
				| "cancelled"
				| "superseded"
				| "unchanged"
				| "document-nav";
	  }
	| ({
			readonly kind: "failure";
			readonly stage: "request" | "modules" | "commit";
	  } & HostHistoryFailure)
	| {
			readonly kind: "failure";
			readonly stage: "document";
			readonly historyWritten: boolean;
	  };

export type NavRecovery =
	| { readonly kind: "finish" }
	| {
			readonly kind: "unrestored";
			readonly movement: NonNullable<HostHistoryFailure["unrestored"]>;
			readonly cause: unknown;
	  }
	| { readonly kind: "restore"; readonly movement: HostUnsettledTraversal }
	| {
			readonly kind: "reload";
			readonly movement: HostUnsettledTraversal | undefined;
			readonly damagedDocument: boolean;
	  }
	| {
			readonly kind: "depart";
			readonly load: HostDocumentLoad;
			readonly movement: HostUnsettledTraversal | undefined;
	  };

export function restoreOrFinish(
	movement: HostUnsettledTraversal | undefined,
): NavRecovery {
	return movement === undefined
		? { kind: "finish" }
		: { kind: "restore", movement };
}

/** A failed history write never moved the host. A failed document plan
 * precedes the write. An application failure may have changed the document. */
export function decideNavRecovery(
	plan: NavPlan,
	outcome: NavStop,
): NavRecovery {
	const movement = readUnsettledTraversal(plan.role);
	switch (outcome.kind) {
		case "unchanged":
		case "document-nav":
			return { kind: "finish" };
		case "cancelled":
		case "superseded":
			return restoreOrFinish(movement);
		case "failure":
			if (outcome.stage === "document") {
				if (!outcome.historyWritten) {
					const load = selectDocumentLoad({
						role: plan.role,
						href: plan.intent.href,
					});
					if (load.kind !== "reload") {
						return { kind: "depart", load, movement };
					}
				}
				return {
					kind: "reload",
					movement,
					damagedDocument: outcome.historyWritten,
				};
			}
			if (outcome.unrestored !== undefined) {
				return {
					kind: "unrestored",
					movement: outcome.unrestored,
					cause: outcome.cause,
				};
			}
			return selectCommitReason(plan.role) === "popstate"
				? { kind: "reload", movement, damagedDocument: false }
				: restoreOrFinish(movement);
	}
}
