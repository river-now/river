import * as Cause from "effect/Cause";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import {
	checkOnlyClientOnlySearchChanged,
	mergeSearchInput,
} from "../protocol/search.ts";
import { getActiveCandidate, transitionNav } from "./candidate-slot.ts";
import { commitFrame } from "./commit.ts";
import type { CommittedFrame } from "./core-state.ts";
import type {
	Candidate,
	CandidateRole,
	ClientCtx,
	NavExit,
	NavIntent,
} from "./ctx.ts";
import { NavError, RevalidationError } from "./errors.ts";
import { markNavErrorReported, reportFailure } from "./events.ts";
import {
	abandonAttempt,
	deriveRevalidationSlice,
	failAttempt,
	getFreshnessAttempt,
	retireDemand,
	satisfyDemand,
	transferAttempt,
} from "./freshness.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type { AnyPatternMatch } from "./generated-types.ts";
import type {
	CancelTraversalResult,
	HostDocumentLoad,
	HostHistoryWrite,
	HostScrollTarget,
	HostUnsettledTraversal,
} from "./host.ts";
import type { ImmediateTransitionPlan } from "./immediate-packs.ts";
import {
	cancelActiveImmediateReconciliation,
	startImmediateReconciliation,
} from "./immediate-reconciliation.ts";
import { retainLayerResources } from "./layer-resources.ts";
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
import {
	applyFreshness,
	cancelActiveRevalidation,
	maybeStartAttempt,
	reloadDocument,
} from "./revalidation.ts";
import {
	findFreshDestinationOutputs,
	holdExistingPrefetch,
	recordBuildSkewAndRetire,
	retainCommittedFrameOutputs,
	trackRouteCacheWrite,
	takePrefetchForNav,
} from "./route-cache.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState, patchState, updateState } from "./state.ts";
import {
	checkAllowedNavProtocol,
	checkNavigableOrigin,
	readDestination,
	resolveHttpRedirectUrl,
} from "./targets.ts";
import type { ClientState, NavResult, NavSource, PendingNav } from "./types.ts";
import type { BeforePageCommitCtx } from "./views.ts";

/*
Navigation machine: at most one navigation candidate occupies the slot, a new
candidate replaces the occupant before the occupant is closed, and only the
candidate that occupies the slot can commit. Revalidation runs independently in
`revalidation.ts` and does not occupy the navigation slot. Host-specific
rollback and document-leaving tracking live inside `ctx.host`.
*/

const REDIRECT_LIMIT = 20;

/** A navigation that `navigate`, URL synchronization, or a redirect starts. */
export type NavInput = NavIntent & {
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
	  }
	| { readonly kind: "superseded" }
	| { readonly kind: "cancelled" }
	| {
			readonly kind: "document-nav";
			readonly href: string;
			readonly buildSkew: boolean;
	  }
	| {
			readonly kind: "failure";
			readonly stage: "request" | "modules" | "commit" | "document";
			readonly cause: unknown;
	  };

// Roles

function selectNavSource(role: CandidateRole): NavSource {
	switch (role.kind) {
		case "push":
		case "replace":
			return role.source;
		case "traversal":
			return "popstate";
		case "redirected-traversal":
			return "redirect";
	}
}

function selectCommitReason(
	role: CandidateRole,
): Exclude<BeforePageCommitCtx<RuntimeApp>["reason"], "revalidation"> {
	switch (role.kind) {
		case "push":
		case "replace":
			return "nav";
		case "traversal":
		case "redirected-traversal":
			return "popstate";
	}
}

/** How a commit for the role writes history. */
function selectHistoryEntryWrite(role: CandidateRole): HostHistoryWrite {
	switch (role.kind) {
		case "push":
			return { kind: "write", placement: "push" };
		case "replace":
		case "redirected-traversal":
			return { kind: "write", placement: "replace" };
		case "traversal":
			return { kind: "adopt" };
	}
}

function selectRedirectedRole(role: CandidateRole): CandidateRole {
	switch (role.kind) {
		case "push":
			return { kind: "push", source: "redirect" };
		case "replace":
			return { kind: "replace", source: "redirect" };
		case "traversal":
		case "redirected-traversal":
			return {
				kind: "redirected-traversal",
				departed: role.departed,
				arrived: role.arrived,
			};
	}
}

function readUnsettledTraversal(
	candidate: Candidate | undefined,
): HostUnsettledTraversal | undefined {
	if (candidate === undefined) {
		return undefined;
	}
	if (
		candidate.role.kind === "traversal" ||
		candidate.role.kind === "redirected-traversal"
	) {
		return {
			departed: candidate.role.departed,
			arrived: candidate.role.arrived,
		};
	}
	return candidate.unsettledTraversal;
}

function readActiveUnsettledTraversal(
	ctx: ClientCtx,
): HostUnsettledTraversal | undefined {
	if (ctx.navMachine.kind === "running") {
		return readUnsettledTraversal(ctx.navMachine.candidate);
	}
	return ctx.host.getLeavingTraversal();
}

// Starting candidates

function createCandidate(
	ctx: ClientCtx,
	input: {
		readonly role: CandidateRole;
		readonly intent: NavIntent;
		readonly waiter: Deferred.Deferred<NavResult, NavError> | undefined;
		readonly preparation: Preparation | undefined;
		readonly unsettledTraversal: HostUnsettledTraversal | undefined;
	},
): Candidate {
	const candidate: Candidate = {
		scope: Scope.forkUnsafe(ctx.scope, "sequential"),
		role: input.role,
		intent: input.intent,
		generation: ctx.generation,
		unsettledTraversal: input.unsettledTraversal,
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

/** Projects the public `nav` state slice from the navigation machine and host leaving state, keeping identity when unchanged. */
function deriveNavSlice(input: {
	readonly ctx: ClientCtx;
	readonly current: ClientState<RuntimeApp>["nav"];
	readonly fallbackLeaving?: PendingNav | undefined;
}): ClientState<RuntimeApp>["nav"] {
	const { ctx, current } = input;
	if (ctx.navMachine.kind === "running") {
		const source = selectNavSource(ctx.navMachine.candidate.role);
		const href = ctx.navMachine.candidate.intent.href;
		const skipWorkIndicator =
			ctx.navMachine.candidate.intent.skipWorkIndicator;
		if (
			current !== undefined &&
			current.href === href &&
			current.source === source &&
			current.skipWorkIndicator === skipWorkIndicator
		) {
			return current;
		}
		return { href, source, skipWorkIndicator };
	}
	if (ctx.navMachine.kind === "idle") {
		const leaving = input.fallbackLeaving ?? ctx.host.getLeavingNav();
		if (leaving !== undefined) {
			if (
				current !== undefined &&
				current.href === leaving.href &&
				current.source === leaving.source &&
				current.skipWorkIndicator === leaving.skipWorkIndicator
			) {
				return current;
			}
			return leaving;
		}
	}
	return undefined;
}

/**
 * Puts a navigation candidate in the slot, replaces any prior navigation
 * candidate, cancels any active revalidation, and transfers any running
 * freshness attempt to the navigation.
 */
function activateCandidate(ctx: ClientCtx, candidate: Candidate): void {
	const previous = getActiveCandidate(ctx);
	ctx.host.clearPendingHostState();
	ctx.navMachine = transitionNav(ctx.navMachine, {
		kind: "activate",
		candidate,
	});
	if (ctx.navMachine.kind === "disposed") {
		endCandidate(candidate, Exit.interrupt());
		return;
	}
	cancelActiveRevalidation(ctx);
	ctx.freshness = transferAttempt(ctx.freshness, "navigation");
	updateState(ctx, (state) => {
		const nextNav = deriveNavSlice({
			ctx,
			current: state.nav,
		});
		return nextNav === state.nav ? state : { ...state, nav: nextNav };
	});
	if (previous !== undefined) {
		endSuperseded(previous);
	}
	startCandidate(ctx, candidate);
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
	const accepted = completion.kind === "accepted" ? completion.exit : exit;
	candidate.completion = { kind: "ended", exit: accepted };
	closeScope(candidate.scope);
	if (completion.waiter !== undefined) {
		Deferred.doneUnsafe(completion.waiter, accepted);
	}
}

function acceptCandidate(candidate: Candidate, exit: NavExit): void {
	const completion = candidate.completion;
	if (completion.kind !== "pending") {
		return;
	}
	candidate.completion = {
		kind: "accepted",
		exit,
		waiter: completion.waiter,
	};
}

/** Closes the occupant of the navigation slot when nothing replaces it. */
function vacateSlot(
	ctx: ClientCtx,
	options?: { readonly preserveHostLeaving?: boolean },
): void {
	const occupant = getActiveCandidate(ctx);
	const preserveLeaving = options?.preserveHostLeaving === true;
	const hadPendingNav =
		occupant !== undefined || ctx.host.getLeavingNav() !== undefined;
	if (!preserveLeaving) {
		ctx.host.clearPendingHostState();
	}
	ctx.navMachine = transitionNav(ctx.navMachine, { kind: "vacate" });
	if (!hadPendingNav && !preserveLeaving) {
		return;
	}
	const attempt = getFreshnessAttempt(ctx.freshness);
	if (attempt.phase === "running" && attempt.executor === "navigation") {
		ctx.freshness = abandonAttempt(ctx.freshness).facts;
	}
	updateState(ctx, (state) => {
		const nextNav = deriveNavSlice({
			ctx,
			current: state.nav,
		});
		const nextRevalidation = deriveRevalidationSlice({
			facts: ctx.freshness,
			current: state.revalidation,
		});
		return nextNav === state.nav && nextRevalidation === state.revalidation
			? state
			: { ...state, nav: nextNav, revalidation: nextRevalidation };
	});
	if (occupant !== undefined) {
		endSuperseded(occupant);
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
		checkSameDestination({ left: input.url, right: currentUrl }) ||
		checkOnlyClientOnlySearchChanged({
			currentUrl,
			nextUrl: input.url,
			clientOnlySearchShapes: input.frame.clientOnlySearchShapes,
		})
	);
}

function selectDocumentLoad(input: {
	readonly role: CandidateRole;
	readonly href: string;
}): HostDocumentLoad {
	switch (input.role.kind) {
		case "push":
			return { kind: "push", href: input.href };
		case "replace":
		case "redirected-traversal":
			return { kind: "replace", href: input.href };
		case "traversal":
			return { kind: "reload" };
	}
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

/** A new sync target can withdraw its own pending navigation before its debounce expires. */
export function cancelSyncNav(ctx: ClientCtx, owner: symbol): void {
	const candidate = getActiveCandidate(ctx);
	if (
		candidate?.intent.syncOwner === owner &&
		candidate.completion.kind === "pending"
	) {
		finishCandidate(ctx, candidate, { kind: "cancelled" });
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
): Effect.Effect<NavResult, NavError> {
	const coreState = getCoreState(ctx);
	const lifecycle = coreState.lifecycle;
	const frame = coreState.frame;
	if (
		lifecycle !== "ready" ||
		frame === undefined ||
		ctx.navMachine.kind === "disposed"
	) {
		return Effect.interrupt;
	}
	const baseHref = ctx.host.getCurrentHref();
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
	if (!checkNavigableOrigin(url, baseHref)) {
		notifyNavStart(ctx, input.syncOwner);
		const unsettledTraversal = readActiveUnsettledTraversal(ctx);
		const leavingNav: PendingNav | undefined =
			unsettledTraversal === undefined
				? undefined
				: {
						href: url.href,
						source: input.source,
						skipWorkIndicator: input.skipWorkIndicator,
					};
		const left = ctx.host.leaveDocument({
			load: input.replace
				? { kind: "replace", href: url.href }
				: { kind: "push", href: url.href },
			pendingNav: leavingNav,
			unsettledTraversal,
		});
		if (Result.isSuccess(left)) {
			cancelActiveImmediateReconciliation(ctx);
			if (unsettledTraversal !== undefined) {
				vacateSlot(ctx, { preserveHostLeaving: true });
			} else {
				vacateSlot(ctx);
				maybeStartAttempt(ctx);
			}
			return Effect.succeed({ kind: "document-nav", href: url.href });
		}
		vacateSlot(ctx);
		maybeStartAttempt(ctx);
		return Effect.fail(
			new NavError({
				stage: "request",
				msg:
					getErrorMsg(left.failure) ??
					"The document navigation failed.",
				cause: left.failure,
			}),
		);
	}
	const cloned = Result.try(() => structuredClone(input.historyState));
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
	notifyNavStart(ctx, input.syncOwner);
	const intent: NavIntent = {
		syncOwner: input.syncOwner,
		href: url.href,
		historyState: cloned.success,
		scrollToTop: input.scrollToTop,
		scrollToHash: input.scrollToHash,
		skipWorkIndicator: input.skipWorkIndicator,
		forceServerPreparation: input.forceServerPreparation,
	};
	const role: CandidateRole = input.replace
		? { kind: "replace", source: input.source }
		: { kind: "push", source: input.source };
	const active = getActiveCandidate(ctx);
	if (
		input.source === "navigate" &&
		frame.generation === ctx.generation &&
		checkLocalNavigationEligible({
			frame,
			url,
			forceServerPreparation: input.forceServerPreparation,
		})
	) {
		return commitToCommittedDestination(ctx, {
			url,
			intent,
			role,
			cancelRevalidation: false,
		});
	}
	if (input.source === "navigate" && !checkHasBeforeLeaveHooks(ctx)) {
		const immediatePlan = ctx.immediatePacks.matchImmediateTransition(ctx, {
			frame,
			url,
			historyState: intent.historyState,
			forceServerPreparation: input.forceServerPreparation === true,
		});
		if (
			immediatePlan !== undefined &&
			!checkHasPageCommitInterceptors(ctx, immediatePlan.prepared)
		) {
			return commitImmediateTransitionNow(ctx, {
				url,
				intent,
				role,
				plan: immediatePlan,
			});
		}
	}
	if (
		input.read === "shared" &&
		active?.generation === ctx.generation &&
		active.role.kind === role.kind &&
		checkSameIntent({ left: active.intent, right: intent })
	) {
		const completion = active.completion;
		if (completion.kind === "ended") {
			return completion.exit;
		}
		const waiter = (completion.waiter ??= Deferred.makeUnsafe<
			NavResult,
			NavError
		>());
		if (active.intent.skipWorkIndicator && !intent.skipWorkIndicator) {
			active.intent = { ...active.intent, skipWorkIndicator: false };
			updateState(ctx, (state) => {
				return {
					...state,
					nav: deriveNavSlice({
						ctx,
						current: state.nav,
					}),
				};
			});
		}
		return Deferred.await(waiter);
	}
	const waiter = Deferred.makeUnsafe<NavResult, NavError>();
	const taken =
		input.read === "shared" &&
		(intent.forceServerPreparation !== true ||
			active?.intent.forceServerPreparation === true) &&
		active?.generation === ctx.generation &&
		checkSameDestination({ left: url, right: new URL(active.intent.href) })
			? takePreparation(active)
			: undefined;
	const unsettledTraversal = readActiveUnsettledTraversal(ctx);
	activateCandidate(
		ctx,
		createCandidate(ctx, {
			role,
			intent,
			waiter,
			preparation: taken,
			unsettledTraversal,
		}),
	);
	return Deferred.await(waiter);
}

function takePreparation(candidate: Candidate): Preparation | undefined {
	const ownership = candidate.preparation;
	candidate.preparation = { kind: "vacant" };
	return ownership.kind === "owned" ? ownership.preparation : undefined;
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
		left.forceServerPreparation === right.forceServerPreparation &&
		compareValuesForStructuralEquality({
			left: left.historyState,
			right: right.historyState,
		})
	);
}

function commitToCommittedDestination(
	ctx: ClientCtx,
	input: {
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
	const position = ctx.host.readHistoryEntry();
	const sameEntry =
		Result.isSuccess(position) &&
		position.success.entryKey !== undefined &&
		position.success.entryKey === frame.entryKey;
	const currentUrl = new URL(frame.href);
	const isClientOnlySearchUpdate =
		!checkSameDestination({ left: url, right: currentUrl }) &&
		checkOnlyClientOnlySearchChanged({
			currentUrl,
			nextUrl: url,
			clientOnlySearchShapes: frame.clientOnlySearchShapes,
		});
	const isUnchanged =
		role.kind === "push" &&
		sameEntry &&
		currentUrl.search === url.search &&
		currentUrl.hash === url.hash &&
		compareValuesForStructuralEquality({
			left: frame.historyState,
			right: intent.historyState,
		});
	vacateSlot(ctx);
	if (input.cancelRevalidation) {
		cancelActiveRevalidation(ctx, { abandonRunningAttempt: true });
	}
	if (isUnchanged) {
		const scrollIntent = decideScrollIntent({
			intent,
			url,
			restoreScroll: undefined,
			isNewDestination: false,
		});
		if (scrollIntent !== undefined) {
			ctx.host.applyScrollAndFocus({
				target: scrollIntent,
				moveFocus: false,
			});
		}
		const unchangedExit: NavExit = Exit.succeed({
			kind: "unchanged",
			href: frame.href,
		});
		recordNavResult(ctx, unchangedExit);
		maybeStartAttempt(ctx);
		return unchangedExit;
	}
	if (role.kind !== "traversal" && frame.entryKey !== undefined) {
		ctx.host.rememberScroll(frame.entryKey, ctx.host.readScrollPosition());
	}
	const committedExit: NavExit = Exit.succeed({
		kind: "committed",
		href: intent.href,
	});
	const prepared = isClientOnlySearchUpdate
		? {
				...frame,
				entries: frame.entries.map((entry, index) => {
					const record = frame.records[index];
					if (record?.clientOnlySearchShape === undefined) {
						return entry;
					}
					const nextInput = mergeSearchInput({
						serverInput: record.searchInput,
						clientOnlySearchShape: record.clientOnlySearchShape,
						params: url.searchParams,
					});
					return {
						...entry,
						match: {
							...entry.match,
							input: nextInput,
						} as AnyPatternMatch<RuntimeApp>,
					};
				}),
			}
		: frame;
	const committed = commitFrame(ctx, {
		prepared,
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
		stateFields: {
			nav: undefined,
			lastNavResult: committedExit,
		},
	});
	if (Result.isFailure(committed)) {
		reloadDocument(ctx, committed.failure.cause);
		return Exit.fail(
			markNavErrorReported(
				new NavError({
					stage: committed.failure.stage,
					msg:
						getErrorMsg(committed.failure.cause) ??
						"The navigation could not commit.",
					cause: committed.failure.cause,
				}),
			),
		);
	}
	maybeStartAttempt(ctx);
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
	vacateSlot(ctx);
	cancelActiveRevalidation(ctx);
	if (role.kind !== "traversal" && frame.entryKey !== undefined) {
		ctx.host.rememberScroll(frame.entryKey, ctx.host.readScrollPosition());
	}
	const committedExit: NavExit = Exit.succeed({
		kind: "committed",
		href: intent.href,
	});
	const committed = commitFrame(ctx, {
		prepared: plan.prepared,
		beforePublishFn: () => cancelActiveImmediateReconciliation(ctx),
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
		stateFields: {
			nav: undefined,
			lastNavResult: committedExit,
		},
	});
	if (Result.isFailure(committed)) {
		reloadDocument(ctx, committed.failure.cause);
		return Exit.fail(
			markNavErrorReported(
				new NavError({
					stage: committed.failure.stage,
					msg:
						getErrorMsg(committed.failure.cause) ??
						"The navigation could not commit.",
					cause: committed.failure.cause,
				}),
			),
		);
	}
	startImmediateReconciliation(ctx, {
		url,
		historyState: intent.historyState,
		skipWorkIndicator: intent.skipWorkIndicator,
		plan,
		committedFrame: committed.success,
	});
	if (!plan.needsServerReconciliation) {
		maybeStartAttempt(ctx);
	}
	return Exit.succeed({ kind: "committed", href: committed.success.href });
}

function recordNavResult(ctx: ClientCtx, exit: NavExit): void {
	patchState(ctx, { lastNavResult: exit });
}

// Host history traversal

/** Handles a host history traversal (such as Back or Forward). */
export function handleTraversal(ctx: ClientCtx): void {
	const coreState = getCoreState(ctx);
	const frame = coreState.frame;
	if (
		coreState.lifecycle !== "ready" ||
		frame === undefined ||
		ctx.navMachine.kind === "disposed"
	) {
		return;
	}
	const position = ctx.host.readHistoryEntry();
	if (Result.isFailure(position)) {
		reloadDocument(ctx, position.failure);
		return;
	}
	const arrived = position.success;
	if (
		arrived.entryKey !== undefined &&
		arrived.entryKey === frame.entryKey &&
		arrived.href === frame.href
	) {
		const occupant = getActiveCandidate(ctx);
		if (
			occupant?.role.kind === "traversal" ||
			occupant?.role.kind === "redirected-traversal" ||
			ctx.host.getLeavingNav() !== undefined
		) {
			vacateSlot(ctx);
		} else if (occupant !== undefined) {
			// Back or Forward already restored the committed entry. Keep the
			// pending link, but a later failure must no longer undo the traversal.
			occupant.unsettledTraversal = undefined;
		}
		maybeStartAttempt(ctx);
		return;
	}
	notifyNavStart(ctx);
	if (frame.entryKey !== undefined && frame.entryKey !== arrived.entryKey) {
		ctx.host.rememberScroll(frame.entryKey, ctx.host.readScrollPosition());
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
		departed: {
			href: frame.href,
			userState: frame.historyState,
			entryKey: frame.entryKey,
			position: frame.entryPosition,
			navigationIndex: frame.entryNavigationIndex,
		},
		arrived,
		restoreScroll:
			arrived.entryKey === undefined
				? undefined
				: ctx.host.recallScroll(arrived.entryKey),
	} as const;
	if (
		frame.generation === ctx.generation &&
		checkLocalNavigationEligible({
			frame,
			url,
			forceServerPreparation: false,
		})
	) {
		commitToCommittedDestination(ctx, {
			url,
			intent,
			role,
			cancelRevalidation: true,
		});
		return;
	}
	if (!checkHasBeforeLeaveHooks(ctx)) {
		const immediatePlan = ctx.immediatePacks.matchImmediateTransition(ctx, {
			frame,
			url,
			historyState: intent.historyState,
			forceServerPreparation: false,
		});
		if (
			immediatePlan !== undefined &&
			!checkHasPageCommitInterceptors(ctx, immediatePlan.prepared)
		) {
			commitImmediateTransitionNow(ctx, {
				url,
				intent,
				role,
				plan: immediatePlan,
			});
			return;
		}
	}
	activateCandidate(
		ctx,
		createCandidate(ctx, {
			role,
			intent,
			waiter: undefined,
			preparation: undefined,
			unsettledTraversal: undefined,
		}),
	);
}

/** Resumes deferred freshness attempts once an asynchronous cancelled-traversal rollback returns to the departed entry. */
export function handleTraversalReturnSettled(ctx: ClientCtx): void {
	maybeStartAttempt(ctx);
}

/**
 * Reconciles client state when the host restores this document from a
 * back-forward cache. When the restored entry matches the committed frame, the
 * document stays untouched; when the host left this document during an
 * unsettled traversal and restored it at that different URL, this runs
 * `handleTraversal` immediately.
 */
export function handlePageShowPersisted(
	ctx: ClientCtx,
	input: { readonly currentHref: string },
): void {
	const coreState = getCoreState(ctx);
	const frame = coreState.frame;
	if (
		coreState.lifecycle !== "ready" ||
		frame === undefined ||
		ctx.navMachine.kind === "disposed"
	) {
		return;
	}
	if (input.currentHref !== frame.href) {
		handleTraversal(ctx);
		return;
	}
	if (ctx.host.getLeavingNav() !== undefined) {
		vacateSlot(ctx);
		maybeStartAttempt(ctx);
	}
}

/**
 * Restarts the pending navigation with its role, intent, and callers so that
 * a new read replaces its current read.
 */
export function restartPendingNav(ctx: ClientCtx): void {
	const pending = getActiveCandidate(ctx);
	if (pending === undefined) {
		return;
	}
	const completion = pending.completion;
	const waiter = completion.kind === "ended" ? undefined : completion.waiter;
	if (completion.kind !== "ended") {
		completion.waiter = undefined;
	}
	const restarted = createCandidate(ctx, {
		role: pending.role,
		intent: pending.intent,
		waiter,
		preparation: undefined,
		unsettledTraversal: pending.unsettledTraversal,
	});
	activateCandidate(ctx, restarted);
}

/** Closes the active navigation candidate when the client is disposed. */
export function closeActiveCandidate(ctx: ClientCtx): void {
	const occupant = getActiveCandidate(ctx);
	ctx.navMachine = transitionNav(ctx.navMachine, { kind: "dispose" });
	cancelActiveRevalidation(ctx);
	cancelActiveImmediateReconciliation(ctx);
	if (occupant === undefined) {
		return;
	}
	endCandidate(occupant, Exit.interrupt());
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
function obtainPreparationOutcome(
	ctx: ClientCtx,
	candidate: Candidate,
	url: URL,
): Effect.Effect<PreparationOutcome> {
	return Effect.gen(function* () {
		if (checkScopeClosed(candidate.scope)) {
			return { kind: "aborted" };
		}
		const destination = readDestination(url);
		if (
			candidate.preparation.kind === "owned" &&
			candidate.preparation.preparation.destination === destination
		) {
			const preparation = candidate.preparation.preparation.retarget({
				url,
				historyState: candidate.intent.historyState,
			});
			candidate.preparation = { kind: "owned", preparation };
			return yield* preparation.outcome;
		}
		const stale = takePreparation(candidate);
		if (stale !== undefined) {
			closeScope(stale.scope);
		}
		const forced = candidate.intent.forceServerPreparation === true;
		const retained = forced
			? undefined
			: findFreshDestinationOutputs(ctx, destination);
		const taken = takePrefetchForNav(ctx, destination, forced);
		if (
			retained !== undefined &&
			(taken === undefined ||
				retained.readSequence >= taken.preparation.readSequence)
		) {
			addSyncFinalizer(
				candidate.scope,
				retainLayerResources(retained.entries),
			);
			if (taken !== undefined) {
				closeScope(taken.preparation.scope);
			}
			const stylesheets = yield* Scope.provide(
				ctx.host.prepareStylesheets(
					retained.stylesheets.map((sheet) => sheet.bundle),
				),
				candidate.scope,
			);
			yield* stylesheets.ready;
			if (checkScopeClosed(candidate.scope)) {
				return { kind: "aborted" };
			}
			return {
				...retained,
				cacheWrite: { state: { kind: "retired" } } as const,
				stylesheets: stylesheets.stylesheets,
			};
		}
		const preparation =
			taken !== undefined
				? taken.preparation.retarget({
						url,
						historyState: candidate.intent.historyState,
					})
				: startPreparation(ctx, {
						url,
						requestKind: "nav",
						historyState: candidate.intent.historyState,
						mayPrestartClientLoaders: true,
					});
		candidate.preparation = { kind: "owned", preparation };
		if (checkScopeClosed(candidate.scope)) {
			const owned = takePreparation(candidate);
			if (owned !== undefined) {
				closeScope(owned.scope);
			}
		}
		return yield* preparation.outcome;
	});
}

function leaveDocumentForCandidate(
	ctx: ClientCtx,
	input: {
		readonly candidate: Candidate;
		readonly role: CandidateRole;
		readonly href: string;
		readonly buildSkew: boolean;
	},
): CandidateEnd {
	const unsettledTraversal = readUnsettledTraversal(input.candidate);
	const pendingNav: PendingNav | undefined =
		unsettledTraversal === undefined
			? undefined
			: {
					href: input.href,
					source: selectNavSource(input.role),
					skipWorkIndicator: input.candidate.intent.skipWorkIndicator,
				};
	const left = ctx.host.leaveDocument({
		load: selectDocumentLoad({ role: input.role, href: input.href }),
		pendingNav,
		unsettledTraversal,
	});
	return Result.isSuccess(left)
		? { kind: "document-nav", href: input.href, buildSkew: input.buildSkew }
		: { kind: "failure", stage: "request", cause: left.failure };
}

const runCandidate = Effect.fnUntraced(function* (
	ctx: ClientCtx,
	candidate: Candidate,
): Effect.fn.Return<CandidateEnd> {
	// Pre-flight `beforeLeave` guards run before any server fetch starts.
	// Skip awaiting when no guard is registered so preparation starts synchronously.
	if (checkHasBeforeLeaveHooks(ctx)) {
		const leaveDecision = yield* runBeforeLeaveHooks(ctx, {
			scope: candidate.scope,
			reason: selectCommitReason(candidate.role),
			destinationHref: candidate.intent.href,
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
		if (candidate.generation !== ctx.generation) {
			return { kind: "superseded" };
		}
		const url = new URL(candidate.intent.href);
		if (redirects === 0 && selectNavSource(candidate.role) !== "redirect") {
			const currentFrame = getCoreState(ctx).frame;
			if (currentFrame !== undefined) {
				const immediatePlan =
					ctx.immediatePacks.matchImmediateTransition(ctx, {
						frame: currentFrame,
						url,
						historyState: candidate.intent.historyState,
						forceServerPreparation:
							candidate.intent.forceServerPreparation === true,
					});
				if (immediatePlan !== undefined) {
					// Hooks can outlive the cached layers they are about to commit.
					// Keep the candidate's own hold until publication or cancellation.
					addSyncFinalizer(
						candidate.scope,
						retainLayerResources(immediatePlan.prepared.entries),
					);
					trackRouteCacheWrite(ctx, {
						scope: candidate.scope,
						cacheWrite: immediatePlan.prepared.cacheWrite,
						destination: immediatePlan.prepared.destination,
					});
					return yield* acceptPrepared(
						ctx,
						candidate,
						immediatePlan.prepared,
						immediatePlan,
					);
				}
			}
		}
		let outcome = yield* obtainPreparationOutcome(ctx, candidate, url);
		if (checkScopeClosed(candidate.scope)) {
			return { kind: "superseded" };
		}
		if (
			outcome.kind === "prepared" &&
			!compareValuesForStructuralEquality({
				left: outcome.clientLoaderLocation,
				right: {
					href: url.href,
					historyState: candidate.intent.historyState,
				},
			}) &&
			(outcome.error?.error.kind === "client-loader-failure" ||
				outcome.entries.some(
					(entry) => entry.view?.clientLoader !== undefined,
				))
		) {
			const prepared = outcome;
			outcome = yield* rerunClientLoaders(ctx, {
				prepared,
				url,
				historyState: candidate.intent.historyState,
				scope: Scope.forkUnsafe(candidate.scope, "sequential"),
			});
			if (checkScopeClosed(candidate.scope)) {
				return { kind: "superseded" };
			}
		}
		switch (outcome.kind) {
			case "invalidated-prefetch": {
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
				return leaveDocumentForCandidate(ctx, {
					candidate,
					role: candidate.role,
					href: url.href,
					buildSkew: false,
				});
			case "build-skew":
				recordBuildSkewAndRetire(ctx, outcome.skew);
				return leaveDocumentForCandidate(ctx, {
					candidate,
					role: candidate.role,
					href: url.href,
					buildSkew: true,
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
				const role = candidate.role;
				if (
					!checkNavigableOrigin(
						target.success,
						ctx.host.getCurrentHref(),
					)
				) {
					return leaveDocumentForCandidate(ctx, {
						candidate,
						role: selectRedirectedRole(role),
						href: target.success.href,
						buildSkew: false,
					});
				}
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
				const previousPreparation = takePreparation(candidate);
				if (previousPreparation !== undefined) {
					closeScope(previousPreparation.scope);
				}
				candidate.role = selectRedirectedRole(role);
				candidate.intent = {
					...candidate.intent,
					href: target.success.href,
				};
				updateState(ctx, (state) => {
					const nextNav = deriveNavSlice({
						ctx,
						current: state.nav,
					});
					return nextNav === state.nav
						? state
						: { ...state, nav: nextNav };
				});
			}
		}
	}
});

function acceptPrepared(
	ctx: ClientCtx,
	candidate: Candidate,
	prepared: PreparedPage,
	immediatePlan: ImmediateTransitionPlan | undefined,
): Effect.Effect<CandidateEnd> {
	return Effect.gen(function* () {
		const reason = selectCommitReason(candidate.role);
		const url = new URL(candidate.intent.href);
		const decision = yield* runPageCommit(ctx, {
			scope: candidate.scope,
			prepared,
			reason,
			next: previewPage({
				prepared,
				href: candidate.intent.href,
				historyEntryKey:
					candidate.role.kind === "push"
						? undefined
						: candidate.role.kind === "replace"
							? getCoreState(ctx).frame?.entryKey
							: candidate.role.arrived.entryKey,
				historyState: candidate.intent.historyState,
				reason,
			}),
			commitNowFn: () => {
				const coreState = getCoreState(ctx);
				if (
					checkScopeClosed(candidate.scope) ||
					getActiveCandidate(ctx) !== candidate ||
					coreState.lifecycle !== "ready" ||
					prepared.generation !== ctx.generation
				) {
					return undefined;
				}
				const frame = coreState.frame;
				const role = candidate.role;
				const historyEntry = selectHistoryEntryWrite(role);
				if (historyEntry.kind === "adopt") {
					const position = ctx.host.readHistoryEntry();
					if (
						Result.isSuccess(position) &&
						readDestination(new URL(position.success.href)) !==
							readDestination(url)
					) {
						return undefined;
					}
				} else if (frame?.entryKey !== undefined) {
					ctx.host.rememberScroll(
						frame.entryKey,
						ctx.host.readScrollPosition(),
					);
				}
				const isNewDestination =
					frame === undefined ||
					frame.destination !== readDestination(url);
				const committedExit: NavExit = Exit.succeed({
					kind: "committed",
					href: candidate.intent.href,
				});
				const committed = commitFrame(ctx, {
					prepared,
					beforePublishFn: () => {
						cancelActiveImmediateReconciliation(ctx);
						if (getActiveCandidate(ctx) === candidate) {
							ctx.host.clearPendingHostState();
							ctx.navMachine = transitionNav(ctx.navMachine, {
								kind: "vacate",
							});
						}
					},
					href: candidate.intent.href,
					historyState: candidate.intent.historyState,
					reason,
					documentUpdate:
						immediatePlan === undefined ? "apply" : "skip",
					historyEntry,
					scrollIntent: decideScrollIntent({
						intent: candidate.intent,
						url,
						restoreScroll:
							role.kind === "traversal"
								? role.restoreScroll
								: undefined,
						isNewDestination,
					}),
					stateFields: {
						nav: undefined,
						lastNavResult: committedExit,
					},
				});
				if (Result.isSuccess(committed)) {
					acceptCandidate(
						candidate,
						Exit.succeed({
							kind: "committed",
							href: committed.success.href,
						}),
					);
				}
				return committed;
			},
		});
		switch (decision.kind) {
			case "committed":
				return {
					kind: "committed",
					frame: decision.frame,
					prepared,
					immediatePlan,
				};
			case "cancelled":
				return { kind: "cancelled" };
			case "superseded":
				return { kind: "superseded" };
			case "failure":
				if (decision.stage === "document") {
					const unsettledTraversal =
						readUnsettledTraversal(candidate);
					const leaving =
						unsettledTraversal === undefined
							? undefined
							: {
									nav: {
										href: candidate.intent.href,
										source: selectNavSource(candidate.role),
										skipWorkIndicator:
											candidate.intent.skipWorkIndicator,
									},
									unsettledTraversal,
								};
					if (decision.historyWritten) {
						reloadDocument(ctx, decision.cause, leaving);
					} else {
						const historyEntry = selectHistoryEntryWrite(
							candidate.role,
						);
						if (historyEntry.kind === "write") {
							applyFreshness(
								ctx,
								retireDemand(
									ctx.freshness,
									Exit.fail(
										new RevalidationError({
											reason: "page",
											cause: decision.cause,
										}),
									),
								),
							);
							reportFailure(ctx, "nav", decision.cause);
							const loaded = ctx.host.leaveDocument({
								load: {
									kind: historyEntry.placement,
									href: candidate.intent.href,
								},
								pendingNav: leaving?.nav,
								unsettledTraversal: leaving?.unsettledTraversal,
							});
							if (Result.isFailure(loaded)) {
								reloadDocument(ctx, loaded.failure, leaving);
							}
						} else {
							reloadDocument(ctx, decision.cause, leaving);
						}
					}
				}
				return {
					kind: "failure",
					stage: decision.stage,
					cause: decision.cause,
				};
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

function finishCandidate(
	ctx: ClientCtx,
	candidate: Candidate,
	end: CandidateEnd,
): void {
	const completion = candidate.completion;
	if (completion.kind === "ended") {
		return;
	}
	const exit =
		completion.kind === "accepted" ? completion.exit : toNavExit(end);
	candidate.completion = { kind: "ended", exit };
	closeScope(candidate.scope);
	const role = candidate.role;
	const isTraversal =
		role.kind === "traversal" || role.kind === "redirected-traversal";
	const unsettledTraversal = readUnsettledTraversal(candidate);
	const shouldRecordResult =
		end.kind === "cancelled" || end.kind === "failure";
	const wasActive = getActiveCandidate(ctx) === candidate;
	let cancelResult: CancelTraversalResult | undefined;
	let pendingReloadLeaving:
		| {
				readonly nav: PendingNav;
				readonly unsettledTraversal: HostUnsettledTraversal;
		  }
		| undefined;
	if (wasActive) {
		const returnTraversal =
			end.kind === "cancelled"
				? unsettledTraversal
				: end.kind === "failure" &&
					  !isTraversal &&
					  end.stage !== "document"
					? candidate.unsettledTraversal
					: undefined;
		const leavingFromUnsettledTraversal =
			unsettledTraversal !== undefined &&
			(end.kind === "document-nav" ||
				(end.kind === "failure" &&
					(isTraversal || end.stage === "document")));
		if (returnTraversal !== undefined) {
			cancelResult = ctx.host.cancelTraversal(returnTraversal);
			ctx.navMachine = transitionNav(ctx.navMachine, { kind: "vacate" });
		} else if (leavingFromUnsettledTraversal) {
			if (
				end.kind === "failure" &&
				isTraversal &&
				end.stage !== "document"
			) {
				pendingReloadLeaving = {
					nav: {
						href: candidate.intent.href,
						source: selectNavSource(candidate.role),
						skipWorkIndicator: candidate.intent.skipWorkIndicator,
					},
					unsettledTraversal,
				};
			}
			ctx.navMachine = transitionNav(ctx.navMachine, { kind: "vacate" });
		} else {
			ctx.host.clearPendingHostState();
			ctx.navMachine = transitionNav(ctx.navMachine, { kind: "vacate" });
		}
		const attempt = getFreshnessAttempt(ctx.freshness);
		if (
			(end.kind === "cancelled" ||
				end.kind === "failure" ||
				end.kind === "superseded") &&
			attempt.phase === "running" &&
			attempt.executor === "navigation"
		) {
			ctx.freshness = abandonAttempt(ctx.freshness).facts;
		}
	}
	const currentFrame = getCoreState(ctx).frame;
	const replacedFrame: CommittedFrame | undefined =
		cancelResult?.kind === "replaced" && currentFrame !== undefined
			? {
					...currentFrame,
					entryKey: cancelResult.entry.entryKey,
					entryPosition: cancelResult.entry.position,
					entryNavigationIndex: cancelResult.entry.navigationIndex,
				}
			: undefined;
	if (wasActive || shouldRecordResult) {
		updateState(ctx, (state) => {
			const nextNav = deriveNavSlice({
				ctx,
				current: state.nav,
				fallbackLeaving: pendingReloadLeaving?.nav,
			});
			const nextLastNavResult = shouldRecordResult
				? exit
				: state.lastNavResult;
			const nextFrame =
				replacedFrame !== undefined &&
				state.lifecycle === "ready" &&
				state.frame.revision === replacedFrame.revision
					? replacedFrame
					: state.frame;
			const nextRevalidation = deriveRevalidationSlice({
				facts: ctx.freshness,
				current: state.revalidation,
			});
			if (
				nextNav === state.nav &&
				nextLastNavResult === state.lastNavResult &&
				nextFrame === state.frame &&
				nextRevalidation === state.revalidation
			) {
				return state;
			}
			return state.lifecycle === "ready" && nextFrame !== undefined
				? {
						...state,
						frame: nextFrame,
						nav: nextNav,
						lastNavResult: nextLastNavResult,
						revalidation: nextRevalidation,
					}
				: {
						...state,
						nav: nextNav,
						lastNavResult: nextLastNavResult,
						revalidation: nextRevalidation,
					};
		});
	}
	if (cancelResult?.kind === "failed") {
		reloadDocument(ctx, cancelResult.cause);
	}
	if (end.kind === "failure" && !isTraversal && end.stage !== "document") {
		reportFailure(ctx, "nav", end.cause);
	}
	if (end.kind === "committed" && end.immediatePlan !== undefined) {
		startImmediateReconciliation(ctx, {
			url: new URL(end.frame.href),
			historyState: end.frame.historyState,
			skipWorkIndicator: candidate.intent.skipWorkIndicator,
			plan: end.immediatePlan,
			committedFrame: end.frame,
		});
		if (completion.waiter !== undefined) {
			Deferred.doneUnsafe(completion.waiter, exit);
		}
		if (!end.immediatePlan.needsServerReconciliation) {
			maybeStartAttempt(ctx);
		}
		return;
	}
	settleFreshness(ctx, { candidate, end });
	if (end.kind === "committed") {
		ctx.immediatePacks.registerServerPacks(ctx, end.prepared);
	}
	if (end.kind === "failure" && isTraversal && end.stage !== "document") {
		reloadDocument(ctx, end.cause, pendingReloadLeaving);
	}
	if (completion.waiter !== undefined) {
		Deferred.doneUnsafe(completion.waiter, exit);
	}
	maybeStartAttempt(ctx);
}

function settleFreshness(
	ctx: ClientCtx,
	input: { readonly candidate: Candidate; readonly end: CandidateEnd },
): void {
	const { candidate, end } = input;
	const facts = ctx.freshness;
	const attempt = getFreshnessAttempt(facts);
	switch (end.kind) {
		case "committed": {
			if (end.frame.error !== undefined) {
				if (attempt.phase === "running") {
					applyFreshness(
						ctx,
						failAttempt(
							facts,
							Exit.fail(
								new RevalidationError({
									reason: "page",
									cause: end.frame.error.error,
								}),
							),
						),
					);
				}
				return;
			}
			applyFreshness(
				ctx,
				satisfyDemand(facts, { sequence: end.frame.readSequence }),
			);
			retainCommittedFrameOutputs(ctx, {
				frame: end.frame,
				generation: candidate.generation,
			});
			return;
		}
		case "superseded":
			if (
				getActiveCandidate(ctx) === undefined &&
				ctx.activeRevalidation === undefined
			) {
				applyFreshness(ctx, abandonAttempt(facts));
			}
			return;
		case "document-nav":
			applyFreshness(
				ctx,
				retireDemand(facts, Exit.succeed({ kind: "cancelled" })),
			);
			return;
		case "cancelled":
		case "failure":
			return;
	}
}
