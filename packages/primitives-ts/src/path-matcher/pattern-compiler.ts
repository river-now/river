import * as Result from "effect/Result";
import type {
	CompiledFlatPattern,
	CompiledNestedPattern,
	PatternSegment,
} from "./compiled-pattern.ts";

/*
Compiles an authored pattern in a given pattern language into a compiled
pattern, or returns a syntax error. The compiler interprets the language's
markers here; the matching step in `./index.ts` receives only compiled
patterns. Because this module has no side effects, bundlers can tree-shake the
compiler when an application imports only the matching functions.
*/

/**
 * The flat language: one dynamic-param prefix and one splat segment.
 * Each marker is a single non-whitespace code point other than a slash.
 */
export type FlatPatternLanguage = {
	readonly kind: "flat";
	/** Single non-whitespace, non-slash code point introducing a dynamic parameter segment. */
	readonly dynamicParamPrefix: string;
	/** Single non-whitespace, non-slash code point denoting a terminal splat segment. */
	readonly splatSegment: string;
};

/**
 * The nested language adds the segment that names a layout's index; that
 * segment is a non-empty static spelling with no slash or whitespace.
 */
export type NestedPatternLanguage = {
	readonly kind: "nested";
	/** Single non-whitespace, non-slash code point introducing a dynamic parameter segment. */
	readonly dynamicParamPrefix: string;
	/** Single non-whitespace, non-slash code point denoting a terminal splat segment. */
	readonly splatSegment: string;
	/** Non-empty static segment spelling that marks a nested layout's explicit index route. */
	readonly explicitIndexSegment: string;
};

type PatternLanguage = FlatPatternLanguage | NestedPatternLanguage;

/** Language configuration failed because `dynamicParamPrefix` is not one non-whitespace, non-slash code point. */
type InvalidDynamicParamPrefixError = {
	readonly kind: "invalid-dynamic-param-prefix";
	/** Invalid dynamic-parameter prefix supplied in the language options. */
	readonly dynamicParamPrefix: string;
};

/** Language configuration failed because `splatSegment` is not one non-whitespace, non-slash code point. */
type InvalidSplatSegmentError = {
	readonly kind: "invalid-splat-segment";
	/** Invalid splat marker supplied in the language options. */
	readonly splatSegment: string;
};

/** Language configuration failed because `explicitIndexSegment` is empty, contains slash/whitespace, or collides with another marker. */
type InvalidExplicitIndexSegmentError = {
	readonly kind: "invalid-explicit-index-segment";
	/** Invalid explicit index segment spelling supplied in the language options. */
	readonly explicitIndexSegment: string;
};

type PatternLanguageError =
	| InvalidDynamicParamPrefixError
	| InvalidSplatSegmentError
	| InvalidExplicitIndexSegmentError;

/** Authored pattern is an empty string. */
type EmptyPatternError = {
	readonly kind: "empty-pattern";
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Authored pattern does not start with `/`. */
type RelativePatternError = {
	readonly kind: "relative-pattern";
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Authored pattern contains consecutive slashes producing an empty segment. */
type RepeatedSlashPatternError = {
	readonly kind: "repeated-slash-pattern";
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Authored pattern contains JavaScript whitespace. */
type WhitespacePatternError = {
	readonly kind: "whitespace-pattern";
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Dynamic segment parameter name is not a valid identifier. */
type InvalidDynamicParamNameError = {
	readonly kind: "invalid-dynamic-param-name";
	/** Invalid parameter name extracted after `dynamicParamPrefix`. */
	readonly paramName: string;
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Authored pattern declares the same dynamic parameter name more than once. */
type RepeatedDynamicParamNameError = {
	readonly kind: "repeated-dynamic-param-name";
	/** Duplicated parameter name within the pattern. */
	readonly paramName: string;
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Splat segment appears before the end of the pattern. */
type NonterminalSplatError = {
	readonly kind: "nonterminal-splat";
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Nested pattern ends with a trailing `/` after a non-root segment. */
type NestedTrailingSlashPatternError = {
	readonly kind: "nested-trailing-slash-pattern";
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

/** Explicit index segment appears before the end of a nested pattern. */
type NonterminalIndexError = {
	readonly kind: "nonterminal-index";
	/** Authored pattern text that failed validation. */
	readonly pattern: string;
};

type PatternSyntaxError =
	| EmptyPatternError
	| RelativePatternError
	| RepeatedSlashPatternError
	| WhitespacePatternError
	| InvalidDynamicParamNameError
	| RepeatedDynamicParamNameError
	| NonterminalSplatError
	| NestedTrailingSlashPatternError
	| NonterminalIndexError;

/** Validation error returned when compiling a route pattern or pattern language fails. */
export type PatternCompileError = PatternSyntaxError | PatternLanguageError;

/** A pattern compile error as a sentence fragment that names the pattern or the language setting at fault. */
export function formatPatternCompileError(error: PatternCompileError): string {
	switch (error.kind) {
		case "empty-pattern":
			return "the pattern is empty";
		case "relative-pattern":
			return `pattern ${JSON.stringify(error.pattern)} must begin with /`;
		case "repeated-slash-pattern":
			return `pattern ${JSON.stringify(error.pattern)} contains an empty segment`;
		case "whitespace-pattern":
			return `pattern ${JSON.stringify(error.pattern)} contains whitespace`;
		case "invalid-dynamic-param-name":
			return `pattern ${JSON.stringify(error.pattern)} names a dynamic param ${JSON.stringify(error.paramName)}, which is not an identifier`;
		case "repeated-dynamic-param-name":
			return `pattern ${JSON.stringify(error.pattern)} names dynamic param ${JSON.stringify(error.paramName)} more than once`;
		case "nonterminal-splat":
			return `pattern ${JSON.stringify(error.pattern)} has a splat that is not its last segment`;
		case "nested-trailing-slash-pattern":
			return `nested pattern ${JSON.stringify(error.pattern)} cannot end with /`;
		case "nonterminal-index":
			return `pattern ${JSON.stringify(error.pattern)} has an index segment that is not its last segment`;
		case "invalid-dynamic-param-prefix":
			return `the dynamic param prefix ${JSON.stringify(error.dynamicParamPrefix)} is invalid`;
		case "invalid-splat-segment":
			return `the splat segment ${JSON.stringify(error.splatSegment)} is invalid`;
		case "invalid-explicit-index-segment":
			return `the index segment ${JSON.stringify(error.explicitIndexSegment)} is invalid`;
	}
}

const DYNAMIC_PARAM_NAME_PATTERN = /^[A-Za-z_][A-Za-z0-9_]*$/u;

/**
 * Parses an absolute flat pattern without normalizing or decoding its text.
 * Repeated slashes and JavaScript whitespace are rejected. Dynamic names use
 * ASCII identifier syntax and must be unique within the pattern. A splat must
 * be the final segment; a trailing slash is a distinct non-splat terminal.
 * Language and syntax failures return PatternCompileError.
 */
export function compileFlatPattern(input: {
	readonly pattern: string;
	readonly language: FlatPatternLanguage;
}): Result.Result<CompiledFlatPattern, PatternCompileError> {
	const { pattern } = input;
	const { dynamicParamPrefix, splatSegment } = input.language;
	const language: FlatPatternLanguage = {
		kind: "flat",
		dynamicParamPrefix,
		splatSegment,
	};
	const checked = validatePatternSyntax({ pattern, language });
	if (Result.isFailure(checked)) {
		return Result.fail(checked.failure);
	}
	const hasTrailingSlash = pattern.length > 1 && pattern.endsWith("/");
	const segments = parsePatternSegments({
		pattern,
		language,
		values: splitSegments(
			hasTrailingSlash ? pattern.slice(0, -1) : pattern,
		),
	});
	if (Result.isFailure(segments)) {
		return Result.fail(segments.failure);
	}
	if (hasTrailingSlash && segments.success.at(-1)?.kind === "splat") {
		return Result.fail({ kind: "nonterminal-splat", pattern });
	}
	return Result.succeed({
		kind: "flat",
		pattern,
		segments: segments.success,
		hasTrailingSlash,
	});
}

/**
 * Parses an absolute nested pattern under the supplied marker language.
 * The flat compiler's whitespace, slash, and dynamic-name rules also apply.
 * Non-root trailing slashes are rejected, and explicit index or splat segments
 * must be terminal. The compiler retains the authored spelling as its identity.
 */
export function compileNestedPattern(input: {
	readonly pattern: string;
	readonly language: NestedPatternLanguage;
}): Result.Result<CompiledNestedPattern, PatternCompileError> {
	const { pattern } = input;
	const { dynamicParamPrefix, splatSegment, explicitIndexSegment } =
		input.language;
	const language: NestedPatternLanguage = {
		kind: "nested",
		dynamicParamPrefix,
		splatSegment,
		explicitIndexSegment,
	};
	const checked = validatePatternSyntax({ pattern, language });
	if (Result.isFailure(checked)) {
		return Result.fail(checked.failure);
	}
	if (pattern.length > 1 && pattern.endsWith("/")) {
		return Result.fail({
			kind: "nested-trailing-slash-pattern",
			pattern,
		});
	}
	const segments = parsePatternSegments({
		pattern,
		language,
		values: splitSegments(pattern),
	});
	if (Result.isFailure(segments)) {
		return Result.fail(segments.failure);
	}
	return Result.succeed({
		kind: "nested",
		pattern,
		segments: segments.success,
	});
}

/** The language's markers and the pattern's shape as a whole, before its segments are read. */
function validatePatternSyntax(input: {
	readonly pattern: string;
	readonly language: PatternLanguage;
}): Result.Result<void, PatternCompileError> {
	const { pattern } = input;
	const { dynamicParamPrefix, splatSegment } = input.language;
	if (
		!testSingleNonWhitespaceCodePoint(dynamicParamPrefix) ||
		dynamicParamPrefix === "/"
	) {
		return Result.fail({
			kind: "invalid-dynamic-param-prefix",
			dynamicParamPrefix,
		});
	}
	if (
		!testSingleNonWhitespaceCodePoint(splatSegment) ||
		splatSegment === "/"
	) {
		return Result.fail({
			kind: "invalid-splat-segment",
			splatSegment,
		});
	}
	if (input.language.kind === "nested") {
		const { explicitIndexSegment } = input.language;
		if (
			explicitIndexSegment === "" ||
			explicitIndexSegment.includes("/") ||
			testForJsWhitespace(explicitIndexSegment) ||
			explicitIndexSegment === splatSegment ||
			explicitIndexSegment.startsWith(dynamicParamPrefix)
		) {
			return Result.fail({
				kind: "invalid-explicit-index-segment",
				explicitIndexSegment,
			});
		}
	}
	if (pattern === "") {
		return Result.fail({ kind: "empty-pattern", pattern });
	}
	if (!pattern.startsWith("/")) {
		return Result.fail({ kind: "relative-pattern", pattern });
	}
	if (pattern.includes("//")) {
		return Result.fail({ kind: "repeated-slash-pattern", pattern });
	}
	if (testForJsWhitespace(pattern)) {
		return Result.fail({ kind: "whitespace-pattern", pattern });
	}
	return Result.succeed(undefined);
}

/** The segment texts of an absolute pattern with no repeated slash; the root has none. */
function splitSegments(pattern: string): ReadonlyArray<string> {
	return pattern === "/" ? [] : pattern.slice(1).split("/");
}

function parsePatternSegments(input: {
	readonly pattern: string;
	readonly language: PatternLanguage;
	readonly values: ReadonlyArray<string>;
}): Result.Result<ReadonlyArray<PatternSegment>, PatternSyntaxError> {
	const { pattern, language, values } = input;
	const segments: Array<PatternSegment> = [];
	const paramNames = new Set<string>();
	for (const [index, value] of values.entries()) {
		const isTerminal = index === values.length - 1;
		if (
			language.kind === "nested" &&
			value === language.explicitIndexSegment
		) {
			if (!isTerminal) {
				return Result.fail({
					kind: "nonterminal-index",
					pattern,
				});
			}
			segments.push({ kind: "index" });
			continue;
		}
		if (value === language.splatSegment) {
			if (!isTerminal) {
				return Result.fail({
					kind: "nonterminal-splat",
					pattern,
				});
			}
			segments.push({ kind: "splat" });
			continue;
		}
		if (value.startsWith(language.dynamicParamPrefix)) {
			const paramName = value.slice(language.dynamicParamPrefix.length);
			if (!DYNAMIC_PARAM_NAME_PATTERN.test(paramName)) {
				return Result.fail({
					kind: "invalid-dynamic-param-name",
					paramName,
					pattern,
				});
			}
			if (paramNames.has(paramName)) {
				return Result.fail({
					kind: "repeated-dynamic-param-name",
					paramName,
					pattern,
				});
			}
			paramNames.add(paramName);
			segments.push({ kind: "dynamic", paramName });
			continue;
		}
		segments.push({ kind: "static", value });
	}
	return Result.succeed(segments);
}

function testForJsWhitespace(value: string): boolean {
	return /\s/u.test(value);
}

function testSingleNonWhitespaceCodePoint(value: string): boolean {
	return /^\S$/u.test(value);
}
