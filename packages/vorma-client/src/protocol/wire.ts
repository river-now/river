import * as Result from "effect/Result";
import type {
	CompiledNestedPattern,
	PatternSegment,
} from "primitives-ts/path-matcher";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import type { RedirectStatus, TransitionMode } from "./contract.ts";
import {
	DOCUMENT_PROTOCOL,
	HTTP_PROTOCOL,
	IMMEDIATE_PACK_PROTOCOL,
	TRANSITION_MODE_PROTOCOL,
} from "./contract.ts";
import { canonicalizeRequestPath, decodePathSegment } from "./path.ts";
import type { SearchObjectShape, SearchShape } from "./search.ts";
import { readClientOnlySearchShape, readSearchShape } from "./search.ts";

/*
The payloads that the server writes, read from `JSON.parse` output. Every
reader checks the structure that the client relies on and returns an error for
a payload that is not the server's shape; a reader asserts a decoded type for
a value only after it has checked the value's structure. A field that the server
omits when it is empty is read as empty, as the server's omission rules define.
Wire JSON property names use camelCase.
*/

export type PayloadReadError = {
	readonly kind: "payload-read-error";
	readonly path: string;
	readonly expected: string;
};

export type HeadElement = {
	readonly tag: string;
	readonly attrs?: Readonly<Record<string, string>>;
	readonly html?: string;
	/** Individual CSS rules for structured styles in navigation responses. */
	readonly cssRules?: ReadonlyArray<string>;
};

/**
 * A raw HTML head item. Its key is 32 lowercase hexadecimal characters, which
 * the server computes; equal items have equal keys.
 */
export type HeadRawHtml = { readonly rawHtml: string; readonly key: string };

/** Whether the text is a 32-character lowercase hexadecimal key. */
export function checkHexKey32(text: string): boolean {
	return /^[0-9a-f]{32}$/.test(text);
}

/** Whether the text is a canonical destination (absolute path and optional non-empty query without a fragment). */
function checkCanonicalDestination(text: string): boolean {
	if (!text.startsWith("/") || text.includes("#")) {
		return false;
	}
	const queryIndex = text.indexOf("?");
	return queryIndex === -1 || queryIndex < text.length - 1;
}

export type HeadItem = HeadElement | HeadRawHtml;

export type DocumentAttrs = {
	readonly html: Readonly<Record<string, string>>;
	readonly head: Readonly<Record<string, string>>;
	readonly body: Readonly<Record<string, string>>;
};

/** A failure that the server answered: its status and, when public, its declared error or rejection. */
export type ServerFailure =
	| {
			readonly kind: "declared-error";
			readonly status: number;
			readonly declaredError: unknown;
	  }
	| {
			readonly kind: "rejection";
			readonly status: number;
			readonly clientMsg: string;
	  }
	| { readonly kind: "undeclared-failure"; readonly status: number };

/** An independent error module and the styles of its component. */
export type ErrorViewAssets = {
	readonly pattern: string;
	readonly importUrl: string;
	readonly cssBundles?: ReadonlyArray<string>;
};

/** Bundled hosts resolve an error component from its route pattern alone. */
export type ErrorViewReference =
	| ErrorViewAssets
	| {
			readonly pattern: string;
			readonly importUrl?: never;
			readonly cssBundles?: never;
	  };

/** A server failure and the first route position that did not render. */
export type PageServerFailure = ServerFailure & {
	readonly errorView?: ErrorViewReference;
	readonly positionIndex: number;
};

/** A field of a route record that the server writes or omits, so that a present `null` differs from an absent field. */
export type RouteRecordField =
	| { readonly kind: "absent" }
	| { readonly kind: "present"; readonly value: unknown };

export type RouteRecord = {
	/** Opaque server proof for this exact input and output. Never application data. */
	readonly coherenceToken?: string;
	readonly errorView?: ErrorViewReference;
	/** Static styles in this view's cascade order. */
	readonly cssBundles?: ReadonlyArray<string>;
	readonly pattern: string;
	readonly params: Readonly<Record<string, string>>;
	readonly splatValues: ReadonlyArray<string>;
	readonly searchShape: SearchShape | undefined;
	/** The search that the server parsed for the position's loader; the server writes it for a position with a search shape. */
	readonly searchInput: RouteRecordField;
	/** Explicitly declared client-only search parameter shape that the browser may update locally without a server round trip. */
	readonly clientOnlySearchShape: SearchObjectShape | undefined;

	/** Navigation transition mode declared for this route position; defaults to `"blocking"`. */
	readonly transitionMode: TransitionMode;
	/** Whether this route position executes a Rust server loader. */
	readonly hasServerLoader: boolean;
	/** Each navigation requires a server check for this position. */
	readonly requiresServerRead?: boolean;
	/** The loader output; absent for a position without one, and present as `null` for a JSON null output. */
	readonly serverOutput: RouteRecordField;
} & (
	| {
			/** The browser module URL, or null for a route without a client definition. */
			readonly moduleUrl: string | null;
			readonly requiresResidentView?: never;
	  }
	| {
			/** A bundled host must provide the declared client view locally. */
			readonly requiresResidentView: true;
			readonly moduleUrl: null;
	  }
);

type PackResolution = typeof IMMEDIATE_PACK_PROTOCOL.resolution;
/** Conservative masks over canonical segment length and the first and last ASCII bytes. Position 0 tests path depth. */
export type PackPathGuard = readonly [
	position: number,
	lengths: number,
	starts: number,
	ends: number,
	needsSeparator: boolean,
];
/** A sorted member position with cascade-ordered view and error stylesheet indices. */
export type PackStyles = readonly [
	position: number,
	view: ReadonlyArray<number>,
	error: ReadonlyArray<number>,
];
export type ImmediatePackRoute = {
	/** Delegate any ambiguous path to Rust before starting local work. */
	readonly pathGuards?: ReadonlyArray<PackPathGuard>;
	/** Reconcile with task middleware even when no server output is missing. */
	readonly serverCheck?: boolean;
	readonly errorView?: ErrorViewAssets;
	/** Static styles in this view's cascade order. */
	readonly cssBundles?: ReadonlyArray<string>;
	/** How the client may resolve this route when it matches a destination. */
	readonly resolution: PackResolution[keyof PackResolution];
	readonly pattern: string;
	readonly compiledPattern: CompiledNestedPattern;
	readonly hasServerLoader: boolean;
	/** Each navigation requires a server check for this position. */
	readonly requiresServerRead?: boolean;
	readonly searchShape: SearchShape | undefined;
	readonly clientOnlySearchShape: SearchObjectShape | undefined;
};

export type ImmediatePack = {
	readonly id: string;
	readonly shellPattern: string;
	readonly importUrl: string;
	readonly depUrls: ReadonlyArray<string>;
	readonly cssBundleUrls: ReadonlyArray<string>;
	readonly styles?: ReadonlyArray<PackStyles>;
};

export type PagePayload = {
	readonly coherence?: { readonly livePath?: string };
	readonly guaranteedPrefixLength: number;
	/** Successful positions only. A failure follows the last record. */
	readonly routes: ReadonlyArray<RouteRecord>;
	readonly failure: PageServerFailure | undefined;
	readonly immediatePacks: ReadonlyArray<ImmediatePack>;
};

export type NavPayload = PagePayload & {
	readonly head: ReadonlyArray<HeadItem>;
	readonly documentAttrs: DocumentAttrs;
	readonly modulePreloadUrls: ReadonlyArray<string>;
	readonly cssBundles: ReadonlyArray<string>;
};

/** A page's assets that an asset preload request discloses, beyond the client entry's own. */
export type AssetPreloadPayload = {
	/** Each disclosed view module and its static dependencies. */
	readonly moduleUrls: ReadonlyArray<string>;
	/** The stylesheet bundles of the disclosed views. */
	readonly cssBundles: ReadonlyArray<string>;
};

/** Server data types and wire encoding expected by a compiled client. */
export type ClientContract = {
	/** Vorma wire encoding understood by this client. */
	readonly protocolVersion: string;
	/** Page and loader declarations the UI was checked against. */
	readonly contractVersion: string;
	/** Version of the reserved live subscription operation. */
	readonly liveVersion: string;
};

export type BootstrapPayload = PagePayload &
	ClientContract & {
		/** The document may supply the first page only. */
		readonly prohibitsReuse?: true;
		readonly clientBuildId: string;
		readonly runtimeVersion: string;
		readonly destination: string | undefined;
		readonly documentAttrs: DocumentAttrs;
		readonly devMode: boolean;
	};

function failRead(input: {
	readonly path: string;
	readonly expected: string;
}): Result.Result<never, PayloadReadError> {
	return Result.fail({
		kind: "payload-read-error",
		path: input.path,
		expected: input.expected,
	});
}

type JsonRecord = Readonly<Record<string, unknown>>;

function readRecord(
	value: unknown,
	path: string,
): Result.Result<JsonRecord, PayloadReadError> {
	return typeof value === "object" && value !== null && !Array.isArray(value)
		? Result.succeed(value as JsonRecord)
		: failRead({ path, expected: "an object" });
}

function readStringRecord(
	value: unknown,
	path: string,
): Result.Result<Readonly<Record<string, string>>, PayloadReadError> {
	const record = readRecord(value, path);
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	for (const [name, entry] of Object.entries(record.success)) {
		if (typeof entry !== "string") {
			return failRead({ path: `${path}.${name}`, expected: "a string" });
		}
	}
	return Result.succeed(record.success as Readonly<Record<string, string>>);
}

function readStringArray(
	value: unknown,
	path: string,
): Result.Result<ReadonlyArray<string>, PayloadReadError> {
	if (!Array.isArray(value)) {
		return failRead({ path, expected: "an array" });
	}
	for (const [index, entry] of value.entries()) {
		if (typeof entry !== "string") {
			return failRead({
				path: `${path}[${index}]`,
				expected: "a string",
			});
		}
	}
	return Result.succeed(value as ReadonlyArray<string>);
}

function readOptionalStringArray(
	record: JsonRecord,
	name: string,
	basePath = "$",
): Result.Result<ReadonlyArray<string>, PayloadReadError> {
	return record[name] === undefined
		? Result.succeed([])
		: readStringArray(record[name], `${basePath}.${name}`);
}

function readErrorView(
	fields: JsonRecord,
	basePath: string,
	expectedPattern?: string,
): Result.Result<{ readonly errorView?: ErrorViewAssets }, PayloadReadError> {
	const value = fields["errorView"];
	if (value === undefined) {
		return Result.succeed({});
	}
	const path = `${basePath}.errorView`;
	const record = readRecord(value, path);
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const pattern = record.success["pattern"];
	const importUrl = record.success["importUrl"];
	if (
		typeof pattern !== "string" ||
		pattern === "" ||
		(expectedPattern !== undefined && pattern !== expectedPattern)
	) {
		return failRead({
			path: `${path}.pattern`,
			expected: expectedPattern ?? "a nonempty route pattern",
		});
	}
	if (typeof importUrl !== "string" || importUrl === "") {
		return failRead({
			path: `${path}.importUrl`,
			expected: "a nonempty module URL",
		});
	}
	const css = readOptionalStringArray(record.success, "cssBundles", path);
	if (Result.isFailure(css)) {
		return Result.fail(css.failure);
	}
	return Result.succeed({
		errorView: { pattern, importUrl, cssBundles: css.success },
	});
}

const REDIRECT_STATUSES: ReadonlyMap<string, RedirectStatus> = new Map(
	HTTP_PROTOCOL.redirectStatuses.map((status) => [String(status), status]),
);

/** Reads the redirect status header, which the server writes as the status's decimal digits. */
export function readRedirectStatus(
	value: string | null,
): Result.Result<RedirectStatus, PayloadReadError> {
	const status = value === null ? undefined : REDIRECT_STATUSES.get(value);
	return status === undefined
		? failRead({ path: "$", expected: "one of 302, 303, 307, or 308" })
		: Result.succeed(status);
}

/**
 * Reads the segments of a compiled pattern, in the order that the path matcher
 * requires: a splat or index segment only at the end, a static segment with a
 * value, and dynamic segments with distinct, nonempty param names.
 */
function readSegments(
	value: unknown,
	path: string,
): Result.Result<ReadonlyArray<PatternSegment>, PayloadReadError> {
	if (!Array.isArray(value)) {
		return failRead({ path, expected: "an array" });
	}
	const segments: Array<PatternSegment> = [];
	const paramNames = new Set<string>();
	for (const [index, entry] of value.entries()) {
		const segmentPath = `${path}[${index}]`;
		const previous = segments.at(-1);
		if (previous?.kind === "splat" || previous?.kind === "index") {
			return failRead({
				path: segmentPath,
				expected: "no segment after a splat or index segment",
			});
		}
		const record = readRecord(entry, segmentPath);
		if (Result.isFailure(record)) {
			return Result.fail(record.failure);
		}
		const kind = record.success["kind"];
		if (kind === "static") {
			const staticValue = record.success["value"];
			if (typeof staticValue !== "string" || staticValue === "") {
				return failRead({
					path: `${segmentPath}.value`,
					expected: "a nonempty string",
				});
			}
			segments.push({ kind, value: staticValue });
		} else if (kind === "dynamic") {
			const paramName = record.success["paramName"];
			if (
				typeof paramName !== "string" ||
				paramName === "" ||
				paramNames.has(paramName)
			) {
				return failRead({
					path: `${segmentPath}.paramName`,
					expected:
						"a nonempty string that no other segment of the pattern names",
				});
			}
			paramNames.add(paramName);
			segments.push({ kind, paramName });
		} else if (kind === "splat" || kind === "index") {
			segments.push({ kind });
		} else {
			return failRead({
				path: `${segmentPath}.kind`,
				expected: "a pattern segment kind",
			});
		}
	}
	return Result.succeed(segments);
}

const coherenceFields = HTTP_PROTOCOL.coherence.fields;

export function checkCoherenceToken(value: unknown): value is string {
	return (
		typeof value === "string" &&
		value.length > 0 &&
		value.length <= HTTP_PROTOCOL.coherence.maxTokenBytes &&
		!/[^A-Za-z0-9_-]/.test(value)
	);
}

function readRouteRecord(
	value: unknown,
	path: string,
	submitted: RouteRecord | undefined,
): Result.Result<RouteRecord, PayloadReadError> {
	const record = readRecord(value, path);
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const fields = record.success;
	const pattern = fields["pattern"];
	if (typeof pattern !== "string") {
		return failRead({ path: `${path}.pattern`, expected: "a string" });
	}
	const params =
		fields["params"] === undefined
			? Result.succeed({} as Readonly<Record<string, string>>)
			: readStringRecord(fields["params"], `${path}.params`);
	if (Result.isFailure(params)) {
		return Result.fail(params.failure);
	}
	const splatValues =
		fields["splatValues"] === undefined
			? Result.succeed([] as ReadonlyArray<string>)
			: readStringArray(fields["splatValues"], `${path}.splatValues`);
	if (Result.isFailure(splatValues)) {
		return Result.fail(splatValues.failure);
	}
	let searchShape: SearchShape | undefined;
	if (fields["searchShape"] !== undefined) {
		const shape = readSearchShape(
			fields["searchShape"],
			`${path}.searchShape`,
		);
		if (Result.isFailure(shape)) {
			return failRead({
				path: `${path}.searchShape`,
				expected: shape.failure,
			});
		}
		searchShape = shape.success;
	}
	const moduleUrl = fields["importUrl"];
	if (moduleUrl !== null && typeof moduleUrl !== "string") {
		return failRead({
			path: `${path}.importUrl`,
			expected: "a string or null",
		});
	}
	let clientOnlySearchShape: SearchObjectShape | undefined;
	if (fields["clientOnlySearchShape"] !== undefined) {
		const shape = readClientOnlySearchShape(
			fields["clientOnlySearchShape"],
			`${path}.clientOnlySearchShape`,
		);
		if (Result.isFailure(shape)) {
			return failRead({
				path: `${path}.clientOnlySearchShape`,
				expected: shape.failure,
			});
		}
		clientOnlySearchShape = shape.success;
	}
	let transitionMode: TransitionMode = TRANSITION_MODE_PROTOCOL.blocking;
	if (fields["transitionMode"] !== undefined) {
		const rawMode = fields["transitionMode"];
		if (
			rawMode !== TRANSITION_MODE_PROTOCOL.blocking &&
			rawMode !== TRANSITION_MODE_PROTOCOL.immediate
		) {
			return failRead({
				path: `${path}.transitionMode`,
				expected: `"${TRANSITION_MODE_PROTOCOL.blocking}" or "${TRANSITION_MODE_PROTOCOL.immediate}"`,
			});
		}
		transitionMode = rawMode;
	}
	const rawHasServerLoader = fields["hasServerLoader"];
	const requiresServerRead = fields[HTTP_PROTOCOL.requiresServerRead];
	if (
		requiresServerRead !== undefined &&
		(requiresServerRead !== true || rawHasServerLoader !== true)
	) {
		return failRead({
			path: `${path}.${HTTP_PROTOCOL.requiresServerRead}`,
			expected: "a required check for a server loader",
		});
	}
	if (
		rawHasServerLoader !== undefined &&
		typeof rawHasServerLoader !== "boolean"
	) {
		return failRead({
			path: `${path}.hasServerLoader`,
			expected: "a boolean",
		});
	}
	const coherenceToken = fields[coherenceFields.token];
	const unchanged = fields[coherenceFields.unchanged];
	const searchInput = readRouteRecordField(fields, "searchInput");
	const output = readRouteRecordField(fields, "serverOutput");
	if (
		unchanged !== undefined &&
		(unchanged !== true ||
			output.kind !== "absent" ||
			coherenceToken === undefined ||
			submitted?.coherenceToken !== coherenceToken ||
			submitted.pattern !== pattern ||
			submitted.transitionMode !== transitionMode ||
			!compareValuesForStructuralEquality({
				left: submitted.params,
				right: params.success,
			}) ||
			!compareValuesForStructuralEquality({
				left: submitted.splatValues,
				right: splatValues.success,
			}) ||
			!compareValuesForStructuralEquality({
				left: submitted.searchInput,
				right: searchInput,
			}))
	) {
		return failRead({
			path,
			expected:
				"an unchanged result matching the submitted position, token and inputs",
		});
	}
	const serverOutput = unchanged === true ? submitted!.serverOutput : output;
	const hasServerLoader =
		rawHasServerLoader !== undefined
			? rawHasServerLoader
			: serverOutput.kind === "present";
	if (
		coherenceToken !== undefined &&
		(!checkCoherenceToken(coherenceToken) ||
			!hasServerLoader ||
			serverOutput.kind !== "present")
	) {
		return failRead({
			path,
			expected: "a coherence token associated with a server result",
		});
	}
	const cssBundles = readOptionalStringArray(fields, "cssBundles", path);
	if (Result.isFailure(cssBundles)) {
		return Result.fail(cssBundles.failure);
	}
	const errorView = readErrorView(fields, path, pattern);
	if (Result.isFailure(errorView)) {
		return Result.fail(errorView.failure);
	}
	return Result.succeed({
		...errorView.success,
		pattern,
		...(cssBundles.success.length === 0
			? {}
			: { cssBundles: cssBundles.success }),
		params: params.success,
		splatValues: splatValues.success,
		searchShape,
		searchInput,
		...(coherenceToken === undefined ? {} : { coherenceToken }),
		clientOnlySearchShape,
		moduleUrl,
		transitionMode,
		...(requiresServerRead === true ? { requiresServerRead } : {}),
		hasServerLoader,
		serverOutput,
	});
}

function readRouteRecordField(
	fields: JsonRecord,
	name: string,
): RouteRecordField {
	return Object.hasOwn(fields, name)
		? { kind: "present", value: fields[name] }
		: { kind: "absent" };
}

function readFailureFields(
	fields: JsonRecord,
	path: string,
): Result.Result<ServerFailure, PayloadReadError> {
	const status = fields["status"];
	if (
		typeof status !== "number" ||
		!Number.isInteger(status) ||
		status < 400 ||
		status > 599
	) {
		return failRead({
			path: `${path}.status`,
			expected: "an HTTP failure status from 400 to 599",
		});
	}
	if (Object.hasOwn(fields, "declaredError")) {
		if (Object.hasOwn(fields, "rejection")) {
			return failRead({
				path,
				expected: "at most one public error variant",
			});
		}
		return Result.succeed({
			kind: "declared-error",
			status,
			declaredError: fields["declaredError"],
		});
	}
	if (Object.hasOwn(fields, "rejection")) {
		const rejection = readRecord(fields["rejection"], `${path}.rejection`);
		if (Result.isFailure(rejection)) {
			return Result.fail(rejection.failure);
		}
		const clientMsg = rejection.success["clientMsg"];
		if (typeof clientMsg !== "string") {
			return failRead({
				path: `${path}.rejection.clientMsg`,
				expected: "a string",
			});
		}
		return Result.succeed({ kind: "rejection", status, clientMsg });
	}
	return Result.succeed({ kind: "undeclared-failure", status });
}

function readCompiledPattern(
	value: unknown,
	path: string,
	fallbackPattern: string,
): Result.Result<CompiledNestedPattern, PayloadReadError> {
	const compiled = readRecord(value, path);
	if (Result.isFailure(compiled)) {
		return Result.fail(compiled.failure);
	}
	const compiledPatternText = compiled.success["pattern"];
	if (
		compiledPatternText !== undefined &&
		typeof compiledPatternText !== "string"
	) {
		return failRead({
			path: `${path}.pattern`,
			expected: "a string",
		});
	}
	const resolvedPattern = compiledPatternText ?? fallbackPattern;
	if (resolvedPattern === "") {
		return failRead({
			path: `${path}.pattern`,
			expected: "a nonempty string",
		});
	}
	const segments = readSegments(
		compiled.success["segments"],
		`${path}.segments`,
	);
	if (Result.isFailure(segments)) {
		return Result.fail(segments.failure);
	}
	return Result.succeed({
		kind: "nested",
		pattern: resolvedPattern,
		segments: segments.success,
	});
}

function checkUnsigned(value: unknown): value is number {
	return (
		typeof value === "number" &&
		Number.isInteger(value) &&
		value >= 0 &&
		value <= 0xffff_ffff
	);
}
function checkPathGuards(
	value: unknown,
	segments: number,
): value is ReadonlyArray<PackPathGuard> {
	return (
		Array.isArray(value) &&
		value.length <= segments * 2 + 1 &&
		value.every((guard) => {
			if (!Array.isArray(guard) || guard.length !== 5) {
				return false;
			}
			const [index, lengths, starts, ends, separator] = guard;
			return (
				checkUnsigned(index) &&
				index <= segments &&
				checkUnsigned(lengths) &&
				lengths !== 0 &&
				checkUnsigned(starts) &&
				checkUnsigned(ends) &&
				typeof separator === "boolean" &&
				(index === 0
					? starts === 0 && ends === 0 && !separator
					: starts !== 0 && ends !== 0)
			);
		})
	);
}
function checkPackStyles(
	value: unknown,
	count: number,
): value is ReadonlyArray<PackStyles> {
	if (!Array.isArray(value)) {
		return false;
	}
	let previous = -1;
	const used = new Set<number>();
	for (const row of value) {
		if (
			!Array.isArray(row) ||
			row.length !== 3 ||
			!checkUnsigned(row[0]) ||
			row[0] <= previous
		) {
			return false;
		}
		previous = row[0];
		for (const list of [row[1], row[2]]) {
			if (!Array.isArray(list)) {
				return false;
			}
			for (const index of list) {
				if (!checkUnsigned(index) || index >= count) {
					return false;
				}
				used.add(index);
			}
		}
	}
	return used.size === count;
}

function readImmediatePackRoute(
	value: unknown,
	path: string,
): Result.Result<ImmediatePackRoute, PayloadReadError> {
	const record = readRecord(value, path);
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const fields = record.success;
	const pattern = fields["pattern"];
	if (typeof pattern !== "string" || pattern === "") {
		return failRead({
			path: `${path}.pattern`,
			expected: "a nonempty string",
		});
	}
	const compiledPattern = readCompiledPattern(
		fields["compiledPattern"],
		`${path}.compiledPattern`,
		pattern,
	);
	if (Result.isFailure(compiledPattern)) {
		return Result.fail(compiledPattern.failure);
	}
	const hasServerLoader = fields["hasServerLoader"];
	const requiresServerRead = fields[HTTP_PROTOCOL.requiresServerRead];
	if (
		requiresServerRead !== undefined &&
		(requiresServerRead !== true || hasServerLoader !== true)
	) {
		return failRead({
			path: `${path}.${HTTP_PROTOCOL.requiresServerRead}`,
			expected: "a required check for a server loader",
		});
	}
	if (hasServerLoader !== undefined && typeof hasServerLoader !== "boolean") {
		return failRead({
			path: `${path}.hasServerLoader`,
			expected: "a boolean",
		});
	}
	const pathGuards = fields[IMMEDIATE_PACK_PROTOCOL.pathGuards];
	if (
		pathGuards !== undefined &&
		!checkPathGuards(pathGuards, compiledPattern.success.segments.length)
	) {
		return failRead({
			path: `${path}.${IMMEDIATE_PACK_PROTOCOL.pathGuards}`,
			expected: "bounded path guards",
		});
	}
	const serverCheck = fields[IMMEDIATE_PACK_PROTOCOL.serverCheck];
	if (serverCheck !== undefined && typeof serverCheck !== "boolean") {
		return failRead({
			path: `${path}.${IMMEDIATE_PACK_PROTOCOL.serverCheck}`,
			expected: "a boolean",
		});
	}
	const resolution = fields["resolution"];
	const modes = IMMEDIATE_PACK_PROTOCOL.resolution;
	if (
		resolution !== modes.local &&
		resolution !== modes.server &&
		resolution !== modes.strictSearch
	) {
		return failRead({
			path: `${path}.resolution`,
			expected: "a pack resolution mode",
		});
	}
	let searchShape: SearchShape | undefined;
	if (fields["searchShape"] !== undefined) {
		const shape = readSearchShape(
			fields["searchShape"],
			`${path}.searchShape`,
		);
		if (Result.isFailure(shape)) {
			return failRead({
				path: `${path}.searchShape`,
				expected: shape.failure,
			});
		}
		searchShape = shape.success;
	}
	let clientOnlySearchShape: SearchObjectShape | undefined;
	if (fields["clientOnlySearchShape"] !== undefined) {
		const shape = readClientOnlySearchShape(
			fields["clientOnlySearchShape"],
			`${path}.clientOnlySearchShape`,
		);
		if (Result.isFailure(shape)) {
			return failRead({
				path: `${path}.clientOnlySearchShape`,
				expected: shape.failure,
			});
		}
		clientOnlySearchShape = shape.success;
	}
	const errorView = readErrorView(fields, path, pattern);
	if (Result.isFailure(errorView)) {
		return Result.fail(errorView.failure);
	}
	return Result.succeed({
		...errorView.success,
		pattern,
		...(pathGuards === undefined ? {} : { pathGuards }),
		...(serverCheck === undefined ? {} : { serverCheck }),
		compiledPattern: compiledPattern.success,
		...(requiresServerRead === true ? { requiresServerRead } : {}),
		hasServerLoader: hasServerLoader === true,
		resolution,
		searchShape,
		clientOnlySearchShape,
	});
}

function readImmediatePack(
	value: unknown,
	path: string,
): Result.Result<ImmediatePack, PayloadReadError> {
	const record = readRecord(value, path);
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const fields = record.success;
	const id = fields["id"];
	if (typeof id !== "string" || id === "") {
		return failRead({ path: `${path}.id`, expected: "a nonempty string" });
	}
	const shellPattern = fields["shellPattern"];
	if (typeof shellPattern !== "string" || shellPattern === "") {
		return failRead({
			path: `${path}.shellPattern`,
			expected: "a nonempty string",
		});
	}
	const importUrl = fields["importUrl"];
	if (typeof importUrl !== "string" || importUrl === "") {
		return failRead({
			path: `${path}.importUrl`,
			expected: "a nonempty string",
		});
	}
	const depUrls = readOptionalStringArray(fields, "depUrls", path);
	if (Result.isFailure(depUrls)) {
		return Result.fail(depUrls.failure);
	}
	const cssBundleUrls = readOptionalStringArray(
		fields,
		"cssBundleUrls",
		path,
	);
	if (Result.isFailure(cssBundleUrls)) {
		return Result.fail(cssBundleUrls.failure);
	}
	const rawStyles = fields[IMMEDIATE_PACK_PROTOCOL.styles];
	const styles = rawStyles === undefined ? [] : rawStyles;
	if (!checkPackStyles(styles, cssBundleUrls.success.length)) {
		return failRead({
			path: `${path}.${IMMEDIATE_PACK_PROTOCOL.styles}`,
			expected: "sorted pack style indices",
		});
	}
	return Result.succeed({
		id,
		shellPattern,
		...(styles.length === 0 ? {} : { styles }),
		importUrl,
		depUrls: depUrls.success,
		cssBundleUrls: cssBundleUrls.success,
	});
}

export function readImmediatePackRoutes(
	rawRoutes: unknown,
): Result.Result<ReadonlyArray<ImmediatePackRoute>, PayloadReadError> {
	const path = "$";
	if (!Array.isArray(rawRoutes)) {
		return failRead({ path: `${path}.routes`, expected: "an array" });
	}
	const routes: Array<ImmediatePackRoute> = [];
	for (const [index, rawRoute] of rawRoutes.entries()) {
		const route = readImmediatePackRoute(
			rawRoute,
			`${path}.routes[${index}]`,
		);
		if (Result.isFailure(route)) {
			return Result.fail(route.failure);
		}
		routes.push(route.success);
	}

	return Result.succeed(routes);
}

function readImmediatePacks(
	fields: JsonRecord,
): Result.Result<ReadonlyArray<ImmediatePack>, PayloadReadError> {
	const rawPacks = fields["immediatePacks"];
	if (rawPacks === undefined) {
		return Result.succeed([]);
	}
	if (!Array.isArray(rawPacks)) {
		return failRead({ path: "$.immediatePacks", expected: "an array" });
	}
	const packs: Array<ImmediatePack> = [];
	for (const [index, rawPack] of rawPacks.entries()) {
		const pack = readImmediatePack(rawPack, `$.immediatePacks[${index}]`);
		if (Result.isFailure(pack)) {
			return Result.fail(pack.failure);
		}
		packs.push(pack.success);
	}
	return Result.succeed(packs);
}

/** Both wire responses and pre-parsed hosts must supply exactly the successful prefix. */
export function readFailurePosition(
	index: unknown,
	routes: ReadonlyArray<RouteRecord>,
): Result.Result<number, PayloadReadError> {
	return index === routes.length
		? Result.succeed(index)
		: failRead({
				path: "$.failure.index",
				expected: `the number of successful route records (${routes.length})`,
			});
}

/** Proofs may only go to a canonical, same-origin Vorma subscription path. */
export function checkLivePath(path: unknown): path is string {
	if (
		typeof path !== "string" ||
		!path.endsWith(HTTP_PROTOCOL.coherence.live.path)
	) {
		return false;
	}
	const canonical = canonicalizeRequestPath(path);
	return (
		Result.isSuccess(canonical) &&
		canonical.success === path &&
		path
			.slice(1)
			.split("/")
			.every((raw) => {
				const segment = decodePathSegment(raw);
				return (
					Result.isSuccess(segment) &&
					!/[/\\\p{Cc}]/u.test(segment.success)
				);
			})
	);
}

function readPagePayload(
	fields: JsonRecord,
	submitted?: ReadonlyArray<RouteRecord | undefined>,
): Result.Result<PagePayload, PayloadReadError> {
	const settings = fields[coherenceFields.page];
	let coherence: PagePayload["coherence"];
	if (settings !== undefined) {
		const record = readRecord(settings, "$.coherence");
		if (Result.isFailure(record)) {
			return Result.fail(record.failure);
		}
		const livePath = record.success[coherenceFields.livePath];
		if (livePath !== undefined && !checkLivePath(livePath)) {
			return failRead({
				path: "$.coherence.livePath",
				expected: "a canonical Vorma subscription path",
			});
		}
		coherence = livePath === undefined ? {} : { livePath };
	}
	const rawRoutes = fields["routes"];
	if (!Array.isArray(rawRoutes)) {
		return failRead({ path: "$.routes", expected: "an array" });
	}
	const routes: Array<RouteRecord> = [];
	for (const [index, rawRoute] of rawRoutes.entries()) {
		const route = readRouteRecord(
			rawRoute,
			`$.routes[${index}]`,
			submitted?.[index],
		);
		if (Result.isFailure(route)) {
			return Result.fail(route.failure);
		}
		if (
			route.success.coherenceToken !== undefined &&
			coherence === undefined
		) {
			return failRead({
				path: "$.coherence",
				expected: "coherence settings for tagged data",
			});
		}
		routes.push(route.success);
	}
	let failure: PageServerFailure | undefined;
	if (fields["failure"] !== undefined) {
		const record = readRecord(fields["failure"], "$.failure");
		if (Result.isFailure(record)) {
			return Result.fail(record.failure);
		}
		const index = readFailurePosition(record.success["index"], routes);
		if (Result.isFailure(index)) {
			return Result.fail(index.failure);
		}
		const read = readFailureFields(record.success, "$.failure");
		if (Result.isFailure(read)) {
			return Result.fail(read.failure);
		}
		const errorView = readErrorView(record.success, "$.failure");
		if (Result.isFailure(errorView)) {
			return Result.fail(errorView.failure);
		}
		failure = {
			...read.success,
			...errorView.success,
			positionIndex: index.success,
		};
	}
	const guaranteedPrefixLength = fields["guaranteedPrefixLength"];
	if (
		guaranteedPrefixLength !== undefined &&
		(typeof guaranteedPrefixLength !== "number" ||
			!Number.isInteger(guaranteedPrefixLength) ||
			guaranteedPrefixLength < 1 ||
			guaranteedPrefixLength > routes.length ||
			failure !== undefined)
	) {
		return failRead({
			path: "$.guaranteedPrefixLength",
			expected:
				failure === undefined
					? `an integer from 1 to ${routes.length}`
					: "absent on failure",
		});
	}
	const immediatePacks = readImmediatePacks(fields);
	if (Result.isFailure(immediatePacks)) {
		return Result.fail(immediatePacks.failure);
	}
	return Result.succeed({
		...(coherence === undefined ? {} : { coherence }),
		routes,
		guaranteedPrefixLength: guaranteedPrefixLength ?? 0,
		failure,
		immediatePacks: immediatePacks.success,
	});
}

function readElement(
	value: unknown,
	path: string,
): Result.Result<HeadElement, PayloadReadError> {
	const record = readRecord(value, path);
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const tag = record.success["tag"];
	if (typeof tag !== "string") {
		return failRead({ path: `${path}.tag`, expected: "a string" });
	}
	const html = record.success["html"];
	if (html !== undefined && typeof html !== "string") {
		return failRead({ path: `${path}.html`, expected: "a string" });
	}
	const cssRules = readOptionalStringArray(record.success, "cssRules", path);
	if (Result.isFailure(cssRules)) {
		return Result.fail(cssRules.failure);
	}
	if (
		record.success["cssRules"] !== undefined &&
		(tag !== DOCUMENT_PROTOCOL.elements.style || html !== undefined)
	) {
		return failRead({
			path: `${path}.cssRules`,
			expected: "rules on a style element without html",
		});
	}
	const attrs =
		record.success["attrs"] === undefined
			? undefined
			: readStringRecord(record.success["attrs"], `${path}.attrs`);
	if (attrs !== undefined && Result.isFailure(attrs)) {
		return Result.fail(attrs.failure);
	}
	return Result.succeed({
		tag,
		...(attrs === undefined ? {} : { attrs: attrs.success }),
		...(html === undefined ? {} : { html }),
		...(cssRules.success.length === 0
			? {}
			: { cssRules: cssRules.success }),
	});
}

function readHead(
	value: unknown,
): Result.Result<ReadonlyArray<HeadItem>, PayloadReadError> {
	if (!Array.isArray(value)) {
		return failRead({ path: "$.head", expected: "an array" });
	}
	const items: Array<HeadItem> = [];
	for (const [index, entry] of value.entries()) {
		const path = `$.head[${index}]`;
		if (typeof entry === "object" && entry !== null && "rawHtml" in entry) {
			if (typeof entry.rawHtml !== "string") {
				return failRead({
					path: `${path}.rawHtml`,
					expected: "a string",
				});
			}
			const key = "key" in entry ? entry.key : undefined;
			if (typeof key !== "string" || !checkHexKey32(key)) {
				return failRead({
					path: `${path}.key`,
					expected: "32 lowercase hexadecimal characters",
				});
			}
			items.push({ rawHtml: entry.rawHtml, key });
			continue;
		}
		const read = readElement(entry, path);
		if (Result.isFailure(read)) {
			return Result.fail(read.failure);
		}
		items.push(read.success);
	}
	return Result.succeed(items);
}

function readDocumentAttrs(
	value: unknown,
): Result.Result<DocumentAttrs, PayloadReadError> {
	if (value === undefined) {
		return Result.succeed({ html: {}, head: {}, body: {} });
	}
	const record = readRecord(value, "$.documentAttrs");
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const sections = {} as Record<
		"html" | "head" | "body",
		Readonly<Record<string, string>>
	>;
	for (const name of ["html", "head", "body"] as const) {
		const read =
			record.success[name] === undefined
				? Result.succeed({} as Readonly<Record<string, string>>)
				: readStringRecord(
						record.success[name],
						`$.documentAttrs.${name}`,
					);
		if (Result.isFailure(read)) {
			return Result.fail(read.failure);
		}
		sections[name] = read.success;
	}
	return Result.succeed(sections);
}

function checkVisibleAscii(value: unknown): value is string {
	return (
		typeof value === "string" && value.length > 0 && !/[^!-~]/.test(value)
	);
}

/** Reads a navigation payload. */
export function readNavPayload(
	raw: unknown,
	submitted?: ReadonlyArray<RouteRecord | undefined>,
): Result.Result<NavPayload, PayloadReadError> {
	const record = readRecord(raw, "$");
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const routePayload = readPagePayload(record.success, submitted);
	if (Result.isFailure(routePayload)) {
		return Result.fail(routePayload.failure);
	}
	const head = readHead(record.success["head"]);
	if (Result.isFailure(head)) {
		return Result.fail(head.failure);
	}
	const documentAttrs = readDocumentAttrs(record.success["documentAttrs"]);
	if (Result.isFailure(documentAttrs)) {
		return Result.fail(documentAttrs.failure);
	}
	const modulePreloadUrls = readOptionalStringArray(record.success, "deps");
	if (Result.isFailure(modulePreloadUrls)) {
		return Result.fail(modulePreloadUrls.failure);
	}
	return Result.succeed({
		...routePayload.success,
		head: head.success,
		documentAttrs: documentAttrs.success,
		modulePreloadUrls: modulePreloadUrls.success,
		cssBundles: [
			...new Set(
				routePayload.success.routes.flatMap(
					(route) => route.cssBundles ?? [],
				),
			),
		],
	});
}

/** Reads an asset preload payload. */
export function readAssetPreloadPayload(
	raw: unknown,
): Result.Result<AssetPreloadPayload, PayloadReadError> {
	const record = readRecord(raw, "$");
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const moduleUrls = readStringArray(record.success["modules"], "$.modules");
	if (Result.isFailure(moduleUrls)) {
		return Result.fail(moduleUrls.failure);
	}
	const cssBundles = readStringArray(
		record.success["cssBundles"],
		"$.cssBundles",
	);
	if (Result.isFailure(cssBundles)) {
		return Result.fail(cssBundles.failure);
	}
	return Result.succeed({
		moduleUrls: moduleUrls.success,
		cssBundles: cssBundles.success,
	});
}

/** Reads the initial document's payload. */
export function readBootstrapPayload(
	raw: unknown,
): Result.Result<BootstrapPayload, PayloadReadError> {
	const record = readRecord(raw, "$");
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const routePayload = readPagePayload(record.success);
	if (Result.isFailure(routePayload)) {
		return Result.fail(routePayload.failure);
	}
	const prohibitsReuse = record.success[HTTP_PROTOCOL.prohibitsReuse];
	if (prohibitsReuse !== undefined && prohibitsReuse !== true) {
		return failRead({
			path: `$.${HTTP_PROTOCOL.prohibitsReuse}`,
			expected: "a storage prohibition",
		});
	}
	const clientBuildId = record.success["clientBuildId"];
	if (
		!checkVisibleAscii(clientBuildId) ||
		clientBuildId === HTTP_PROTOCOL.unnamedBuildQueryValue
	) {
		return failRead({
			path: "$.clientBuildId",
			expected: `a visible ASCII build identifier other than ${HTTP_PROTOCOL.unnamedBuildQueryValue}`,
		});
	}
	const liveVersion = record.success["liveVersion"];
	if (!checkVisibleAscii(liveVersion)) {
		return failRead({
			path: "$.liveVersion",
			expected: "a live subscription version",
		});
	}
	const protocolVersion = record.success["protocolVersion"];
	if (!checkVisibleAscii(protocolVersion)) {
		return failRead({
			path: "$.protocolVersion",
			expected: "a protocol version",
		});
	}
	const runtimeVersion = record.success["runtimeVersion"];
	if (
		!checkVisibleAscii(runtimeVersion) ||
		runtimeVersion === HTTP_PROTOCOL.bundledRuntime
	) {
		return failRead({
			path: "$.runtimeVersion",
			expected: "a browser runtime version",
		});
	}
	const contractVersion = record.success["contractVersion"];
	if (!checkVisibleAscii(contractVersion)) {
		return failRead({ path: "$.contractVersion", expected: "a string" });
	}
	const destination = record.success["destination"];
	if (
		destination !== undefined &&
		(typeof destination !== "string" ||
			!checkCanonicalDestination(destination))
	) {
		return failRead({
			path: "$.destination",
			expected:
				"an absolute canonical destination starting with '/' without a fragment or lone trailing '?'",
		});
	}
	const documentAttrs = readDocumentAttrs(record.success["documentAttrs"]);
	if (Result.isFailure(documentAttrs)) {
		return Result.fail(documentAttrs.failure);
	}
	// The server writes `isDev` only for a development document.
	const isDev = record.success["isDev"];
	if (isDev !== undefined && typeof isDev !== "boolean") {
		return failRead({ path: "$.isDev", expected: "a boolean" });
	}
	return Result.succeed({
		...routePayload.success,
		...(prohibitsReuse === true ? { prohibitsReuse } : {}),
		clientBuildId,
		protocolVersion,
		runtimeVersion,
		contractVersion,
		liveVersion,
		destination,
		documentAttrs: documentAttrs.success,
		devMode: isDev === true,
	});
}

/** An endpoint's failure envelope: `{ failure: { status, declaredError | rejection } }`. */
export function readEndpointFailureEnvelope(
	raw: unknown,
): Result.Result<ServerFailure, PayloadReadError> {
	const record = readRecord(raw, "$");
	if (Result.isFailure(record)) {
		return Result.fail(record.failure);
	}
	const failure = readRecord(record.success["failure"], "$.failure");
	if (Result.isFailure(failure)) {
		return Result.fail(failure.failure);
	}
	return readFailureFields(failure.success, "$.failure");
}
