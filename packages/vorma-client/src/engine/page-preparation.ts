import type * as Scope from "effect/Scope";
import type { RunningClientLoader } from "./client-loaders.ts";
import type { CommittedFrame } from "./core-state.ts";
import type { ClientGeneration } from "./resources.ts";
import type { RouteRetirement, WriteState } from "./route-decisions.ts";
import { receiveRecords } from "./route-decisions.ts";
import type { PageRequestKind } from "./types.ts";

export type PageIntent =
	| {
			readonly kind: "boot";
			readonly attempt: number;
			readonly destination: string;
			readonly bootstrapDestination: string | undefined;
	  }
	| {
			readonly kind: "navigation" | "reconciliation";
			readonly mandatoryServerCheck: boolean;
			readonly coherent: boolean;
	  }
	| { readonly kind: "refresh" | "prefetch" };

export type PagePreparation = {
	readonly generation: ClientGeneration;
	readonly requestKind: Exclude<PageRequestKind, "asset-preload">;
	readonly source: "bootstrap" | "server" | "reusable";
	readonly mayPrestartClientLoaders: boolean;
	readonly allowLayerCacheReuse: boolean;
};

/** A required server check excludes both speculative answers and the HTTP
 * cache. The mounted view can still stay visible throughout the request. */
export function decidePagePreparation(
	intent: PageIntent,
	generation: ClientGeneration,
): PagePreparation {
	const bootstrap =
		intent.kind === "boot" &&
		intent.attempt === 0 &&
		(intent.bootstrapDestination === undefined ||
			intent.bootstrapDestination === intent.destination);
	const mandatory =
		intent.kind === "refresh" ||
		((intent.kind === "navigation" || intent.kind === "reconciliation") &&
			(intent.coherent || intent.mandatoryServerCheck));
	return {
		generation,
		requestKind:
			intent.kind === "refresh"
				? "revalidation"
				: intent.kind === "prefetch"
					? "prefetch"
					: "nav",
		source: bootstrap ? "bootstrap" : mandatory ? "server" : "reusable",
		mayPrestartClientLoaders: intent.kind !== "boot",
		allowLayerCacheReuse:
			intent.kind === "navigation" || intent.kind === "prefetch",
	};
}

export type PageResponse = {
	readonly preparation: PagePreparation;
	readonly owner: symbol;
	readonly patterns: ReadonlyArray<string> | undefined;
	readonly restriction: RouteRetirement | undefined;
};

export function decidePageResponse(
	response: PageResponse,
	generation: ClientGeneration,
	write: WriteState | undefined,
) {
	const { preparation, patterns, restriction } = response;
	const prohibitsReuse = restriction !== undefined;
	if (write === undefined || preparation.generation !== generation) {
		return { kind: "obsolete" } as const;
	}
	const received =
		patterns === undefined
			? {
					state: prohibitsReuse
						? ({ kind: "no-reuse" } as const)
						: write,
					accept: true,
				}
			: receiveRecords(write, patterns, prohibitsReuse);
	if (
		!received.accept ||
		(preparation.requestKind === "prefetch" && prohibitsReuse)
	) {
		return { kind: "invalidated-prefetch", write: received.state } as const;
	}
	return { kind: "accepted", write: received.state } as const;
}

export type ReconciliationTask = "server" | number;

type Attempt =
	| { readonly kind: "scheduled"; readonly transferred?: RunningClientLoader }
	| { readonly kind: "running"; readonly scope: Scope.Closeable }
	| { readonly kind: "failed"; readonly retry: symbol };

export type Reconciliation = {
	readonly scope: Scope.Closeable;
	readonly releaseHiddenWork: (frame: CommittedFrame) => void;
	readonly owner: symbol;
	readonly tasks: ReadonlyMap<ReconciliationTask, Attempt>;
};

export type AttemptEvent =
	| { readonly kind: "transfer"; readonly loader: RunningClientLoader }
	| { readonly kind: "start"; readonly scope: Scope.Closeable }
	| { readonly kind: "settle" | "stop" | "restart" }
	| { readonly kind: "failure" | "retry"; readonly retry: symbol };

/** The retry belongs to one failure of one task. A surviving layer can
 * retry without reopening a settled sibling or a replaced page. */
export function advanceReconciliation(
	active: Reconciliation,
	task: ReconciliationTask,
	event: AttemptEvent,
): Reconciliation {
	const attempt = active.tasks.get(task);
	if (attempt === undefined) {
		return active;
	}
	const tasks = new Map(active.tasks);
	switch (event.kind) {
		case "transfer":
			if (
				task === "server" ||
				attempt.kind !== "scheduled" ||
				attempt.transferred !== undefined
			) {
				return active;
			}
			tasks.set(task, { kind: "scheduled", transferred: event.loader });
			break;
		case "start":
			if (
				attempt.kind !== "scheduled" ||
				(attempt.transferred !== undefined &&
					attempt.transferred.scope !== event.scope)
			) {
				return active;
			}
			tasks.set(task, { kind: "running", scope: event.scope });
			break;
		case "retry":
			if (attempt.kind !== "failed" || attempt.retry !== event.retry) {
				return active;
			}
			tasks.set(task, { kind: "scheduled" });
			break;
		case "restart":
			if (task !== "server" || attempt.kind !== "running") {
				return active;
			}
			tasks.set(task, { kind: "scheduled" });
			break;
		case "failure":
			if (attempt.kind !== "running") {
				return active;
			}
			tasks.set(task, { kind: "failed", retry: event.retry });
			break;
		case "settle":
			if (attempt.kind !== "running") {
				return active;
			}
			tasks.delete(task);
			break;
		case "stop":
			tasks.delete(task);
			break;
	}
	return { ...active, tasks };
}
