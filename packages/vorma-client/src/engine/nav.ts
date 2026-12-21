import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { checkOnlyClientOnlySearchChanged } from "../protocol/search.ts";
import {
	awaitCandidate,
	checkNavIdle,
	getActiveCandidate,
	getNavRead,
	getNavPlan,
	navOwner,
	prepareNavRetirement,
} from "./candidate-slot.ts";
import type { CommitFailure } from "./commit.ts";
import {
	applyScrollAndFocus,
	commitFrame,
	withClientOnlySearch,
} from "./commit.ts";
import type { CommittedFrame } from "./core-state.ts";
import type {
	Candidate,
	CandidateRole,
	ClientCtx,
	NavExit,
	NavIntent,
	NavPlan,
} from "./ctx.ts";
import { NavError, RevalidationError } from "./errors.ts";
import { markNavErrorReported, reportFailure } from "./events.ts";
import { getRefreshRun } from "./freshness.ts";
import {
	mountedEntry,
	sameHistoryEntry,
	canKeepHistoryEntry,
	sameClientLoaderLocation,
} from "./history.ts";
import type {
	CancelTraversalResult,
	HostDocumentLoadResult,
	HostHistoryEntry,
	HostHistoryFailure,
	HostScrollTarget,
	HostUnsettledTraversal,
} from "./host.ts";
import { historyRefusal, preparePageAssets, runHostEffect } from "./host.ts";
import type { ImmediateTransitionPlan } from "./immediate-packs.ts";
import {
	startImmediateReconciliation,
	syncInvalidatedLayers,
} from "./immediate-reconciliation.ts";
import { retainLayerResources } from "./layer-resources.ts";
import {
	readUnsettledTraversal,
	selectNavSource,
	selectCommitReason,
	selectHistoryEntryWrite,
	selectDocumentLoad,
} from "./navigation-history.ts";
import {
	readNavigationBaseHref,
	requestDocumentLoad,
	recallEntryScroll,
	rememberDepartureScroll,
} from "./navigation-host.ts";
import { decideNavStart } from "./navigation-intent.ts";
import type {
	IntentDecision,
	NavStart,
	NavRequest,
	NavigationIntent,
} from "./navigation-intent.ts";
import {
	checkHasBeforeLeaveHooks,
	checkHasPageCommitInterceptors,
	previewPage,
	runBeforeLeaveHooks,
	runPageCommit,
} from "./page-commit.ts";
import type {
	Preparation,
	PreparationOutcome,
	PreparedPage,
} from "./prepare.ts";
import { rerunClientLoaders, startPreparation } from "./prepare.ts";
import { hostCommitInProgress } from "./presentation.ts";
import type { FrameSource } from "./presentation.ts";
import {
	getMountedDeparture,
	abandonActiveRevalidation,
	retireDocumentReads,
	reloadDocument,
	startAttemptNow,
} from "./revalidation.ts";
import {
	findFreshDestinationOutputs,
	holdExistingPrefetch,
	recordBuildSkewAndRetire,
	retainCommittedFrameOutputs,
	beginRouteCacheWrite,
	consumeDestination,
	takePrefetchForNav,
} from "./route-cache.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState, publishPageState } from "./state.ts";
import {
	checkAllowedNavProtocol,
	checkNavigableOrigin,
	readDestination,
	resolveHttpRedirectUrl,
} from "./targets.ts";
import { installClientEvent } from "./transitions.ts";
import type { ClientDecisions, Retired } from "./transitions.ts";
import type { NavResult } from "./types.ts";

/*
Only the active candidate can commit. Install its successor before closing
the old candidate. A document handoff retains any unsettled traversal in
the navigation state. The host controls physical history movement.
*/

const REDIRECT_LIMIT = 20;

/** A navigation that `navigate`, URL synchronization, or a redirect starts. */
export type NavInput = NavIntent & {
	/** Select a replacement operation only after the client accepts the intent. */
	readonly interceptFn?:
		| (() => Effect.Effect<NavResult, NavError> | undefined)
		| undefined;
	readonly replace: boolean;
	readonly source: "navigate" | "redirect";
	readonly read: "shared" | "own";
};

type CandidateEnd =
	| {
			readonly kind: "committed";
			readonly frame: CommittedFrame;
			readonly prepared: PreparedPage;
			readonly immediatePlan: ImmediateTransitionPlan | undefined;
			readonly skipWorkIndicator: boolean;
	  }
	| { readonly kind: "superseded" }
	| { readonly kind: "cancelled" }
	| {
			readonly kind: "document-nav";
			readonly href: string;
			readonly buildSkew: boolean;
	  }
	| ({
			readonly kind: "failure";
			readonly stage: "request" | "modules" | "commit";
	  } & HostHistoryFailure)
	| {
			readonly kind: "failure";
			readonly stage: "document";
			readonly historyWritten: boolean;
			readonly cause: unknown;
	  };

function replaceFrameEntry(
	frame: CommittedFrame,
	entry: HostHistoryEntry,
): CommittedFrame {
	return {
		...frame,
		entryKey: entry.entryKey,
		historyStateRevision: entry.stateRevision,
		entryPosition: entry.position,
		entryNavigationIndex: entry.navigationIndex,
	};
}

function restoreInterruptedHistory(
	ctx: ClientCtx,
	movement: HostUnsettledTraversal,
): CancelTraversalResult {
	const restored = Result.try(() => ctx.host.cancelTraversal(movement));
	return Result.isSuccess(restored)
		? restored.success
		: { kind: "failed", cause: restored.failure };
}

function recordInterruptedEntry(
	ctx: ClientCtx,
	input: {
		readonly owner: symbol;
		readonly frame: CommittedFrame;
		readonly failure: CommitFailure;
	},
): void {
	const { failure, owner, frame } = input;
	if (failure.stage === "commit" || failure.interruptedEntry === undefined) {
		return;
	}
	const slot = installClientEvent(ctx, {
		kind: "navigation",
		event: {
			kind: "written",
			owner,
			departed: mountedEntry(frame),
			arrived: failure.interruptedEntry,
		},
	});
	if (
		failure.stage === "superseded" &&
		slot.kind === "running" &&
		slot.candidate.owner === owner &&
		slot.read.kind === "invalidated"
	) {
		resumeIntent(ctx);
		retirePendingNavRead(ctx, slot.read)?.();
	}
}

// Starting candidates

function createCandidate(
	ctx: ClientCtx,
	input: {
		readonly intent: NavIntent;
		readonly waiter: Deferred.Deferred<NavResult, NavError> | undefined;
		readonly preparation: Preparation | undefined;
	},
): Candidate {
	const candidate: Candidate = {
		scope: Scope.forkUnsafe(ctx.scope, "sequential"),
		generation: ctx.generation,
		owner: Symbol(),
		preparation:
			input.preparation === undefined
				? { kind: "vacant" }
				: { kind: "owned", preparation: input.preparation },
		completion: { kind: "pending", waiter: input.waiter },
	};
	addSyncFinalizer(candidate.scope, () => {
		const preparation = takePreparation(candidate);
		if (preparation !== undefined) {
			closeScope(preparation.scope);
		}
	});
	// Hold any existing prefetch for this destination across pre-flight
	// `beforeLeave` guards so that releasing link hover intent on click does
	// not discard a ready prefetch before navigation takes ownership of it.
	if (input.preparation === undefined) {
		const releaseExistingPrefetch = holdExistingPrefetch(
			ctx,
			readDestination(new URL(input.intent.href)),
		);
		if (releaseExistingPrefetch !== undefined) {
			addSyncFinalizer(candidate.scope, releaseExistingPrefetch);
		}
	}
	return candidate;
}

/**
 * Puts a navigation candidate in the slot, replaces any prior navigation
 * candidate, cancels any active revalidation, and transfers any running
 * freshness attempt to the navigation.
 */
function activateCandidate(
	ctx: ClientCtx,
	input: NavPlan & {
		readonly waiter: Deferred.Deferred<NavResult, NavError> | undefined;
		readonly preparation: Preparation | undefined;
	},
): void {
	const candidate = createCandidate(ctx, input);
	const refresh = getRefreshRun(ctx.decisions.freshness);
	const previous = getActiveCandidate(ctx);
	const slot = installClientEvent(ctx, {
		kind: "navigation",
		event: {
			kind: "activate",
			candidate,
			adopt: candidate.preparation.kind === "owned",
			plan: { role: input.role, intent: input.intent },
		},
	});
	if (slot.kind !== "running" || slot.candidate !== candidate) {
		endCandidate(candidate, Exit.interrupt());
		return;
	}
	if (refresh !== undefined) {
		closeScope(refresh.scope);
	}
	syncInvalidatedLayers(ctx);
	publishPageState(ctx);
	if (previous !== undefined) {
		endSuperseded(previous);
	}
	if (getActiveCandidate(ctx) === candidate) {
		startCandidate(ctx, candidate);
	}
}

/** Closes a candidate that a successor replaced. Its callers receive `superseded`. */
function endSuperseded(candidate: Candidate): void {
	endCandidate(candidate, Exit.succeed({ kind: "superseded" }));
}

function endCandidate(candidate: Candidate, exit: NavExit): void {
	const completion = candidate.completion;
	if (completion.kind === "ended") {
		return;
	}
	candidate.completion = { kind: "ended", exit };
	closeScope(candidate.scope);
	if (completion.waiter !== undefined) {
		Deferred.doneUnsafe(completion.waiter, exit);
	}
}

/** Install the successor and its movement before any superseded scope or
 * public state observer can synchronously initiate a further navigation. */
function replaceSlot(
	ctx: ClientCtx,
	event:
		| { readonly kind: "restored" }
		| {
				readonly kind: "departing";
				readonly owner: symbol;
				readonly plan: NavPlan;
		  }
		| {
				readonly kind: "direct";
				readonly owner: symbol;
				readonly plan: NavPlan;
				readonly source: Extract<
					FrameSource,
					{ kind: "local" | "immediate" }
				>;
		  },
): void {
	const previous = getActiveCandidate(ctx);
	const slot = installClientEvent(ctx, { kind: "navigation", event });
	if (slot.kind === "running") {
		return;
	}
	// A synchronous write needs no separate pending notification unless
	// it replaces a target that observers can already see.
	if (getCoreState(ctx).nav !== undefined) {
		publishPageState(
			ctx,
			event.kind === "restored"
				? { beforeNotifyFn: () => syncInvalidatedLayers(ctx) }
				: {},
		);
	}
	if (previous !== undefined) {
		endSuperseded(previous);
	}
	if (event.kind === "restored") {
		resumePageWork(ctx);
	}
}

function notifyNavStart(ctx: ClientCtx, syncOwner?: symbol): void {
	for (const listener of Array.from(ctx.navStartListeners)) {
		listener(syncOwner);
	}
}

// Targets and scroll

function checkSameDestination(input: {
	readonly left: URL;
	readonly right: URL;
}): boolean {
	return readDestination(input.left) === readDestination(input.right);
}

function decideScrollIntent(input: {
	readonly intent: NavIntent;
	readonly url: URL;
	readonly restoreScroll: HostScrollTarget | undefined;
	readonly isNewDestination: boolean;
	readonly preserveScrollByDefault?: boolean;
}): HostScrollTarget | undefined {
	const { intent, url } = input;
	if (input.restoreScroll !== undefined) {
		return input.restoreScroll;
	}
	if (url.hash !== "" && intent.scrollToHash !== false) {
		return {
			hash: url.hash,
			scrollToTopIfMissing:
				input.isNewDestination && intent.scrollToTop !== false,
		};
	}
	if (input.preserveScrollByDefault) {
		return intent.scrollToTop === true ? { x: 0, y: 0 } : undefined;
	}
	return intent.scrollToTop === false ? undefined : { x: 0, y: 0 };
}

function withdrawIntent(
	ctx: ClientCtx,
	intent: Extract<NavigationIntent, { kind: "deferred" }>,
	exit: NavExit,
): void {
	const decision = installClientEvent(ctx, {
		kind: "intent",
		action: "withdraw",
		owner: intent.owner,
	});
	if (decision.kind === "withdrawn") {
		Deferred.doneUnsafe(intent.dispatch, Effect.succeed(exit));
	}
}

/** A new sync target can withdraw its own pending navigation before its debounce expires. */
export function cancelSyncNav(ctx: ClientCtx, owner: symbol): void {
	const intent = ctx.decisions.navigationIntent;
	const candidate = getActiveCandidate(ctx);
	if (
		intent.kind === "deferred" &&
		intent.request.kind === "link" &&
		intent.request.input.syncOwner === owner
	) {
		withdrawIntent(ctx, intent, Exit.succeed({ kind: "cancelled" }));
	}
	if (
		candidate !== undefined &&
		getNavPlan(ctx, candidate)?.intent.syncOwner === owner &&
		candidate.completion.kind === "pending"
	) {
		requestReadRetirement(ctx, "cancel");
	}
}

// Navigating

/**
 * Eagerly starts or joins a navigation and returns an Effect that awaits its
 * outcome. A navigation to the committed destination (or one that changes only
 * explicitly declared client-only query parameters, unless
 * `forceServerPreparation` is true) commits synchronously without a server
 * round trip.
 */
export function startNav(
	ctx: ClientCtx,
	input: NavInput,
	previousIntent = ctx.decisions.navigationIntent,
): Effect.Effect<NavResult, NavError> {
	const coreState = getCoreState(ctx);
	const lifecycle = coreState.lifecycle;
	const frame = coreState.frame;
	if (lifecycle !== "ready" || frame === undefined) {
		return Effect.interrupt;
	}
	const base = readNavigationBaseHref(ctx);
	if (Result.isFailure(base)) {
		return Effect.fail(base.failure);
	}
	const baseHref = base.success;
	const parsed = Result.try(() => new URL(input.href, baseHref));
	if (Result.isFailure(parsed)) {
		const msg = `The href ${JSON.stringify(input.href)} is not a URL.`;
		return Effect.fail(
			new NavError({ stage: "target", msg, cause: parsed.failure }),
		);
	}
	const url = parsed.success;
	if (!checkAllowedNavProtocol(url)) {
		const msg = `navigate does not accept a ${url.protocol} URL.`;
		return Effect.fail(
			new NavError({ stage: "target", msg, cause: new Error(msg) }),
		);
	}
	const enteringApplication = checkNavigableOrigin(url, baseHref);
	const cloned = Result.try(() =>
		enteringApplication ? structuredClone(input.historyState) : undefined,
	);
	if (Result.isFailure(cloned)) {
		const msg =
			getErrorMsg(cloned.failure) ??
			"The history state cannot be cloned.";
		return Effect.fail(
			new NavError({
				stage: "history-state",
				msg,
				cause: cloned.failure,
			}),
		);
	}
	const validated: NavInput = {
		...input,
		href: url.href,
		historyState: cloned.success,
	};
	return submitIntent(
		ctx,
		{ kind: "link", input: validated, enteringApplication },
		previousIntent,
	);
}

/** A traversal reports the actual arrival, including an unexpected return.
 * Only links need to wait for a pending physical history movement. */
function readReturnStatus(
	ctx: ClientCtx,
	request: NavRequest,
): Result.Result<boolean, NavError> {
	if (request.kind === "traversal") {
		return Result.succeed(false);
	}
	const status = Result.try(() => ctx.host.checkReturningHistory());
	return Result.isSuccess(status)
		? Result.succeed(status.success)
		: Result.fail(
				new NavError({
					stage: "commit",
					msg: "The host could not determine whether history is returning.",
					cause: status.failure,
				}),
			);
}

function submitIntent(
	ctx: ClientCtx,
	request: NavRequest,
	previous: NavigationIntent,
): Effect.Effect<NavResult, NavError> {
	const status = readReturnStatus(ctx, request);
	if (Result.isFailure(status)) {
		return Effect.fail(status.failure);
	}
	const owner = Symbol();
	const dispatch = Deferred.makeUnsafe<Effect.Effect<NavResult, NavError>>();
	const decision = installClientEvent(ctx, {
		kind: "intent",
		action: "submit",
		owner,
		previous,
		request,
		dispatch,
		returningHistory: status.success,
	});
	if (decision.kind === "superseded") {
		return Effect.succeed({ kind: "superseded" });
	}
	if (decision.kind === "disposed") {
		return Effect.interrupt;
	}
	if (previous.kind === "deferred") {
		Deferred.doneUnsafe(
			previous.dispatch,
			Effect.succeed(Exit.succeed({ kind: "superseded" })),
		);
	}
	if (decision.kind === "defer") {
		// A queued navigation already supersedes older URL timers.
		notifyNavStart(
			ctx,
			request.kind === "link" ? request.input.syncOwner : undefined,
		);
		const pending = ctx.decisions.navigationIntent;
		if (pending.kind === "deferred" && pending.owner === owner) {
			interruptWriter(ctx, decision);
		}
		return Effect.flatten(Deferred.await(dispatch));
	}
	return runIntent(ctx, decision);
}

function interruptWriter(
	ctx: ClientCtx,
	decision: Extract<IntentDecision, { kind: "defer" }>,
): void {
	const candidate = getActiveCandidate(ctx);
	if (
		candidate !== undefined &&
		candidate.owner === decision.interruptWriter
	) {
		finishCandidate(ctx, candidate, { kind: "superseded" });
	}
}

/** Resume work only after the host movement and the corresponding frame
 * have settled. Each call can synchronously change the next decision. */
export function resumePageWork(ctx: ClientCtx): void {
	resumeIntent(ctx);
	if (
		ctx.decisions.lifecycle !== "ready" ||
		hostCommitInProgress(ctx.decisions.presentation)
	) {
		return;
	}
	if (ctx.decisions.retiredMountedRead !== undefined) {
		syncInvalidatedLayers(ctx);
	}
	startAttemptNow(ctx);
}

function resumeIntent(ctx: ClientCtx): void {
	const pending = ctx.decisions.navigationIntent;
	if (pending.kind !== "deferred") {
		return;
	}
	const status = readReturnStatus(ctx, pending.request);
	if (Result.isFailure(status)) {
		withdrawIntent(ctx, pending, Exit.fail(status.failure));
		return;
	}
	const decision = installClientEvent(ctx, {
		kind: "intent",
		action: "resume",
		owner: pending.owner,
		returningHistory: status.success,
	});
	if (decision.kind === "defer") {
		interruptWriter(ctx, decision);
		return;
	}
	Deferred.doneUnsafe(
		pending.dispatch,
		Effect.succeed(runIntent(ctx, decision)),
	);
}

function runIntent(
	ctx: ClientCtx,
	decision: IntentDecision,
): Effect.Effect<NavResult, NavError> {
	switch (decision.kind) {
		case "disposed":
			return Effect.interrupt;
		case "defer":
		case "withdrawn":
		case "superseded":
			return Effect.succeed({ kind: "superseded" });
		case "start":
			break;
	}
	const { request, owner } = decision;
	const current = ctx.decisions.navigationIntent;
	if (current.kind !== "accepted" || current.owner !== owner) {
		return Effect.succeed({ kind: "superseded" });
	}
	const frame = getCoreState(ctx).frame;
	if (frame === undefined) {
		return Effect.interrupt;
	}
	if (request.kind === "traversal") {
		return beginTraversal(ctx, owner);
	}
	const { replace, read, source, interceptFn, ...intent } = request.input;
	if (interceptFn !== undefined) {
		const intercepted = interceptFn();
		if (
			intercepted !== undefined &&
			ctx.decisions.navigationIntent === current
		) {
			notifyNavStart(ctx, intent.syncOwner);
		}
		// Selecting the operation or notifying a synchronizer can retire it.
		if (ctx.decisions.lifecycle !== "ready") {
			return Effect.interrupt;
		}
		if (ctx.decisions.navigationIntent !== current) {
			return Effect.succeed({ kind: "superseded" });
		}
		if (intercepted !== undefined) {
			return intercepted;
		}
	}
	let inherited: HostUnsettledTraversal | undefined;
	const slot = ctx.decisions.navigation;
	if (
		slot.kind === "unrestored" &&
		(slot.traversal === undefined || !("arrived" in slot.traversal))
	) {
		// The host could not identify the last arrival. A link can still
		// fail or be cancelled, so establish its rollback target first.
		const position = runHostEffect(() => ctx.host.readHistoryEntry());
		if (ctx.decisions.navigationIntent !== current) {
			return Effect.succeed({ kind: "superseded" });
		}
		if (Result.isFailure(position)) {
			return Effect.fail(
				new NavError({
					stage: "commit",
					msg: "The host could not read the current history entry.",
					cause: position.failure,
				}),
			);
		}
		const departed = mountedEntry(frame);
		if (
			!sameHistoryEntry({
				expected: departed,
				observed: position.success,
			})
		) {
			const write = slot.traversal;
			const arrived = position.success;
			if (
				write !== undefined &&
				(write.entryKey !== arrived.entryKey ||
					write.href !== arrived.href ||
					write.position.epoch !== arrived.position?.epoch ||
					write.position.index !== arrived.position.index)
			) {
				const msg =
					"The host history entry differs from the unverified write.";
				return Effect.fail(
					new NavError({
						stage: "commit",
						msg,
						cause: new Error(msg),
					}),
				);
			}
			inherited = { departed, arrived, placement: write?.placement };
		}
	}
	return executeStart(ctx, {
		owner,
		frame,
		intent,
		read,
		role: {
			kind: replace ? "replace" : "push",
			source,
			inherited,
		},
		enteringApplication: request.enteringApplication,
		url: new URL(intent.href),
	});
}

function executeStart(
	ctx: ClientCtx,
	input: NavStart,
): Effect.Effect<NavResult, NavError> {
	const { owner, url, frame, intent, role } = input;
	const start = decideNavStart(ctx.decisions, input, {
		canShare: getActiveCandidate(ctx)?.generation === ctx.generation,
		pack: checkHasBeforeLeaveHooks(ctx) ? "ineligible" : "unchecked",
	});
	const pack =
		start.kind === "inspect-pack"
			? ctx.immediatePacks.matchImmediateTransition(ctx, {
					frame,
					url,
					historyState: intent.historyState,
					forceServerPreparation:
						intent.forceServerPreparation === true,
				})
			: undefined;
	const selection =
		pack?.kind === "immediate" &&
		!checkHasPageCommitInterceptors(ctx, pack.plan.prepared)
			? pack
			: undefined;
	const active = getActiveCandidate(ctx);
	const action =
		start.kind === "inspect-pack"
			? decideNavStart(ctx.decisions, input, {
					canShare: active?.generation === ctx.generation,
					pack: selection === undefined ? "ineligible" : "available",
				})
			: start;
	if (
		role.kind !== "traversal" &&
		action.kind !== "join" &&
		action.kind !== "superseded"
	) {
		notifyNavStart(ctx, intent.syncOwner);
		const accepted = ctx.decisions.navigationIntent;
		if (accepted.kind !== "accepted" || accepted.owner !== owner) {
			return Effect.succeed({ kind: "superseded" });
		}
	}
	switch (action.kind) {
		case "superseded":
			return Effect.succeed({ kind: "superseded" });
		case "depart": {
			replaceSlot(ctx, {
				kind: "departing",
				owner,
				plan: { intent, role },
			});
			const end = leaveDocumentForPlan(ctx, { owner, buildSkew: false });
			const exit = toNavExit(end);
			settleNavigation(ctx, { owner, end, exit });
			return exit;
		}
		case "local":
			return commitToCommittedDestination(ctx, {
				request: owner,
				url,
				role,
				intent,
				cancelRevalidation: action.cancelRevalidation,
			});
		case "join": {
			if (active === undefined) {
				return Effect.die(new Error("Missing active navigation."));
			}
			const outcome = awaitCandidate(active);
			installClientEvent(ctx, {
				kind: "navigation",
				event: { kind: "join", owner: active.owner, intent },
			});
			// The listener can close the previous synchronizer immediately.
			notifyNavStart(ctx, intent.syncOwner);
			publishPageState(ctx);
			return outcome;
		}
		case "immediate":
		case "prepare": {
			if (action.kind === "immediate" && selection?.checkCurrentFn()) {
				return commitImmediateTransitionNow(ctx, {
					url,
					role,
					intent,
					plan: selection.plan,
				});
			}
			const waiter = Deferred.makeUnsafe<NavResult, NavError>();
			const preparation =
				action.kind === "prepare" &&
				action.adopt &&
				active !== undefined &&
				getActiveCandidate(ctx) === active
					? takePreparation(active)
					: undefined;
			activateCandidate(ctx, {
				role,
				intent:
					action.kind === "immediate"
						? { ...intent, forceServerPreparation: true }
						: intent,
				waiter,
				preparation,
			});
			return Deferred.await(waiter);
		}
		case "inspect-pack":
			return Effect.die(
				new Error("A pack selection must resolve its lookup."),
			);
	}
}

function takePreparation(candidate: Candidate): Preparation | undefined {
	const ownership = candidate.preparation;
	candidate.preparation = { kind: "vacant" };
	return ownership.kind === "owned" ? ownership.preparation : undefined;
}

function failDirectCommit(
	ctx: ClientCtx,
	input: {
		readonly owner: symbol;
		readonly frame: CommittedFrame;
		readonly failure: CommitFailure;
	},
): NavExit {
	const { owner, failure } = input;
	recordInterruptedEntry(ctx, input);
	const slot = ctx.decisions.navigation;
	const end: Exclude<CandidateEnd, { kind: "committed" }> =
		failure.stage === "superseded"
			? {
					kind:
						slot.kind === "direct" &&
						slot.owner === owner &&
						readUnsettledTraversal(slot.plan.role) !== undefined
							? "cancelled"
							: "superseded",
				}
			: { kind: "failure", ...failure };
	const exit = toNavExit(end);
	settleNavigation(ctx, { owner, end, exit });
	return exit;
}

function interruptDirectNavigation(ctx: ClientCtx, owner: symbol): NavExit {
	const end = { kind: "superseded" } as const;
	const exit = toNavExit(end);
	settleNavigation(ctx, { owner, end, exit });
	return exit;
}

function commitToCommittedDestination(
	ctx: ClientCtx,
	input: {
		readonly request: symbol;
		readonly url: URL;
		readonly intent: NavIntent;
		readonly role: Extract<
			CandidateRole,
			{ readonly kind: "push" | "replace" | "traversal" }
		>;
		readonly cancelRevalidation: boolean;
	},
): NavExit {
	const frame = getCoreState(ctx).frame;
	if (frame === undefined) {
		return Exit.interrupt();
	}
	const { url, intent, role } = input;
	const position =
		role.kind === "push" &&
		frame.entryKey !== undefined &&
		url.href === frame.href
			? runHostEffect(() => ctx.host.readHistoryEntry())
			: undefined;
	const currentUrl = new URL(frame.href);
	const isClientOnlySearchUpdate =
		!checkSameDestination({ left: url, right: currentUrl }) &&
		checkOnlyClientOnlySearchChanged({
			currentUrl,
			nextUrl: url,
			clientOnlySearchShapes: frame.clientOnlySearchShapes,
		});
	const isUnchanged =
		position !== undefined &&
		Result.isSuccess(position) &&
		canKeepHistoryEntry({
			frame,
			current: position.success,
			href: url.href,
			historyState: intent.historyState,
		});
	const accepted = ctx.decisions.navigationIntent;
	if (accepted.kind !== "accepted" || accepted.owner !== input.request) {
		return Exit.succeed({ kind: "superseded" });
	}
	// A speculative push would discard Forward if this is already the
	// mounted entry. Do not change history when its identity is unknown.
	if (position !== undefined && Result.isFailure(position)) {
		return Exit.fail(
			new NavError({
				stage: "commit",
				msg: "The host could not read the current history entry.",
				cause: position.failure,
			}),
		);
	}
	const source = { kind: "local", revision: frame.revision } as const;
	const owner = Symbol();
	replaceSlot(ctx, { kind: "direct", source, owner, plan: { intent, role } });
	if (ctx.decisions.presentation.reservation?.owner !== owner) {
		return interruptDirectNavigation(ctx, owner);
	}
	if (input.cancelRevalidation) {
		abandonActiveRevalidation(ctx);
	}
	if (isUnchanged) {
		const result = installClientEvent(ctx, {
			kind: "presentation",
			event: { kind: "abandon", owner },
		});
		if (result.kind !== "abandoned") {
			return interruptDirectNavigation(ctx, owner);
		}
		installClientEvent(ctx, {
			kind: "navigation",
			event: { kind: "vacate", owner },
		});
		const unchangedExit: NavExit = Exit.succeed({
			kind: "unchanged",
			href: frame.href,
		});
		publishPageState(ctx, {
			lastNavResult: unchangedExit,
			beforeNotifyFn: () => syncInvalidatedLayers(ctx),
		});
		const scrollIntent = decideScrollIntent({
			intent,
			url,
			restoreScroll: undefined,
			isNewDestination: false,
		});
		if (
			scrollIntent !== undefined &&
			ctx.decisions.navigationIntent === accepted &&
			getMountedDeparture(ctx, frame) !== undefined
		) {
			applyScrollAndFocus(ctx, {
				target: scrollIntent,
				moveFocus: false,
			});
		}
		resumePageWork(ctx);
		return unchangedExit;
	}
	if (role.kind !== "traversal" && frame.entryKey !== undefined) {
		rememberDepartureScroll(ctx, frame.entryKey);
	}
	const prepared = isClientOnlySearchUpdate
		? withClientOnlySearch(frame, url)
		: frame;
	const committed = commitFrame(ctx, {
		prepared,
		source,
		reservation: owner,
		href: intent.href,
		historyState: intent.historyState,
		reason: selectCommitReason(role),
		documentUpdate: "skip",
		historyEntry: selectHistoryEntryWrite(role),
		scrollIntent: decideScrollIntent({
			intent,
			url,
			restoreScroll:
				role.kind === "traversal" ? role.restoreScroll : undefined,
			isNewDestination: false,
			preserveScrollByDefault: isClientOnlySearchUpdate,
		}),
	});
	if (Result.isFailure(committed)) {
		return failDirectCommit(ctx, {
			failure: committed.failure,
			owner,
			frame,
		});
	}
	return Exit.succeed({ kind: "committed", href: committed.success.href });
}

/**
 * A resident pack has settled its styles and resolved the destination.
 * Without interceptors the page can commit before its loaders run.
 */
function commitImmediateTransitionNow(
	ctx: ClientCtx,
	input: {
		readonly url: URL;
		readonly intent: NavIntent;
		readonly role: Extract<
			CandidateRole,
			{ readonly kind: "push" | "replace" | "traversal" }
		>;
		readonly plan: ImmediateTransitionPlan;
	},
): NavExit {
	const frame = getCoreState(ctx).frame;
	if (frame === undefined) {
		return Exit.interrupt();
	}
	const { url, intent, role, plan } = input;
	const source = {
		kind: "immediate",
		revision: frame.revision,
		destination: readDestination(url),
		patterns: plan.prepared.records.map((record) => record.pattern),
	} as const;
	const owner = Symbol();
	const releaseWrite = beginRouteCacheWrite(ctx, plan.prepared.cacheWrite);
	const releaseLayers = retainLayerResources(plan.prepared.entries);
	replaceSlot(ctx, { kind: "direct", source, owner, plan: { intent, role } });
	if (ctx.decisions.presentation.reservation?.owner !== owner) {
		releaseWrite();
		releaseLayers();
		return interruptDirectNavigation(ctx, owner);
	}
	if (role.kind !== "traversal" && frame.entryKey !== undefined) {
		rememberDepartureScroll(ctx, frame.entryKey);
	}
	const committed = commitFrame(ctx, {
		prepared: plan.prepared,
		source,
		reservation: owner,
		href: intent.href,
		historyState: intent.historyState,
		reason: selectCommitReason(role),
		documentUpdate: "skip",
		historyEntry: selectHistoryEntryWrite(role),
		scrollIntent: decideScrollIntent({
			intent,
			url,
			restoreScroll:
				role.kind === "traversal" ? role.restoreScroll : undefined,
			isNewDestination: true,
		}),
	});
	if (Result.isFailure(committed)) {
		const failed = failDirectCommit(ctx, {
			failure: committed.failure,
			owner,
			frame,
		});
		releaseWrite();
		releaseLayers();
		return failed;
	}
	releaseWrite();
	releaseLayers();
	startImmediateReconciliation(ctx, {
		url,
		historyState: intent.historyState,
		skipWorkIndicator: intent.skipWorkIndicator,
		plan,
		committedFrame: committed.success,
	});
	return Exit.succeed({ kind: "committed", href: committed.success.href });
}

// Host history traversal

/** Handles a host history traversal (such as Back or Forward). */
export function handleTraversal(ctx: ClientCtx): void {
	const arrival = ctx.nextHistoryArrival;
	ctx.nextHistoryArrival = Deferred.makeUnsafe<void>();
	submitIntent(ctx, { kind: "traversal" }, ctx.decisions.navigationIntent);
	Deferred.doneUnsafe(arrival, Effect.void);
}

function beginTraversal(
	ctx: ClientCtx,
	request: symbol,
): Effect.Effect<NavResult, NavError> {
	const coreState = getCoreState(ctx);
	const frame = coreState.frame;
	if (coreState.lifecycle !== "ready" || frame === undefined) {
		return Effect.interrupt;
	}
	const position = runHostEffect(() => ctx.host.readHistoryEntry());
	const accepted = ctx.decisions.navigationIntent;
	if (accepted.kind !== "accepted" || accepted.owner !== request) {
		return Effect.succeed({ kind: "superseded" });
	}
	notifyNavStart(ctx);
	if (ctx.decisions.navigationIntent !== accepted) {
		return Effect.succeed({ kind: "superseded" });
	}
	if (Result.isFailure(position)) {
		// The browser has moved, even if the host can neither read the
		// arrival nor reload it. No previous writer may commit here.
		retireDocumentReads(ctx, {
			unrestored: { kind: "unrestored", traversal: undefined },
			exit: Exit.fail(
				new RevalidationError({
					reason: "page",
					cause: position.failure,
				}),
			),
		});
		if (ctx.decisions.navigationIntent !== accepted) {
			return Effect.succeed({ kind: "superseded" });
		}
		if (reloadDocument(ctx, position.failure) !== "requested") {
			return Effect.succeed({ kind: "cancelled" });
		}
		const current = readNavigationBaseHref(ctx);
		return Result.isFailure(current)
			? Effect.fail(current.failure)
			: Effect.succeed({ kind: "document-nav", href: current.success });
	}
	const arrived = position.success;
	if (
		arrived.entryKey !== undefined &&
		sameHistoryEntry({ expected: mountedEntry(frame), observed: arrived })
	) {
		replaceSlot(ctx, { kind: "restored" });
		return Effect.succeed({ kind: "unchanged", href: frame.href });
	}
	if (frame.entryKey !== undefined && frame.entryKey !== arrived.entryKey) {
		rememberDepartureScroll(ctx, frame.entryKey);
		if (ctx.decisions.navigationIntent !== accepted) {
			return Effect.succeed({ kind: "superseded" });
		}
	}
	const url = new URL(arrived.href);
	const intent: NavIntent = {
		href: arrived.href,
		historyState: arrived.userState,
		scrollToTop: undefined,
		scrollToHash: undefined,
		skipWorkIndicator: false,
	};
	const role = {
		kind: "traversal",
		departed: mountedEntry(frame),
		arrived,
		restoreScroll: recallEntryScroll(ctx, arrived.entryKey),
	} as const;
	return executeStart(ctx, {
		owner: request,
		frame,
		url,
		intent,
		role,
		read: "own",
		enteringApplication: true,
	});
}

/** Resumes deferred freshness attempts once an asynchronous cancelled-traversal rollback returns to the departed entry. */
export function handleTraversalReturnSettled(ctx: ClientCtx): void {
	const arrival = ctx.nextHistoryArrival;
	ctx.nextHistoryArrival = Deferred.makeUnsafe<void>();
	resumePageWork(ctx);
	Deferred.doneUnsafe(arrival, Effect.void);
}

/** Revoke permission before eviction callbacks can join or adopt the read.
 * The caller completes the transition once it has evicted stale inputs. */
export function retirePendingNavRead(
	ctx: ClientCtx,
	invalidated: Retired["navigation"],
): (() => void) | undefined {
	const candidate = getActiveCandidate(ctx);
	if (candidate === undefined || invalidated === undefined) {
		return undefined;
	}
	return () => {
		if (
			getActiveCandidate(ctx) !== candidate ||
			getNavRead(ctx, candidate) !== invalidated ||
			candidate.completion.kind !== "pending"
		) {
			return;
		}
		if (invalidated.action === "cancel") {
			finishCandidate(ctx, candidate, { kind: "cancelled" });
		} else {
			restartRetiredNav(ctx);
		}
	};
}

/** Sync cancellation and deployment changes can arrive inside a write.
 * Retire through the same transition as explicit data invalidation. */
function requestReadRetirement(
	ctx: ClientCtx,
	action: "restart" | "cancel",
): void {
	const navigation = prepareNavRetirement(ctx, action);
	if (navigation === undefined) {
		return;
	}
	const retired = installClientEvent(ctx, {
		kind: "invalidate",
		generation: "keep",
		navigation,
	});
	retirePendingNavRead(ctx, retired.navigation)?.();
}

export function restartPendingNav(ctx: ClientCtx): void {
	requestReadRetirement(ctx, "restart");
}

function restartRetiredNav(ctx: ClientCtx): void {
	const pending = getActiveCandidate(ctx);
	if (pending === undefined) {
		return;
	}
	const plan = getNavPlan(ctx, pending);
	if (plan === undefined) {
		return;
	}
	const completion = pending.completion;
	const waiter = completion.kind === "ended" ? undefined : completion.waiter;
	if (completion.kind !== "ended") {
		completion.waiter = undefined;
	}
	activateCandidate(ctx, {
		role: plan.role,
		// The previous read was invalidated. A local transition or a cache
		// hit cannot establish that its replacement observed the write.
		intent: { ...plan.intent, forceServerPreparation: true },
		waiter,
		preparation: undefined,
	});
}

/** Close only the resources that the departure or disposal detached. */
export function closeRetiredNavigation(
	retired: Pick<ClientDecisions, "navigation" | "navigationIntent">,
	reason:
		| { readonly kind: "disposed" }
		| { readonly kind: "depart" | "unrestored"; readonly exit: NavExit },
): void {
	if (retired.navigation.kind === "running") {
		endCandidate(
			retired.navigation.candidate,
			reason.kind === "disposed" ? Exit.interrupt() : reason.exit,
		);
	}
	if (
		reason.kind !== "unrestored" &&
		retired.navigationIntent.kind === "deferred"
	) {
		Deferred.doneUnsafe(
			retired.navigationIntent.dispatch,
			Effect.succeed(
				reason.kind === "disposed"
					? Effect.interrupt
					: Exit.succeed({ kind: "superseded" }),
			),
		);
	}
}

// Running a candidate

function startCandidate(ctx: ClientCtx, candidate: Candidate): void {
	if (
		candidate.completion.kind === "ended" ||
		checkScopeClosed(candidate.scope)
	) {
		return;
	}
	ctx.runtime.forkInScope(candidate.scope, runCandidate(ctx, candidate), {
		onExit: (exit) => {
			const end: CandidateEnd = Exit.isSuccess(exit)
				? exit.value
				: Cause.hasInterruptsOnly(exit.cause)
					? { kind: "superseded" }
					: {
							kind: "failure",
							stage: "request",
							cause: Cause.squash(exit.cause),
						};
			finishCandidate(ctx, candidate, end);
		},
	});
}

/** The preparation for a candidate's current URL: retained outputs, a taken prefetch, or a new read. */
// The server identifies the route before stylesheets and loaders settle.
// Waiting for a loader here could strand a cancelled navigation indefinitely.
function awaitNavPreparation(
	ctx: ClientCtx,
	candidate: Candidate,
	preparation: Preparation,
): Effect.Effect<PreparationOutcome> {
	return Effect.gen(function* () {
		const response = yield* preparation.read;
		if (
			response.kind === "payload" ||
			response.kind === "invalidated-prefetch"
		) {
			installClientEvent(ctx, {
				kind: "navigation",
				event: {
					kind: "match",
					owner: candidate.owner,
					patterns:
						response.kind === "payload"
							? new Set(
									response.payload.routes.map(
										(record) => record.pattern,
									),
								)
							: response.patterns,
				},
			});
			if (getNavRead(ctx, candidate)?.kind === "invalidated") {
				return { kind: "aborted" };
			}
		}
		return yield* preparation.outcome;
	});
}

function obtainPreparationOutcome(
	ctx: ClientCtx,
	candidate: Candidate,
	url: URL,
	intent: NavIntent,
	mandatoryServerCheck: boolean,
): Effect.Effect<PreparationOutcome> {
	return Effect.gen(function* () {
		if (checkScopeClosed(candidate.scope)) {
			return { kind: "aborted" };
		}
		const destination = readDestination(url);
		const plan = installClientEvent(ctx, {
			kind: "prepare",
			intent: {
				kind: "navigation",
				mandatoryServerCheck:
					mandatoryServerCheck ||
					intent.forceServerPreparation === true,
				coherent: getCoreState(ctx).frame?.coherence !== undefined,
			},
		});
		const forced = plan.source === "server";
		if (
			candidate.preparation.kind === "owned" &&
			candidate.preparation.preparation.destination === destination &&
			(!forced ||
				candidate.preparation.preparation.plan.source === "server")
		) {
			const preparation = candidate.preparation.preparation.forFullPage({
				url,
				historyState: intent.historyState,
			});
			candidate.preparation = { kind: "owned", preparation };
			return yield* awaitNavPreparation(ctx, candidate, preparation);
		}
		const stale = takePreparation(candidate);
		if (stale !== undefined) {
			closeScope(stale.scope);
		}
		const retained = forced
			? undefined
			: findFreshDestinationOutputs(ctx, destination);
		const taken = takePrefetchForNav(ctx, destination, forced);
		if (
			retained !== undefined &&
			(taken === undefined ||
				retained.readSequence >= taken.preparation.readSequence)
		) {
			const cacheWrite = consumeDestination(
				ctx,
				retained,
				candidate.scope,
			);
			addSyncFinalizer(
				candidate.scope,
				retainLayerResources(retained.entries),
			);
			if (taken !== undefined) {
				closeScope(taken.preparation.scope);
			}
			installClientEvent(ctx, {
				kind: "navigation",
				event: {
					kind: "match",
					owner: candidate.owner,
					patterns: new Set(
						retained.records.map((record) => record.pattern),
					),
				},
			});
			if (getNavRead(ctx, candidate)?.kind === "invalidated") {
				return { kind: "aborted" };
			}
			const stylesheets = yield* Scope.provide(
				preparePageAssets(ctx.host, {
					cssBundles: retained.stylesheets.map(
						(sheet) => sheet.bundle,
					),
				}),
				candidate.scope,
			);
			yield* stylesheets.ready;
			if (checkScopeClosed(candidate.scope)) {
				return { kind: "aborted" };
			}
			return {
				...retained,
				cacheWrite,
				stylesheets: stylesheets.stylesheets,
			};
		}
		const preparation =
			taken !== undefined
				? taken.preparation.forFullPage({
						url,
						historyState: intent.historyState,
					})
				: startPreparation(ctx, {
						url,
						plan,
						historyState: intent.historyState,
					});
		candidate.preparation = { kind: "owned", preparation };
		if (checkScopeClosed(candidate.scope)) {
			const owned = takePreparation(candidate);
			if (owned !== undefined) {
				closeScope(owned.scope);
			}
		}
		return yield* awaitNavPreparation(ctx, candidate, preparation);
	});
}

function leaveDocumentForPlan(
	ctx: ClientCtx,
	input: { readonly owner: symbol; readonly buildSkew: boolean },
): Exclude<CandidateEnd, { kind: "committed" }> {
	const slot = ctx.decisions.navigation;
	if (
		(slot.kind !== "running" && slot.kind !== "departing") ||
		navOwner(slot) !== input.owner ||
		(slot.kind === "running" && slot.read.kind === "invalidated")
	) {
		return { kind: "superseded" };
	}
	const { intent, role } = slot.plan;
	const unsettledTraversal = readUnsettledTraversal(role);
	const left = requestDocumentLoad(ctx, {
		load: selectDocumentLoad({ role, href: intent.href }),
		unsettledTraversal,
	});
	if (ctx.decisions.navigation !== slot) {
		return { kind: "superseded" };
	}
	if (Result.isFailure(left)) {
		return { ...left.failure, kind: "failure", stage: "request" };
	}
	const end = {
		kind: "document-nav",
		href: intent.href,
		buildSkew: input.buildSkew,
	} as const;
	retireDocumentReads(ctx, {
		navExit: toNavExit(end),
		movement: left.success,
	});
	return end;
}

const runCandidate = Effect.fnUntraced(function* (
	ctx: ClientCtx,
	candidate: Candidate,
): Effect.fn.Return<CandidateEnd> {
	// Pre-flight `beforeLeave` guards run before any server fetch starts.
	// Skip awaiting when no guard is registered so preparation starts synchronously.
	if (checkHasBeforeLeaveHooks(ctx)) {
		const initial = getNavPlan(ctx, candidate);
		if (initial === undefined) {
			return { kind: "superseded" };
		}
		const leaveDecision = yield* runBeforeLeaveHooks(ctx, {
			scope: candidate.scope,
			reason: selectCommitReason(initial.role),
			destinationHref: initial.intent.href,
		});
		if (leaveDecision.kind === "cancelled") {
			return { kind: "cancelled" };
		}
		if (leaveDecision.kind === "superseded") {
			return { kind: "superseded" };
		}
		if (leaveDecision.kind === "failure") {
			return {
				kind: "failure",
				stage: "commit",
				cause: leaveDecision.cause,
			};
		}
	}

	let redirects = 0;
	for (;;) {
		const plan = getNavPlan(ctx, candidate);
		if (plan === undefined || candidate.generation !== ctx.generation) {
			return { kind: "superseded" };
		}
		const { intent, role } = plan;
		const url = new URL(intent.href);
		let mandatoryServerCheck = false;
		if (redirects === 0 && selectNavSource(role) !== "redirect") {
			const currentFrame = getCoreState(ctx).frame;
			if (currentFrame !== undefined) {
				const selection = ctx.immediatePacks.matchImmediateTransition(
					ctx,
					{
						frame: currentFrame,
						url,
						historyState: intent.historyState,
						forceServerPreparation:
							intent.forceServerPreparation === true,
					},
				);
				if (
					getActiveCandidate(ctx) !== candidate ||
					checkScopeClosed(candidate.scope)
				) {
					return { kind: "superseded" };
				}
				mandatoryServerCheck = selection !== undefined;
				if (
					selection?.kind === "immediate" &&
					selection.checkCurrentFn()
				) {
					const immediatePlan = selection.plan;
					// Hooks can outlive the cached layers they are about to commit.
					// Keep the candidate's own hold until publication or cancellation.
					addSyncFinalizer(
						candidate.scope,
						retainLayerResources(immediatePlan.prepared.entries),
					);
					addSyncFinalizer(
						candidate.scope,
						beginRouteCacheWrite(
							ctx,
							immediatePlan.prepared.cacheWrite,
						),
					);
					return yield* acceptPrepared(
						ctx,
						candidate,
						immediatePlan.prepared,
						immediatePlan,
					);
				}
			}
		}
		let outcome = yield* obtainPreparationOutcome(
			ctx,
			candidate,
			url,
			intent,
			mandatoryServerCheck,
		);
		if (checkScopeClosed(candidate.scope)) {
			return { kind: "superseded" };
		}
		const read = getNavRead(ctx, candidate);
		if (read === undefined) {
			return { kind: "superseded" };
		}
		if (read.kind === "invalidated") {
			return finishInvalidatedNavRead(ctx, candidate, read.action);
		}
		if (
			outcome.kind === "prepared" &&
			!sameClientLoaderLocation({
				left: outcome.clientLoaderLocation,
				right: {
					href: url.href,
					historyState: intent.historyState,
				},
			}) &&
			(outcome.error?.error.kind === "client-loader-failure" ||
				outcome.entries.some((entry) => entry.hasClientLoader))
		) {
			const prepared = outcome;
			outcome = yield* rerunClientLoaders(ctx, {
				prepared,
				url,
				historyState: intent.historyState,
				scope: Scope.forkUnsafe(candidate.scope, "sequential"),
			});
			if (checkScopeClosed(candidate.scope)) {
				return { kind: "superseded" };
			}
		}
		switch (outcome.kind) {
			case "invalidated-prefetch": {
				installClientEvent(ctx, {
					kind: "navigation",
					event: { kind: "retry", owner: candidate.owner },
				});
				const stale = takePreparation(candidate);
				if (stale !== undefined) {
					closeScope(stale.scope);
				}
				continue;
			}
			case "prepared":
				return yield* acceptPrepared(
					ctx,
					candidate,
					outcome,
					undefined,
				);
			case "aborted":
				return { kind: "superseded" };
			case "failure":
				return {
					kind: "failure",
					stage: outcome.stage,
					cause: outcome.cause,
				};
			case "document":
			case "build-skew":
				if (outcome.kind === "build-skew") {
					recordBuildSkewAndRetire(ctx, outcome.skew);
				}
				return leaveDocumentForPlan(ctx, {
					owner: candidate.owner,
					buildSkew: outcome.kind === "build-skew",
				});
			case "redirect": {
				const target = resolveHttpRedirectUrl({
					location: outcome.location,
					baseUrl: outcome.baseUrl,
					fragmentSourceHref: url.href,
				});
				if (Result.isFailure(target)) {
					return {
						kind: "failure",
						stage: "request",
						cause: target.failure,
					};
				}
				const current = readNavigationBaseHref(ctx);
				if (Result.isFailure(current)) {
					return {
						kind: "failure",
						stage: "request",
						cause: current.failure.cause,
					};
				}
				const sameOrigin = checkNavigableOrigin(
					target.success,
					current.success,
				);
				redirects += 1;
				if (redirects > REDIRECT_LIMIT) {
					return {
						kind: "failure",
						stage: "request",
						cause: new Error(
							`More than ${REDIRECT_LIMIT} redirects.`,
						),
					};
				}
				const redirected = installClientEvent(ctx, {
					kind: "navigation",
					event: {
						kind: "redirect",
						owner: candidate.owner,
						href: target.success.href,
					},
				});
				if (
					redirected.kind !== "running" ||
					redirected.candidate !== candidate
				) {
					return { kind: "superseded" };
				}
				if (!sameOrigin) {
					return leaveDocumentForPlan(ctx, {
						owner: candidate.owner,
						buildSkew: false,
					});
				}
				const previousPreparation = takePreparation(candidate);
				if (previousPreparation !== undefined) {
					closeScope(previousPreparation.scope);
				}
				publishPageState(ctx);
			}
		}
	}
});

function finishInvalidatedNavRead(
	ctx: ClientCtx,
	candidate: Candidate,
	action: "cancel" | "restart",
): CandidateEnd {
	if (action === "cancel") {
		return { kind: "cancelled" };
	}
	if (getActiveCandidate(ctx) === candidate) {
		restartRetiredNav(ctx);
	}
	return { kind: "superseded" };
}

function acceptPrepared(
	ctx: ClientCtx,
	candidate: Candidate,
	prepared: PreparedPage,
	immediatePlan: ImmediateTransitionPlan | undefined,
): Effect.Effect<CandidateEnd> {
	return Effect.gen(function* () {
		if (getNavRead(ctx, candidate)?.kind === "awaiting-routes") {
			installClientEvent(ctx, {
				kind: "navigation",
				event: {
					kind: "match",
					owner: candidate.owner,
					patterns: new Set(
						prepared.records.map((record) => record.pattern),
					),
				},
			});
		}
		const read = getNavRead(ctx, candidate);
		if (read === undefined) {
			return { kind: "superseded" };
		}
		if (read.kind === "invalidated") {
			return finishInvalidatedNavRead(ctx, candidate, read.action);
		}
		const plan = getNavPlan(ctx, candidate);
		if (plan === undefined) {
			return { kind: "superseded" };
		}
		const { role, intent } = plan;
		const reason = selectCommitReason(role);
		const url = new URL(intent.href);
		const decision = yield* runPageCommit(ctx, {
			scope: candidate.scope,
			prepared,
			reason,
			next: previewPage({
				prepared,
				href: intent.href,
				historyEntryKey:
					role.kind === "push"
						? undefined
						: role.kind === "replace"
							? getCoreState(ctx).frame?.entryKey
							: readUnsettledTraversal(role)?.arrived.entryKey,
				historyState: intent.historyState,
				reason,
			}),
			commitNowFn: () => {
				const coreState = getCoreState(ctx);
				if (
					checkScopeClosed(candidate.scope) ||
					getNavRead(ctx, candidate)?.kind === "invalidated" ||
					getActiveCandidate(ctx) !== candidate ||
					coreState.lifecycle !== "ready" ||
					prepared.generation !== ctx.generation
				) {
					return undefined;
				}
				const frame = coreState.frame;
				const historyEntry = selectHistoryEntryWrite(role);
				if (
					role.kind === "traversal" ||
					role.kind === "redirected-traversal"
				) {
					const position = runHostEffect(() =>
						ctx.host.readHistoryEntry(),
					);
					if (Result.isFailure(position)) {
						return Result.fail({
							stage: "commit",
							cause: position.failure,
						});
					}
					if (
						!sameHistoryEntry({
							expected: role.arrived,
							observed: position.success,
						})
					) {
						// A host can replace an entry without emitting popstate.
						// Restart with the actual inputs and run its commit hooks.
						if (getActiveCandidate(ctx) === candidate) {
							handleTraversal(ctx);
						}
						return undefined;
					}
				} else if (
					historyEntry.kind === "write" &&
					historyEntry.expected === undefined &&
					frame?.entryKey !== undefined
				) {
					rememberDepartureScroll(ctx, frame.entryKey);
					if (
						getActiveCandidate(ctx) !== candidate ||
						getNavRead(ctx, candidate)?.kind === "invalidated"
					) {
						return undefined;
					}
				}
				const isNewDestination =
					frame === undefined ||
					frame.destination !== readDestination(url);
				const committed = commitFrame(ctx, {
					prepared,
					source: {
						kind: "navigation",
						owner: candidate.owner,
						immediate: immediatePlan !== undefined,
					},
					href: intent.href,
					historyState: intent.historyState,
					reason,
					documentUpdate:
						immediatePlan === undefined ? "apply" : "skip",
					historyEntry,
					scrollIntent: decideScrollIntent({
						intent: intent,
						url,
						restoreScroll:
							role.kind === "traversal"
								? role.restoreScroll
								: undefined,
						isNewDestination,
					}),
				});
				if (Result.isFailure(committed)) {
					recordInterruptedEntry(ctx, {
						frame,
						owner: candidate.owner,
						failure: committed.failure,
					});
				}
				return committed;
			},
		});
		switch (decision.kind) {
			case "committed":
				return {
					kind: "committed",
					frame: decision.frame,
					skipWorkIndicator: intent.skipWorkIndicator,
					prepared,
					immediatePlan,
				};
			case "cancelled":
				return { kind: "cancelled" };
			case "superseded":
				return { kind: "superseded" };
			case "failure":
				return decision;
		}
	});
}

function toNavExit(end: CandidateEnd): NavExit {
	switch (end.kind) {
		case "committed":
			return Exit.succeed({ kind: "committed", href: end.frame.href });
		case "superseded":
			return Exit.succeed({ kind: "superseded" });
		case "cancelled":
			return Exit.succeed({ kind: "cancelled" });
		case "document-nav":
			return Exit.succeed({ kind: "document-nav", href: end.href });
		case "failure":
			return Exit.fail(
				markNavErrorReported(
					new NavError({
						stage: end.stage,
						msg: getErrorMsg(end.cause) ?? "The navigation failed.",
						cause: end.cause,
					}),
				),
			);
	}
}

/** The state machine chooses the terminal effect for direct writes,
 * guarded preparations and full-document handoffs alike. A refused load
 * returns ownership to the same navigation for rollback. */
function settleNavigation(
	ctx: ClientCtx,
	input: {
		readonly owner: symbol;
		readonly end: Exclude<CandidateEnd, { kind: "committed" }>;
		readonly exit: NavExit;
	},
): void {
	const { owner, end, exit } = input;
	const departure = getCoreState(ctx).frame;
	const slot = installClientEvent(ctx, {
		kind: "navigation",
		event: { kind: "stop", owner, outcome: end },
	});
	if (slot.kind !== "settling" || slot.owner !== owner) {
		if (
			slot.kind === "idle" &&
			ctx.decisions.lifecycle === "ready" &&
			end.kind === "failure" &&
			end.stage === "document" &&
			end.historyWritten
		) {
			// Publication succeeded, then the renderer failed. The publication
			// already handled recovery for the frame it installed.
			publishPageState(ctx, { lastNavResult: exit });
		}
		return;
	}
	const { recovery } = slot;
	const shouldRecordResult =
		end.kind === "cancelled" || end.kind === "failure";
	const requestedDocument =
		recovery.kind === "reload" || recovery.kind === "depart";
	if (end.kind === "failure") {
		reportFailure(ctx, "nav", end.cause);
	}
	if (ctx.decisions.navigation !== slot) {
		return;
	}
	if (requestedDocument && end.kind === "failure") {
		const { movement } = recovery;
		const result: HostDocumentLoadResult =
			recovery.kind === "reload" && movement === undefined
				? Result.mapError(
						runHostEffect(() => ctx.host.reloadDocument()),
						historyRefusal,
					)
				: requestDocumentLoad(ctx, {
						load:
							recovery.kind === "reload"
								? { kind: "reload" }
								: recovery.load,
						unsettledTraversal: movement,
					});
		if (ctx.decisions.navigation !== slot) {
			return;
		}
		installClientEvent(ctx, {
			kind: "navigation",
			event: {
				kind: "recovered",
				owner,
				outcome: Result.isSuccess(result)
					? { kind: "accepted" }
					: { ...result.failure, kind: "refused" },
			},
		});
		if (Result.isFailure(result)) {
			reportFailure(ctx, "nav", result.failure.cause);
		} else {
			retireDocumentReads(ctx, {
				exit: Exit.fail(
					new RevalidationError({ reason: "page", cause: end.cause }),
				),
				navExit: exit,
				movement: result.success,
			});
		}
	}
	const settling = ctx.decisions.navigation;
	if (settling.kind !== "settling" || settling.owner !== owner) {
		return;
	}
	if (settling.recovery.kind === "unrestored") {
		retireDocumentReads(ctx, {
			unrestored: {
				kind: "unrestored",
				traversal: settling.recovery.movement,
			},
			exit: Exit.fail(
				new RevalidationError({
					reason: "page",
					cause: settling.recovery.cause,
				}),
			),
			navExit: exit,
		});
		resumePageWork(ctx);
		return;
	}
	const movement =
		settling.recovery.kind === "restore"
			? settling.recovery.movement
			: undefined;
	const cancelResult =
		movement === undefined
			? undefined
			: restoreInterruptedHistory(ctx, movement);
	if (ctx.decisions.navigation !== settling) {
		return;
	}
	if (cancelResult?.kind === "failed") {
		// Keep ownership through the reload. A failure listener can start a
		// new navigation before the host accepts or refuses the request.
		if (
			requestedDocument ||
			ctx.decisions.navigationIntent.kind === "deferred" ||
			getMountedDeparture(ctx, departure) === undefined
		) {
			reportFailure(ctx, "nav", cancelResult.cause);
		} else {
			reloadDocument(ctx, cancelResult.cause, exit);
		}
		if (ctx.decisions.navigation === settling) {
			retireDocumentReads(ctx, {
				unrestored: { kind: "unrestored", traversal: movement },
				exit: Exit.fail(
					new RevalidationError({
						reason: "page",
						cause: cancelResult.cause,
					}),
				),
				navExit: exit,
			});
			resumePageWork(ctx);
		}
		return;
	}
	installClientEvent(ctx, {
		kind: "navigation",
		event: { kind: "vacate", owner },
	});
	const currentFrame = getMountedDeparture(ctx, departure);
	const replacedFrame: CommittedFrame | undefined =
		cancelResult?.kind === "replaced" && currentFrame !== undefined
			? replaceFrameEntry(currentFrame, cancelResult.entry)
			: undefined;
	// Keep the restored history entry and outcome with the first frame
	// that can receive data again. A layer publication replaces this notification.
	publishPageState(ctx, {
		...(replacedFrame === undefined ? {} : { frame: replacedFrame }),
		...(shouldRecordResult &&
		currentFrame !== undefined &&
		checkNavIdle(ctx)
			? { lastNavResult: exit }
			: {}),
		beforeNotifyFn: () => syncInvalidatedLayers(ctx),
	});
	resumePageWork(ctx);
}

function finishCandidate(
	ctx: ClientCtx,
	candidate: Candidate,
	end: CandidateEnd,
): void {
	const completion = candidate.completion;
	if (completion.kind === "ended") {
		return;
	}
	const exit = toNavExit(end);
	candidate.completion = { kind: "ended", exit };
	if (end.kind !== "committed") {
		settleNavigation(ctx, { owner: candidate.owner, end, exit });
	}
	closeScope(candidate.scope);
	if (end.kind === "committed" && end.immediatePlan !== undefined) {
		startImmediateReconciliation(ctx, {
			url: new URL(end.frame.href),
			historyState: end.frame.historyState,
			skipWorkIndicator: end.skipWorkIndicator,
			plan: end.immediatePlan,
			committedFrame: end.frame,
		});
	} else if (end.kind === "committed") {
		if (end.frame.error === undefined) {
			retainCommittedFrameOutputs(ctx, {
				frame: end.frame,
				generation: candidate.generation,
			});
		}
		ctx.immediatePacks.registerServerPacks(ctx, end.prepared);
	}
	if (completion.waiter !== undefined) {
		Deferred.doneUnsafe(completion.waiter, exit);
	}
}
