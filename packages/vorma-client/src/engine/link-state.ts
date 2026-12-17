import * as Option from "effect/Option";
import * as Result from "effect/Result";
import { DEFAULT_BASE_HREF } from "../protocol/contract.ts";
import { canonicalizeRequestPath } from "../protocol/path.ts";
import type { RuntimeApp } from "./generated-types.ts";
import type {
	NavTarget,
	PatternMatch,
	RawTarget,
	ViewPattern,
} from "./generated-types.ts";
import { resolveTargetHref } from "./targets.ts";
import type { ClientState } from "./types.ts";

/** Matching rules controlling how a link computes its active and pending states. */
export type LinkStateRules = {
	/** Reports neither active nor pending. */
	readonly skipMatching?: boolean | undefined;
	/** When true, exact matching also requires identical URL search parameters. */
	readonly includeSearch?: boolean | undefined;
	/** When true, exact matching also requires an identical URL hash fragment. */
	readonly includeHash?: boolean | undefined;
};

/** Active and pending matching status for a navigation link. */
export type LinkState = {
	/** Match status against the committed page URL and route patterns. */
	readonly active: { readonly exact: boolean; readonly ancestor: boolean };
	/** Match status against the currently pending navigation target, if any. */
	readonly pending: { readonly exact: boolean; readonly ancestor: boolean };
};

export const NO_LINK_MATCH: LinkState = {
	active: { exact: false, ancestor: false },
	pending: { exact: false, ancestor: false },
};

type ParsedHref = { readonly url: URL; readonly path: string | null };

/** Pre-parsed committed and pending navigation URLs shared across all link atoms for a single navigation state. */
export type ParsedLinkMatchFacts = {
	readonly committed: ParsedHref;
	readonly committedPatterns: ReadonlyArray<string>;
	readonly pending: ParsedHref | undefined;
};

function parseHref(href: string, base: string | URL): ParsedHref {
	const url = new URL(href, base);
	const path = canonicalizeRequestPath(url.pathname);
	return { url, path: Result.isSuccess(path) ? path.success : null };
}

function checkExactMatch(input: {
	readonly target: ParsedHref;
	readonly compared: ParsedHref;
	readonly rules: LinkStateRules;
}): boolean {
	const { target, compared, rules } = input;
	return (
		target.path !== null &&
		target.path === compared.path &&
		(rules.includeSearch !== true ||
			target.url.search === compared.url.search) &&
		(rules.includeHash !== true || target.url.hash === compared.url.hash)
	);
}

function checkAncestorMatch(input: {
	readonly target: ParsedHref;
	readonly compared: ParsedHref;
	readonly targetPattern: string | undefined;
	readonly comparedPatterns: ReadonlyArray<string> | undefined;
}): boolean {
	const { target, compared, targetPattern, comparedPatterns } = input;
	if (target.path === null || compared.path === null) {
		return false;
	}
	const prefix = target.path === "/" ? "/" : `${target.path}/`;
	return (
		target.path !== compared.path &&
		(prefix === "/" || compared.path.startsWith(prefix)) &&
		(targetPattern === undefined ||
			comparedPatterns === undefined ||
			comparedPatterns.includes(targetPattern))
	);
}

/** Parses committed and pending navigation hrefs once so multiple links can match without repeating URL parsing. */
export function parseLinkMatchFacts(input: {
	readonly committedHref: string;
	readonly committedPatterns: ReadonlyArray<string>;
	readonly pendingHref: string | undefined;
}): ParsedLinkMatchFacts | undefined {
	const committed = Result.try(() =>
		parseHref(input.committedHref, DEFAULT_BASE_HREF),
	);
	if (Result.isFailure(committed)) {
		return undefined;
	}
	const pendingResult =
		input.pendingHref === undefined
			? undefined
			: Result.try(() =>
					parseHref(input.pendingHref!, committed.success.url),
				);
	return {
		committed: committed.success,
		committedPatterns: input.committedPatterns,
		pending:
			pendingResult !== undefined &&
			Result.isSuccess(pendingResult) &&
			pendingResult.success.url.origin === committed.success.url.origin
				? pendingResult.success
				: undefined,
	};
}

/** Computes both `LinkState` and `isCurrentPage` (for `aria-current="page"`) against pre-parsed navigation facts. */
export function computeLinkStateWithCurrentPage(input: {
	readonly href: string;
	readonly targetPattern: string | undefined;
	readonly facts: ParsedLinkMatchFacts | undefined;
	readonly rules: LinkStateRules | undefined;
}): { readonly state: LinkState; readonly isCurrentPage: boolean } {
	const { facts, rules } = input;
	if (rules?.skipMatching === true || facts === undefined) {
		return { state: NO_LINK_MATCH, isCurrentPage: false };
	}
	const baseUrl = facts.committed.url;
	const parsed = Result.try(() => parseHref(input.href, baseUrl));
	if (
		Result.isFailure(parsed) ||
		parsed.success.url.origin !== baseUrl.origin
	) {
		return { state: NO_LINK_MATCH, isCurrentPage: false };
	}
	const appliedRules: LinkStateRules = rules ?? {};
	const targetHref = parsed.success;
	const pendingHref = facts.pending;
	const state: LinkState = {
		active: {
			exact: checkExactMatch({
				target: targetHref,
				compared: facts.committed,
				rules: appliedRules,
			}),
			ancestor: checkAncestorMatch({
				target: targetHref,
				compared: facts.committed,
				targetPattern: input.targetPattern,
				comparedPatterns: facts.committedPatterns,
			}),
		},
		pending: {
			exact:
				pendingHref !== undefined &&
				checkExactMatch({
					target: targetHref,
					compared: pendingHref,
					rules: appliedRules,
				}),
			ancestor:
				pendingHref !== undefined &&
				checkAncestorMatch({
					target: targetHref,
					compared: pendingHref,
					targetPattern: input.targetPattern,
					comparedPatterns: undefined,
				}),
		},
	};
	const isCurrentPage = checkExactMatch({
		target: targetHref,
		compared: facts.committed,
		rules: { ...appliedRules, includeSearch: true, includeHash: false },
	});
	return { state, isCurrentPage };
}

/**
 * The active and pending facts of a target under its rules. A target that
 * cannot be encoded, another origin, and a target with rules that skip matching are
 * neither active nor pending.
 */
export function getLinkState(
	state: ClientState<RuntimeApp>,
	target: NavTarget<RuntimeApp>,
	rules?: LinkStateRules,
): LinkState {
	const runtimeTarget = target as RawTarget;
	const resolved = resolveTargetHref(runtimeTarget);
	if (Result.isFailure(resolved)) {
		return NO_LINK_MATCH;
	}
	const facts = parseLinkMatchFacts({
		committedHref: state.page.href,
		committedPatterns: state.page.matches.map((match) => match.pattern),
		pendingHref: state.nav?.href,
	});
	return computeLinkStateWithCurrentPage({
		href: resolved.success,
		targetPattern: runtimeTarget.pattern,
		facts,
		rules,
	}).state;
}

/** The match for a pattern in the committed page, with its exact types. */
export function getPatternMatch<Pattern extends ViewPattern<RuntimeApp>>(
	state: ClientState<RuntimeApp>,
	pattern: Pattern,
): Option.Option<PatternMatch<RuntimeApp, Pattern>> {
	const found = state.page.matches.find(
		(match) => match.pattern === pattern,
	) as PatternMatch<RuntimeApp, Pattern> | undefined;
	return Option.fromNullishOr(found);
}
