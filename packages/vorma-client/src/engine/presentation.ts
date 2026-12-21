import type * as Scope from "effect/Scope";
import { DOCUMENT_PROTOCOL } from "../protocol/contract.ts";
import type { DocumentAttrs } from "../protocol/wire.ts";
import type { AttemptEvent, ReconciliationTask } from "./page-preparation.ts";

export type LayerPublication = {
	readonly owner: symbol;
	readonly task: ReconciliationTask;
	readonly event: AttemptEvent;
};

export type MountedUpdate =
	| {
			readonly kind:
				| "data"
				| "retire-view"
				| "error-view"
				| "retire-error-styles"
				| "asset-metadata";
	  }
	| { readonly kind: "server"; readonly attemptScope: Scope.Closeable }
	| ({ readonly kind: "layer" } & LayerPublication);

export type FrameSource =
	| { readonly kind: "boot" }
	| {
			readonly kind: "current";
			readonly revision: number;
			readonly update: MountedUpdate;
	  }
	| { readonly kind: "local"; readonly revision: number }
	| {
			readonly kind: "immediate";
			readonly revision: number;
			readonly destination: string;
			readonly patterns: ReadonlyArray<string>;
	  }
	| {
			readonly kind: "reconciliation";
			readonly attemptScope: Scope.Closeable;
			readonly revision: number;
	  }
	| {
			readonly kind: "navigation";
			readonly owner: symbol;
			readonly immediate: boolean;
	  }
	| { readonly kind: "refresh"; readonly owner: symbol };

type ConfirmationWaiter = (outcome: "confirmed" | "disposed") => void;
type Confirmation = {
	readonly waiters: ReadonlySet<ConfirmationWaiter>;
	readonly releaseDeparting: (() => void) | undefined;
};

type DocumentWrite = {
	readonly stylesheetsOnly: boolean;
	readonly previous: DocumentAttrs;
	readonly next: DocumentAttrs;
};
type DocumentOwnership =
	| { readonly kind: "mounted" | "session-ended" }
	| ({ readonly kind: "unpublished" } & DocumentWrite);

export function applyingDocument(state: Presentation): boolean {
	const phase = state.reservation?.phase;
	return phase === "applying-document" || phase === "interrupted-document";
}

// A host may apply only part of a write. A later update or session cleanup
// must remove any attributes and individual classes from either page.
export function managedDocumentAttrs(write: DocumentWrite): DocumentAttrs {
	function names(section: keyof DocumentAttrs) {
		const previous = write.previous[section];
		const next = write.next[section];
		const merged = { ...previous, ...next };
		const classAttr = DOCUMENT_PROTOCOL.attrs.class;
		if (
			previous[classAttr] !== undefined &&
			next[classAttr] !== undefined
		) {
			merged[classAttr] = [
				...new Set(
					[previous[classAttr], next[classAttr]]
						.join(" ")
						.split(/[\t\n\f\r ]+/u),
				),
			].join(" ");
		}
		return merged;
	}
	return { html: names("html"), head: names("head"), body: names("body") };
}

/** A reservation guards the reentrant host work between planning a document
 * and publishing its frame. Only publication advances the visible revision. */
export type Presentation = {
	readonly documentOwnership: DocumentOwnership;
	readonly visible: number;
	readonly pending: ReadonlyMap<number, Confirmation>;
	readonly acknowledged: number;
	readonly scroll: "absent" | "pending" | "applied";
	readonly reservation:
		| {
				readonly owner: symbol;
				readonly source: FrameSource;
				readonly phase:
					| "planning"
					| "writing-history"
					| "interrupted-history"
					| "history-written"
					| "interrupted-publication"
					| "applying-document"
					| "interrupted-document"
					| "recovering-document";
		  }
		| undefined;
};

export const INITIAL_PRESENTATION: Presentation = {
	visible: 0,
	documentOwnership: { kind: "mounted" },
	pending: new Map(),
	acknowledged: 0,
	scroll: "absent",
	reservation: undefined,
};

export type PresentationEvent =
	| {
			readonly kind: "reserve";
			readonly owner: symbol;
			readonly source: FrameSource;
	  }
	| { readonly kind: "write-history"; readonly owner: symbol }
	| {
			readonly kind: "history-written";
			readonly owner: symbol;
			readonly departure: number;
			readonly documentUpdate?: DocumentWrite | undefined;
	  }
	| { readonly kind: "invalidate" }
	| { readonly kind: "abandon"; readonly owner: symbol }
	| {
			readonly kind: "confirmation-failed";
			readonly owner: symbol;
			readonly revision: number;
			readonly source: FrameSource;
	  }
	| {
			readonly kind: "document-recovery";
			readonly owner: symbol;
			readonly outcome: "accepted" | "refused";
	  }
	| {
			readonly kind: "publish";
			readonly owner: symbol;
			readonly releaseDeparting: (() => void) | undefined;
			readonly scroll: "new" | "transfer" | "none";
	  }
	| {
			readonly kind: "observe" | "withdraw";
			readonly revision: number;
			readonly waiter: ConfirmationWaiter;
	  }
	| { readonly kind: "acknowledge"; readonly revision: number }
	| { readonly kind: "apply-scroll"; readonly revision: number };

export type PresentationDecision =
	| { readonly kind: "ignored" }
	| { readonly kind: "reserved" | "observed" }
	| { readonly kind: "write-history" }
	| { readonly kind: "defer-retirement" }
	| { readonly kind: "recover-history" }
	| { readonly kind: "reload-document"; readonly historyWritten: boolean }
	| { readonly kind: "retire-document" }
	| { readonly kind: "retire-mounted" }
	| { readonly kind: "history-written" }
	| { readonly kind: "abandoned"; readonly historyWritten: boolean }
	| {
			readonly kind: "published";
			readonly render: "preserve" | "replace";
			readonly revision: number;
			readonly transferScroll: boolean;
	  }
	| {
			readonly kind: "release";
			readonly confirmed: ReadonlyArray<Confirmation>;
	  }
	| { readonly kind: "apply-scroll" };

/** A host write must return before another frame can change history or the document. */
export function hostCommitInProgress(state: Presentation): boolean {
	return (
		state.reservation !== undefined &&
		state.reservation.phase !== "planning"
	);
}

export function decidePresentation(
	state: Presentation,
	event: PresentationEvent,
): { readonly state: Presentation; readonly decision: PresentationDecision } {
	switch (event.kind) {
		case "reserve":
			if (hostCommitInProgress(state)) {
				break;
			}
			return {
				state: {
					...state,
					reservation: {
						owner: event.owner,
						source: event.source,
						phase: "planning",
					},
				},
				decision: { kind: "reserved" },
			};
		case "invalidate": {
			const reservation = state.reservation;
			if (
				reservation === undefined ||
				reservation.phase === "recovering-document"
			) {
				break;
			}
			if (reservation.phase === "planning") {
				return {
					state: { ...state, reservation: undefined },
					decision: { kind: "abandoned", historyWritten: false },
				};
			}
			// The host may already have moved. Deny publication immediately,
			// but settle cancellation or restart only against the actual result.
			const phase =
				reservation.phase === "writing-history" ||
				reservation.phase === "interrupted-history"
					? "interrupted-history"
					: reservation.phase === "history-written" ||
						  reservation.phase === "interrupted-publication"
						? "interrupted-publication"
						: "interrupted-document";
			return {
				state: { ...state, reservation: { ...reservation, phase } },
				decision: { kind: "defer-retirement" },
			};
		}
		case "write-history":
			if (
				state.reservation?.owner === event.owner &&
				state.reservation.phase === "planning"
			) {
				return {
					state: {
						...state,
						reservation: {
							...state.reservation,
							phase: "writing-history",
						},
					},
					decision: { kind: "write-history" },
				};
			}
			break;
		case "history-written":
			if (state.reservation?.owner !== event.owner) {
				// A successor already owns the navigation, but the host write
				// remains unsettled until some frame replaces the departure.
				if (state.visible === event.departure) {
					return { state, decision: { kind: "recover-history" } };
				}
				break;
			}
			if (state.reservation.phase === "interrupted-history") {
				return {
					state: { ...state, reservation: undefined },
					decision: { kind: "recover-history" },
				};
			}
			if (state.reservation.phase === "writing-history") {
				return {
					state: {
						...state,
						documentOwnership:
							event.documentUpdate === undefined ||
							(event.documentUpdate.stylesheetsOnly &&
								state.documentOwnership.kind === "mounted")
								? state.documentOwnership
								: {
										kind: "unpublished",
										...event.documentUpdate,
									},
						reservation: {
							...state.reservation,
							phase:
								event.documentUpdate !== undefined
									? "applying-document"
									: "history-written",
						},
					},
					decision: { kind: "history-written" },
				};
			}
			break;
		case "abandon": {
			const reservation = state.reservation;
			if (
				reservation?.owner !== event.owner ||
				reservation.phase === "recovering-document"
			) {
				break;
			}
			const applied =
				reservation.phase === "applying-document" ||
				reservation.phase === "interrupted-document";
			const historyWritten =
				reservation.phase === "history-written" ||
				reservation.phase === "interrupted-publication" ||
				applied;
			// A background writer owns no history movement to roll back. Once
			// document application began it must recover even if its read was
			// retired inside the host call. Keep later writers out until the
			// host returns the actual outcome of requesting a fresh document.
			// A failed view also cannot stay mounted if the host refuses the
			// stylesheet plan that would remove it.
			const invalidView =
				reservation.phase === "planning" &&
				reservation.source.kind === "current" &&
				(reservation.source.update.kind === "retire-view" ||
					reservation.source.update.kind === "retire-error-styles");
			if (
				invalidView ||
				(applied &&
					(reservation.source.kind === "current" ||
						reservation.source.kind === "refresh" ||
						reservation.source.kind === "reconciliation"))
			) {
				return {
					state: {
						...state,
						reservation: {
							...reservation,
							phase: "recovering-document",
						},
					},
					decision: { kind: "reload-document", historyWritten },
				};
			}
			return {
				state: { ...state, reservation: undefined },
				decision: { kind: "abandoned", historyWritten },
			};
		}
		case "confirmation-failed":
			// A synchronous confirmation error invalidates this navigation.
			// A later publication has already taken responsibility for the UI.
			if (
				state.visible !== event.revision ||
				hostCommitInProgress(state) ||
				event.source.kind === "boot" ||
				event.source.kind === "current" ||
				event.source.kind === "reconciliation"
			) {
				break;
			}
			return {
				state: {
					...state,
					reservation: {
						owner: event.owner,
						source: event.source,
						phase: "recovering-document",
					},
				},
				decision: { kind: "reload-document", historyWritten: true },
			};
		case "document-recovery":
			if (
				state.reservation?.owner !== event.owner ||
				state.reservation.phase !== "recovering-document"
			) {
				break;
			}
			return {
				state: { ...state, reservation: undefined },
				decision:
					event.outcome === "accepted"
						? { kind: "retire-document" }
						: { kind: "retire-mounted" },
			};
		case "publish": {
			if (
				state.reservation?.owner !== event.owner ||
				(state.reservation.phase !== "history-written" &&
					state.reservation.phase !== "applying-document")
			) {
				break;
			}
			const transferScroll =
				event.scroll === "transfer" && state.scroll === "pending";
			const { source } = state.reservation;
			const documentOwnership =
				state.reservation.phase === "applying-document" &&
				state.documentOwnership.kind === "unpublished" &&
				!state.documentOwnership.stylesheetsOnly
					? ({ kind: "mounted" } as const)
					: state.documentOwnership;
			// Removing CSS from an error boundary leaves the mounted fallback
			// intact. Its renderer acknowledgment and scroll still belong to
			// the same revision, as do edits to future asset references.
			if (
				source.kind === "current" &&
				(source.update.kind === "retire-error-styles" ||
					source.update.kind === "asset-metadata")
			) {
				return {
					state: {
						...state,
						documentOwnership,
						reservation: undefined,
					},
					decision: {
						kind: "published",
						render: "preserve",
						revision: state.visible,
						transferScroll: true,
					},
				};
			}
			const revision = state.visible + 1;
			const pending = new Map(state.pending);
			if (event.releaseDeparting !== undefined) {
				pending.set(revision, {
					waiters: pending.get(revision)?.waiters ?? new Set(),
					releaseDeparting: event.releaseDeparting,
				});
			}
			return {
				state: {
					...state,
					visible: revision,
					documentOwnership,
					pending,
					reservation: undefined,
					scroll:
						event.scroll === "new" || transferScroll
							? "pending"
							: "absent",
				},
				decision: {
					kind: "published",
					render: "replace",
					revision,
					transferScroll,
				},
			};
		}
		case "observe":
		case "withdraw": {
			if (event.revision <= state.acknowledged) {
				break;
			}
			const pending = new Map(state.pending);
			const target = pending.get(event.revision);
			const waiters = new Set(target?.waiters);
			if (event.kind === "observe") {
				waiters.add(event.waiter);
			} else if (!waiters.delete(event.waiter)) {
				break;
			}
			if (!waiters.size && target?.releaseDeparting === undefined) {
				pending.delete(event.revision);
			} else {
				pending.set(event.revision, {
					waiters,
					releaseDeparting: target?.releaseDeparting,
				});
			}
			return {
				state: { ...state, pending },
				decision: { kind: "observed" },
			};
		}
		case "acknowledge":
			if (
				Number.isSafeInteger(event.revision) &&
				event.revision <= state.visible &&
				event.revision > state.acknowledged
			) {
				const pending = new Map(state.pending);
				const confirmed = [...pending.keys()]
					.filter((revision) => revision <= event.revision)
					.sort((left, right) => left - right)
					.map((revision) => {
						const target = pending.get(revision)!;
						pending.delete(revision);
						return target;
					});
				return {
					state: { ...state, pending, acknowledged: event.revision },
					decision: { kind: "release", confirmed },
				};
			}
			break;
		case "apply-scroll":
			if (
				state.scroll === "pending" &&
				state.visible === event.revision &&
				state.acknowledged === event.revision
			) {
				return {
					state: { ...state, scroll: "applied" },
					decision: { kind: "apply-scroll" },
				};
			}
	}
	return { state, decision: { kind: "ignored" } };
}
