import * as Result from "effect/Result";
import type {
	CompiledFlatPattern,
	CompiledNestedPattern,
	CompiledPattern,
	PatternSegment,
} from "./compiled-pattern.ts";

export type {
	CompiledFlatPattern,
	CompiledNestedPattern,
	CompiledPattern,
	PatternSegment,
} from "./compiled-pattern.ts";
export {
	compileFlatPattern,
	compileNestedPattern,
	formatPatternCompileError,
	type FlatPatternLanguage,
	type NestedPatternLanguage,
	type PatternCompileError,
} from "./pattern-compiler.ts";

/*
Compiled patterns become a segment tree, and a path selects its best match.
The compiler in `./pattern-compiler.ts` parses authored patterns. Browser
applications can consume compiled patterns without including that compiler.

A flat matcher answers with one pattern. A nested matcher answers with the
chain of route patterns above the winning leaf, outermost first, each with
the parameters that its own pattern names.

Two patterns occupy the same matching position when they have the same static
segment text, dynamic segments in the same places, and the same final marker,
if any: a trailing slash or a splat for a flat pattern, and an index segment
or a splat for a nested pattern. Such patterns match the same paths, even
when their parameter names differ, so a matcher could select only one of
them. Batch constructors report every duplicate in a `DuplicatePositionError`.
Incremental registration reports each duplicate as it occurs.

Selection prefers a static child over a dynamic child over a splat at every
depth, and backtracks to the alternatives that it passed when the preferred
branch cannot complete. At the end of the path, a flat matcher prefers a
trailing-slash route when the path has one, then the plain route, then a
splat that may consume nothing (at the root, or after a trailing slash); a
nested matcher prefers the index, then the root splat, then the plain route.
*/

/**
 * Compare two patterns that match the same path, including winners of
 * separate flat and nested matchers. A negative value ranks the left
 * pattern first. Index markers and trailing slashes do not affect this order.
 */
export function compareMatchingPatterns(input: {
	readonly left: CompiledPattern;
	readonly right: CompiledPattern;
}): number {
	function rank(segment: PatternSegment | undefined): number {
		switch (segment?.kind) {
			case "static":
				return 1;
			case "dynamic":
				return 2;
			case "splat":
				return 3;
			case "index":
			case undefined:
				return 0;
		}
	}
	for (let i = 0; ; i++) {
		const left = rank(input.left.segments[i]);
		const right = rank(input.right.segments[i]);
		if (left !== right || left === 0) {
			return left - right;
		}
	}
}

type DynamicParams = Readonly<Record<string, string>>;

/** Result returned by `findBestMatch` when a flat pattern matches an input path. */
export type FlatMatch = {
	/** Authored pattern string of the matched route. */
	readonly pattern: string;
	/** Captured dynamic parameter values keyed by parameter name on a null-prototype record. */
	readonly dynamicParams: DynamicParams;
	/** Remaining path segments captured by a trailing splat segment, or an empty array. */
	readonly splatValues: ReadonlyArray<string>;
	/** The normalized path ends in a slash after its segments. */
	readonly hasTrailingSlash: boolean;
};

/** Describes one matched position in a nested match, including its pattern and the parameters that the pattern names. */
export type NestedMatch = {
	/** Authored pattern string of this matched position. */
	readonly pattern: string;
	/** Dynamic parameter values named by this position's pattern on a null-prototype record. */
	readonly dynamicParams: DynamicParams;
	/** Trailing path segments captured when this position is a splat leaf, or an empty array. */
	readonly splatValues: ReadonlyArray<string>;
};

/** Orders matched positions from outermost to innermost; the last position is the leaf that completed the path. */
export type NestedMatches = ReadonlyArray<NestedMatch>;

type MatcherKind = "flat" | "nested";
type TerminalKind = "route" | "trailing-route" | "splat" | "index";

/** Stores a compiled pattern in the segment tree with its parameters resolved to segment indexes. */
type TreePattern<Payload extends object> = {
	readonly payload: Payload;
	/** The pattern's registration index. */
	readonly registrationIndex: number;
	readonly pattern: string;
	readonly paramIndexes: ReadonlyArray<number>;
	readonly paramNames: ReadonlyArray<string>;
	readonly terminalKind: TerminalKind;
};

type SegmentNode<Payload extends object> = {
	readonly depth: number;
	readonly staticChildren: Map<string, SegmentNode<Payload>>;
	dynamicChild: SegmentNode<Payload> | null;
	indexPattern: TreePattern<Payload> | null;
	routePattern: TreePattern<Payload> | null;
	splatPattern: TreePattern<Payload> | null;
	trailingRoutePattern: TreePattern<Payload> | null;
};

type Tree<Payload extends object> = {
	readonly kind: MatcherKind;
	readonly root: SegmentNode<Payload>;
	/** Flat patterns made only of static segments, by their spelling, for an exact lookup before the walk. */
	readonly staticPatterns: ReadonlyMap<string, TreePattern<Payload>>;
};

const flatTree: unique symbol = Symbol("primitives-ts/path-matcher/flat");
const nestedTree: unique symbol = Symbol("primitives-ts/path-matcher/nested");

/** Immutable flat route matcher created by `createFlatMatcher`. */
export type FlatMatcher = { readonly [flatTree]: Tree<CompiledFlatPattern> };
/** Immutable nested route matcher created by `createNestedMatcher`. */
export type NestedMatcher = { readonly [nestedTree]: Tree<object> };
/** Immutable nested route matcher retaining a value per pattern, created by `createNestedValueMatcher`. */
export type NestedValueMatcher<Value> = {
	readonly [nestedTree]: Tree<{ readonly value: Value }>;
};

type AncestorLink<Payload extends object> = {
	readonly pattern: TreePattern<Payload>;
	readonly previous: AncestorLink<Payload> | null;
};

type NormalizedInputPath = {
	readonly hasTrailingSlash: boolean;
	readonly segments: ReadonlyArray<string>;
};

// A decoded JSON object can still be mutated through an alias. Only retain
// private, immutable copies for pattern lookups and registration removals.
function snapshotPattern(pattern: CompiledNestedPattern): CompiledNestedPattern;
function snapshotPattern(pattern: CompiledFlatPattern): CompiledFlatPattern;
function snapshotPattern(pattern: CompiledPattern): CompiledPattern {
	return Object.freeze({
		...pattern,
		segments: Object.freeze(
			pattern.segments.map((segment) => Object.freeze({ ...segment })),
		),
	});
}

type SearchAlternative<Payload extends object> =
	| {
			readonly kind: "node";
			readonly node: SegmentNode<Payload>;
			readonly segmentIndex: number;
			readonly ancestors: AncestorLink<Payload> | null;
	  }
	| {
			readonly kind: "splat";
			readonly pattern: TreePattern<Payload>;
			readonly segmentIndex: number;
			readonly ancestors: AncestorLink<Payload> | null;
	  };

const EMPTY_FIELDS = {};
const EMPTY_STRING_ARRAY: ReadonlyArray<string> = Object.freeze([]);

/**
 * A registered pattern that occupies the matching position of an earlier
 * registered pattern.
 */
export type DuplicatePosition<Pattern extends CompiledPattern> = {
	/** The pattern that was registered first at the position. */
	readonly earlierPattern: Pattern;
	/** The earlier pattern's registration index, counted from zero. */
	readonly earlierIndex: number;
	/** The pattern that was registered later at the same position. */
	readonly laterPattern: Pattern;
	/** The later pattern's registration index, counted from zero. */
	readonly laterIndex: number;
};

/**
 * Registered patterns occupy the matching positions of earlier registered
 * patterns, so each of them matches the same paths as an earlier pattern and
 * a matcher could select only one of the two.
 */
export type DuplicatePositionError<Pattern extends CompiledPattern> = {
	readonly kind: "duplicate-position";
	/** Each pattern that occupies the position of an earlier pattern, in registration order. */
	readonly duplicates: readonly [
		DuplicatePosition<Pattern>,
		...Array<DuplicatePosition<Pattern>>,
	];
};

/**
 * Builds a matcher over flat patterns, or returns every pattern that occupies
 * the position of an earlier pattern, as the module documentation describes.
 * The matcher does not check its input otherwise. Each compiled pattern must
 * come from compileFlatPattern, directly or through JSON, or from the
 * serialized output of the Rust `primitives_rs::path_matcher` compiler, which
 * has the same shape. Other data, such as a splat segment that is not last,
 * gives unspecified matches.
 */
export function createFlatMatcher(
	patterns: ReadonlyArray<CompiledFlatPattern>,
): Result.Result<FlatMatcher, DuplicatePositionError<CompiledFlatPattern>> {
	const tree = createTree(
		"flat",
		patterns,
		(pattern) => pattern,
		snapshotPattern,
	);
	return Result.map(tree, (value) => {
		return { [flatTree]: value };
	});
}

/**
 * Builds a matcher over nested patterns, or returns every pattern that
 * occupies the position of an earlier pattern, as the module documentation
 * describes. Compiled patterns have the same requirements as in
 * createFlatMatcher; each must come from compileNestedPattern or from the
 * Rust compiler's nested patterns.
 */
export function createNestedMatcher(
	patterns: ReadonlyArray<CompiledNestedPattern>,
): Result.Result<NestedMatcher, DuplicatePositionError<CompiledNestedPattern>> {
	const tree = createTree(
		"nested",
		patterns,
		(pattern) => pattern,
		() => EMPTY_FIELDS,
	);
	return Result.map(tree, (value) => {
		return { [nestedTree]: value };
	});
}

/**
 * Retains each value with its pattern. Duplicate positions and compiled
 * patterns have the same rules as in createNestedMatcher.
 */
export function createNestedValueMatcher<Value>(
	registrations: ReadonlyArray<{
		readonly pattern: CompiledNestedPattern;
		readonly value: Value;
	}>,
): Result.Result<
	NestedValueMatcher<Value>,
	DuplicatePositionError<CompiledNestedPattern>
> {
	const tree = createTree(
		"nested",
		registrations,
		(entry) => entry.pattern,
		(entry) => {
			return { value: entry.value };
		},
	);
	return Result.map(tree, (value) => {
		return { [nestedTree]: value };
	});
}

/**
 * Finds one complete flat match or returns undefined. Matching trims JavaScript
 * whitespace around the path, inserts a missing leading slash, and collapses
 * repeated slashes. It does not parse URLs, percent-decode segments, resolve dot
 * segments, or change case. Static segments precede dynamic segments and splats;
 * a preferred branch that cannot complete permits a less-specific alternative.
 * A trailing-slash terminal takes priority when the path has a trailing slash.
 */
export function findBestMatch(
	matcher: FlatMatcher,
	inputPath: string,
): FlatMatch | undefined {
	const found = matchFlat(matcher[flatTree], inputPath);
	if (found === undefined) {
		return undefined;
	}
	const { pattern, segments, splatStart, hasTrailingSlash } = found;
	return {
		pattern: pattern.pattern,
		dynamicParams: readDynamicParams(pattern, segments),
		splatValues: readSplatValues(pattern, segments, splatStart),
		hasTrailingSlash,
	};
}

/** Select the winning flat pattern without extracting parameters or splat values. */
export function findBestPattern(
	matcher: FlatMatcher,
	inputPath: string,
): CompiledFlatPattern | undefined {
	return matchFlat(matcher[flatTree], inputPath)?.pattern.payload;
}

/** A nested matcher that accepts additional registrations between lookups. */
export type IncrementalNestedValueMatcher<Value> = {
	/** Register a pattern and return a function that removes just this registration. Repeated removal is safe. */
	readonly register: (entry: {
		readonly pattern: CompiledNestedPattern;
		readonly value: Value;
	}) => Result.Result<() => void, DuplicatePosition<CompiledNestedPattern>>;
	/** Find the complete chain under the same rules as findNestedValueMatches. */
	readonly matchPath: (
		path: string,
	) => ReadonlyArray<NestedMatch & { readonly value: Value }> | undefined;
};

/**
 * Registers nested patterns one at a time. Each match uses all active
 * registrations, including ancestors registered after their descendants.
 * A duplicate leaves the matcher unchanged. Diagnostic indexes count all
 * registration attempts from zero. The same input rules apply as for
 * createNestedMatcher.
 */
export function createIncrementalNestedValueMatcher<
	Value,
>(): IncrementalNestedValueMatcher<Value> {
	const root = createSegmentNode<{ readonly value: Value }>(0);
	const tree = { kind: "nested" as const, root, staticPatterns: new Map() };
	const patterns = new Map<number, CompiledNestedPattern>();
	let nextIndex = 0;
	return {
		register: ({ pattern: supplied, value }) => {
			const pattern = snapshotPattern(supplied);
			const registrationIndex = nextIndex++;
			const earlier = insertPattern(
				root,
				pattern,
				toTreePattern({
					compiled: pattern,
					registrationIndex,
					payload: { value },
				}),
			);
			if (earlier !== null) {
				return Result.fail({
					earlierIndex: earlier.registrationIndex,
					earlierPattern: patterns.get(earlier.registrationIndex)!,
					laterIndex: registrationIndex,
					laterPattern: pattern,
				});
			}
			patterns.set(registrationIndex, pattern);
			return Result.succeed(() => {
				if (patterns.delete(registrationIndex)) {
					removeNestedPattern(root, pattern);
				}
			});
		},
		matchPath: (path) => matchNested(tree, path),
	};
}

/** Remove the terminal and prune every branch that no remaining pattern uses. */
function removeNestedPattern<Payload extends object>(
	root: SegmentNode<Payload>,
	pattern: CompiledNestedPattern,
): void {
	const ancestors: Array<SegmentNode<Payload>> = [];
	let node = root;
	for (const segment of pattern.segments) {
		if (segment.kind === "index" || segment.kind === "splat") {
			break;
		}
		ancestors.push(node);
		node =
			segment.kind === "static"
				? node.staticChildren.get(segment.value)!
				: node.dynamicChild!;
	}
	switch (pattern.segments.at(-1)?.kind) {
		case "index":
			node.indexPattern = null;
			break;
		case "splat":
			node.splatPattern = null;
			break;
		default:
			node.routePattern = null;
	}
	while (
		ancestors.length > 0 &&
		node.staticChildren.size === 0 &&
		node.dynamicChild === null &&
		node.routePattern === null &&
		node.indexPattern === null &&
		node.splatPattern === null
	) {
		node = ancestors.pop()!;
		const segment = pattern.segments[ancestors.length]!;
		if (segment.kind === "static") {
			node.staticChildren.delete(segment.value);
		} else {
			node.dynamicChild = null;
		}
	}
}

/**
 * Finds the complete winning chain from outermost registered ancestor to leaf.
 * Path normalization follows findBestMatch and also ignores a trailing slash.
 * Each match contains only its own named params; only a splat leaf receives
 * splat values. An index terminal wins at its parent path. A missing complete
 * match returns undefined rather than a partial ancestor chain.
 */
export function findNestedMatches(
	matcher: NestedMatcher,
	inputPath: string,
): NestedMatches | undefined {
	return matchNested(matcher[nestedTree], inputPath);
}

/** Returns the same ordered chain as findNestedMatches with each retained registration value. */
export function findNestedValueMatches<Value>(
	matcher: NestedValueMatcher<Value>,
	inputPath: string,
): ReadonlyArray<NestedMatch & { readonly value: Value }> | undefined {
	return matchNested(matcher[nestedTree], inputPath);
}

function matchFlat(tree: Tree<CompiledFlatPattern>, inputPath: string) {
	const exact = findExactStaticPattern(tree, inputPath);
	if (exact !== undefined) {
		return {
			pattern: exact,
			segments: EMPTY_STRING_ARRAY,
			splatStart: 0,
			hasTrailingSlash: inputPath.length > 1 && inputPath.endsWith("/"),
		};
	}
	const normalized = splitInputSegments(inputPath);
	const found = findTreeMatch(tree, normalized);
	if (found === null) {
		return undefined;
	}
	return {
		pattern: found.pattern,
		segments: normalized.segments,
		splatStart: found.splatStart,
		hasTrailingSlash: normalized.hasTrailingSlash,
	};
}

function matchNested<Payload extends object>(
	tree: Tree<Payload>,
	inputPath: string,
): ReadonlyArray<NestedMatch & Payload> | undefined {
	const segments = splitInputSegments(inputPath).segments;
	const found = findTreeMatch(tree, { hasTrailingSlash: false, segments });
	return found === null ? undefined : buildNestedMatches(found, segments);
}

function insertPattern<Payload extends object>(
	root: SegmentNode<Payload>,
	compiled: CompiledPattern,
	pattern: TreePattern<Payload>,
): TreePattern<Payload> | null {
	let node = root;

	for (const segment of compiled.segments) {
		if (segment.kind === "static") {
			let child = node.staticChildren.get(segment.value);
			if (child === undefined) {
				child = createSegmentNode(node.depth + 1);
				node.staticChildren.set(segment.value, child);
			}
			node = child;
		} else if (segment.kind === "dynamic") {
			if (node.dynamicChild === null) {
				node.dynamicChild = createSegmentNode(node.depth + 1);
			}
			node = node.dynamicChild;
		}
	}
	const earlier = readTerminalPattern(node, pattern.terminalKind);
	if (earlier !== null) {
		return earlier;
	}
	switch (pattern.terminalKind) {
		case "route":
			node.routePattern = pattern;
			break;
		case "trailing-route":
			node.trailingRoutePattern = pattern;
			break;
		case "splat":
			node.splatPattern = pattern;
			break;
		case "index":
			node.indexPattern = pattern;
	}
	return null;
}

function createTree<
	Registration,
	Pattern extends CompiledFlatPattern | CompiledNestedPattern,
	Payload extends object,
>(
	kind: MatcherKind,
	registrations: ReadonlyArray<Registration>,
	getPatternFn: (registration: Registration) => Pattern,
	getPayloadFn: (registration: Registration) => Payload,
): Result.Result<Tree<Payload>, DuplicatePositionError<Pattern>> {
	const root = createSegmentNode<Payload>(0);
	const staticPatterns = new Map<string, TreePattern<Payload>>();
	const duplicates: Array<DuplicatePosition<Pattern>> = [];
	for (const [registrationIndex, registration] of registrations.entries()) {
		const compiled = getPatternFn(registration);
		const pattern = toTreePattern({
			compiled,
			payload: getPayloadFn(registration),
			registrationIndex,
		});
		const earlier = insertPattern(root, compiled, pattern);
		if (earlier !== null) {
			duplicates.push({
				earlierPattern: getPatternFn(
					registrations[earlier.registrationIndex]!,
				),
				earlierIndex: earlier.registrationIndex,
				laterPattern: compiled,
				laterIndex: registrationIndex,
			});
			continue;
		}
		if (
			kind === "flat" &&
			pattern.paramIndexes.length === 0 &&
			pattern.terminalKind !== "splat"
		) {
			staticPatterns.set(pattern.pattern, pattern);
		}
	}
	const [firstDuplicate, ...otherDuplicates] = duplicates;
	return firstDuplicate === undefined
		? Result.succeed({ kind, root, staticPatterns })
		: Result.fail({
				kind: "duplicate-position",
				duplicates: [firstDuplicate, ...otherDuplicates],
			});
}

/** The pattern that ends at `node` with this terminal kind, if one does. */
function readTerminalPattern<Payload extends object>(
	node: SegmentNode<Payload>,
	terminalKind: TerminalKind,
): TreePattern<Payload> | null {
	switch (terminalKind) {
		case "route":
			return node.routePattern;
		case "trailing-route":
			return node.trailingRoutePattern;
		case "splat":
			return node.splatPattern;
		case "index":
			return node.indexPattern;
	}
}

function toTreePattern<Payload extends object>(input: {
	readonly compiled: CompiledFlatPattern | CompiledNestedPattern;
	readonly payload: Payload;
	readonly registrationIndex: number;
}): TreePattern<Payload> {
	const { compiled } = input;
	const paramIndexes: Array<number> = [];
	const paramNames: Array<string> = [];
	let consumedSegmentCount = 0;
	let terminalKind: TerminalKind =
		compiled.kind === "flat" && compiled.hasTrailingSlash
			? "trailing-route"
			: "route";
	for (const segment of compiled.segments) {
		if (segment.kind === "dynamic") {
			paramIndexes.push(consumedSegmentCount);
			paramNames.push(segment.paramName);
			consumedSegmentCount++;
		} else if (segment.kind === "static") {
			consumedSegmentCount++;
		} else {
			terminalKind = segment.kind;
		}
	}
	return {
		payload: input.payload,
		registrationIndex: input.registrationIndex,
		pattern: compiled.pattern,
		paramIndexes,
		paramNames,
		terminalKind,
	};
}

function createSegmentNode<Payload extends object>(
	depth: number,
): SegmentNode<Payload> {
	return {
		depth,
		dynamicChild: null,
		indexPattern: null,
		routePattern: null,
		splatPattern: null,
		staticChildren: new Map(),
		trailingRoutePattern: null,
	};
}

/** A flat path spelled exactly like a static pattern, or like one plus a trailing slash. */
function findExactStaticPattern(
	tree: Tree<CompiledFlatPattern>,
	path: string,
): TreePattern<CompiledFlatPattern> | undefined {
	const exact = tree.staticPatterns.get(path);
	if (exact !== undefined) {
		return exact;
	}
	if (path.length > 1 && path.endsWith("/") && !path.includes("//")) {
		return tree.staticPatterns.get(path.slice(0, -1));
	}
	return undefined;
}

type TreeMatch<Payload extends object> = {
	readonly ancestors: AncestorLink<Payload> | null;
	readonly pattern: TreePattern<Payload>;
	/** Records the index of the first segment that a splat consumed, or the segment count when the splat consumed no segments. */
	readonly splatStart: number;
};

function findTreeMatch<Payload extends object>(
	tree: Tree<Payload>,
	normalizedInput: NormalizedInputPath,
): TreeMatch<Payload> | null {
	let node = tree.root;
	let segmentIndex = 0;
	let ancestors: AncestorLink<Payload> | null = null;
	const alternatives: Array<SearchAlternative<Payload>> = [];

	for (;;) {
		if (segmentIndex === normalizedInput.segments.length) {
			const endMatch = findEndMatch({
				ancestors,
				hasTrailingSlash: normalizedInput.hasTrailingSlash,
				kind: tree.kind,
				node,
				segmentCount: normalizedInput.segments.length,
			});
			if (endMatch !== null) {
				return endMatch;
			}
		} else {
			const descendantAncestors: AncestorLink<Payload> | null =
				extendAncestorChain({
					ancestors,
					kind: tree.kind,
					node,
				});
			const inputSegment = normalizedInput.segments[segmentIndex]!;
			const staticChild = node.staticChildren.get(inputSegment);
			const dynamicChild = node.dynamicChild;
			const splatPattern = node.splatPattern;

			if (
				staticChild === undefined &&
				dynamicChild === null &&
				splatPattern !== null
			) {
				return {
					ancestors: descendantAncestors,
					pattern: splatPattern,
					splatStart: segmentIndex,
				};
			}

			if (splatPattern !== null) {
				alternatives.push({
					kind: "splat",
					pattern: splatPattern,
					segmentIndex,
					ancestors: descendantAncestors,
				});
			}
			if (staticChild !== undefined) {
				if (dynamicChild !== null) {
					alternatives.push({
						kind: "node",
						node: dynamicChild,
						segmentIndex: segmentIndex + 1,
						ancestors: descendantAncestors,
					});
				}
				node = staticChild;
				segmentIndex++;
				ancestors = descendantAncestors;
				continue;
			}
			if (dynamicChild !== null) {
				node = dynamicChild;
				segmentIndex++;
				ancestors = descendantAncestors;
				continue;
			}
		}

		const alternative = alternatives.pop();
		if (alternative === undefined) {
			return null;
		}
		if (alternative.kind === "splat") {
			return {
				ancestors: alternative.ancestors,
				pattern: alternative.pattern,
				splatStart: alternative.segmentIndex,
			};
		}
		node = alternative.node;
		segmentIndex = alternative.segmentIndex;
		ancestors = alternative.ancestors;
	}
}

function findEndMatch<Payload extends object>(input: {
	readonly ancestors: AncestorLink<Payload> | null;
	readonly hasTrailingSlash: boolean;
	readonly kind: MatcherKind;
	readonly node: SegmentNode<Payload>;
	readonly segmentCount: number;
}): TreeMatch<Payload> | null {
	const { node, segmentCount } = input;
	if (input.kind === "flat") {
		if (input.hasTrailingSlash && node.trailingRoutePattern !== null) {
			return {
				ancestors: null,
				pattern: node.trailingRoutePattern,
				splatStart: segmentCount,
			};
		}
		if (node.routePattern !== null) {
			return {
				ancestors: null,
				pattern: node.routePattern,
				splatStart: segmentCount,
			};
		}
		if (
			node.splatPattern !== null &&
			(node.depth === 0 || input.hasTrailingSlash)
		) {
			return {
				ancestors: null,
				pattern: node.splatPattern,
				splatStart: segmentCount,
			};
		}
		return null;
	}

	const descendantAncestors = extendAncestorChain(input);
	if (node.indexPattern !== null) {
		return {
			ancestors: descendantAncestors,
			pattern: node.indexPattern,
			splatStart: segmentCount,
		};
	}
	if (node.depth === 0 && node.splatPattern !== null) {
		return {
			ancestors: descendantAncestors,
			pattern: node.splatPattern,
			splatStart: segmentCount,
		};
	}
	if (node.routePattern !== null) {
		return {
			ancestors: input.ancestors,
			pattern: node.routePattern,
			splatStart: segmentCount,
		};
	}
	return null;
}

/** The ancestors of anything below `node`: its route pattern joins the chain in a nested tree. */
function extendAncestorChain<Payload extends object>(input: {
	readonly ancestors: AncestorLink<Payload> | null;
	readonly kind: MatcherKind;
	readonly node: SegmentNode<Payload>;
}): AncestorLink<Payload> | null {
	if (input.kind === "flat" || input.node.routePattern === null) {
		return input.ancestors;
	}
	return { pattern: input.node.routePattern, previous: input.ancestors };
}

function buildNestedMatches<Payload extends object>(
	match: TreeMatch<Payload>,
	segments: ReadonlyArray<string>,
): ReadonlyArray<NestedMatch & Payload> {
	const positions: Array<NestedMatch & Payload> = [
		{
			...match.pattern.payload,
			pattern: match.pattern.pattern,
			dynamicParams: readDynamicParams(match.pattern, segments),
			splatValues: readSplatValues(
				match.pattern,
				segments,
				match.splatStart,
			),
		},
	];
	let ancestor = match.ancestors;
	while (ancestor !== null) {
		positions.push({
			...ancestor.pattern.payload,
			pattern: ancestor.pattern.pattern,
			dynamicParams: readDynamicParams(ancestor.pattern, segments),
			splatValues: EMPTY_STRING_ARRAY,
		});
		ancestor = ancestor.previous;
	}
	positions.reverse();
	return positions;
}

/** The pattern's named params from the path's segments; a null-prototype record, so any name is an own property. */
function readDynamicParams<Payload extends object>(
	pattern: TreePattern<Payload>,
	segments: ReadonlyArray<string>,
): DynamicParams {
	const dynamicParams: Record<string, string> = Object.create(null);
	for (const [index, name] of pattern.paramNames.entries()) {
		dynamicParams[name] = segments[pattern.paramIndexes[index]!]!;
	}
	return dynamicParams;
}

function readSplatValues<Payload extends object>(
	pattern: TreePattern<Payload>,
	segments: ReadonlyArray<string>,
	splatStart: number,
): ReadonlyArray<string> {
	return pattern.terminalKind === "splat" && splatStart < segments.length
		? segments.slice(splatStart)
		: EMPTY_STRING_ARRAY;
}

function splitInputSegments(inputPath: string): NormalizedInputPath {
	const trimmed = inputPath.trim();
	const start = trimmed.startsWith("/") ? 1 : 0;
	const segments: Array<string> = [];
	let segmentStart = start;
	for (let index = start; index < trimmed.length; index++) {
		if (trimmed[index] !== "/") {
			continue;
		}
		if (index !== segmentStart) {
			segments.push(trimmed.slice(segmentStart, index));
		}
		segmentStart = index + 1;
	}
	if (segmentStart < trimmed.length) {
		segments.push(trimmed.slice(segmentStart));
	}
	const hasTrailingSlash = segments.length > 0 && trimmed.endsWith("/");
	return { hasTrailingSlash, segments };
}
