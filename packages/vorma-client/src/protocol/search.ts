import * as Result from "effect/Result";
import { TRANSPORT_QUERY_KEYS } from "./contract.ts";
import { checkWellFormedUnicode } from "./path.ts";

/*
Vorma's Rule 1 URL search parameter grammar.

Each top-level field of a search struct owns one query key and uses one of
three value-disjoint encoding forms:

1. Plain single value (`scalar`): non-nullable scalars (`string`, finite
   `number`, `boolean`, unit string enums) and optional scalars. Absent keys
   are omitted when optional or fail as missing when required. Empty values
   such as `?q=` decode as `""` for strings and fail for numbers and booleans.
   Duplicate keys fail.
2. Repeated plain keys (`scalar-array`): arrays of non-nullable scalars. Absent
   keys decode as `[]` (or are omitted when optional). Non-empty arrays emit
   repeated pairs such as `?tag=rust&tag=web`.
3. Compact canonical JSON (`json`): always-object top-level types (nested
   structs, maps, always-object enums), optional objects, and non-scalar arrays.
   Duplicate keys fail.

Transport query keys cannot appear as declared search fields or record keys.
*/

// serde_json accepts 127 nested containers. The server decodes the fields
// together inside one search object, leaving 126 for each JSON field.
const MAX_JSON_FIELD_DEPTH = 126;

export type SearchScalarType = "string" | "number" | "boolean";

export type SearchScalar =
	| { readonly type: "string"; readonly values?: ReadonlyArray<string> }
	| { readonly type: "number" }
	| { readonly type: "boolean" };

export type SearchJsonKind = "object" | "array";

export type SearchFieldShape =
	| ({ readonly kind: "scalar" } & SearchScalar)
	| { readonly kind: "scalar-array"; readonly item: SearchScalar }
	| { readonly kind: "json"; readonly value: SearchJsonKind };

export type SearchField = SearchFieldShape & {
	readonly optional?: boolean;
};

export type SearchObjectShape = {
	readonly kind: "object";
	readonly fields: Readonly<Record<string, SearchField>>;
};

export type SearchRecordShape = {
	readonly kind: "record";
	readonly key: {
		readonly type: "string";
		readonly values?: ReadonlyArray<string>;
	};
	readonly value: SearchFieldShape;
};

export type SearchShape = SearchObjectShape | SearchRecordShape;

export type SearchParseError =
	| { readonly kind: "missing-search-param"; readonly path: string }
	| {
			readonly kind: "invalid-search-param";
			readonly path: string;
			readonly expected: string;
	  };

export type SearchSerializeError = {
	readonly kind: "unsupported-search-value";
	readonly path: string;
	readonly msg: string;
};

const DECIMAL_NUMBER = /^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/;

/** Whether `value` is a plain object literal or a null-prototype object. */
export function checkPlainObject(
	value: unknown,
): value is Record<string, unknown> {
	if (typeof value !== "object" || value === null || Array.isArray(value)) {
		return false;
	}
	const proto = Object.getPrototypeOf(value);
	return proto === Object.prototype || proto === null;
}

/** Defines an ordinary own data property without triggering prototype setters. */
function setOwn(
	target: Record<string, unknown>,
	key: string,
	value: unknown,
): void {
	Object.defineProperty(target, key, {
		value,
		writable: true,
		enumerable: true,
		configurable: true,
	});
}

function readPermittedStrings(
	value: unknown,
	path: string,
): Result.Result<ReadonlyArray<string> | undefined, string> {
	if (value === undefined) {
		return Result.succeed(undefined);
	}
	if (
		!Array.isArray(value) ||
		value.length === 0 ||
		!value.every((item): item is string => typeof item === "string")
	) {
		return Result.fail(`${path} must be a non-empty array of strings`);
	}
	return Result.succeed(value);
}

function readSearchScalar(
	value: unknown,
	path: string,
): Result.Result<SearchScalar, string> {
	if (!checkPlainObject(value)) {
		return Result.fail(`${path} must be an object`);
	}
	switch (value["type"]) {
		case "string": {
			const values = readPermittedStrings(
				value["values"],
				`${path}.values`,
			);
			if (Result.isFailure(values)) {
				return Result.fail(values.failure);
			}
			return Result.succeed(
				values.success === undefined
					? { type: "string" }
					: { type: "string", values: values.success },
			);
		}
		case "number":
			return Result.succeed({ type: "number" });
		case "boolean":
			return Result.succeed({ type: "boolean" });
		default:
			return Result.fail(
				`${path}.type must be "string", "number", or "boolean"`,
			);
	}
}

function readSearchFieldShape(
	value: unknown,
	path: string,
): Result.Result<SearchFieldShape, string> {
	if (!checkPlainObject(value)) {
		return Result.fail(`${path} must be an object`);
	}
	switch (value["kind"]) {
		case "scalar": {
			const scalar = readSearchScalar(value, path);
			if (Result.isFailure(scalar)) {
				return Result.fail(scalar.failure);
			}
			return Result.succeed({ kind: "scalar", ...scalar.success });
		}
		case "scalar-array": {
			const item = readSearchScalar(value["item"], `${path}.item`);
			if (Result.isFailure(item)) {
				return Result.fail(item.failure);
			}
			return Result.succeed({
				kind: "scalar-array",
				item: item.success,
			});
		}
		case "json": {
			const jsonKind = value["value"];
			if (jsonKind !== "object" && jsonKind !== "array") {
				return Result.fail(`${path}.value must be "object" or "array"`);
			}
			return Result.succeed({ kind: "json", value: jsonKind });
		}
		default:
			return Result.fail(
				`${path}.kind must be "scalar", "scalar-array", or "json"`,
			);
	}
}

function readSearchField(
	value: unknown,
	path: string,
): Result.Result<SearchField, string> {
	if (!checkPlainObject(value)) {
		return Result.fail(`${path} must be an object`);
	}
	const shape = readSearchFieldShape(value, path);
	if (Result.isFailure(shape)) {
		return Result.fail(shape.failure);
	}
	const optional = value["optional"];
	if (optional !== undefined && typeof optional !== "boolean") {
		return Result.fail(`${path}.optional must be a boolean`);
	}
	return Result.succeed(
		optional === true
			? { ...shape.success, optional: true }
			: shape.success,
	);
}

/** Validates the structure of a `searchShape` received from the server. */
export function readSearchShape(
	value: unknown,
	path = "$",
): Result.Result<SearchShape, string> {
	if (!checkPlainObject(value)) {
		return Result.fail(`${path} must be an object`);
	}
	switch (value["kind"]) {
		case "object": {
			const rawFields = value["fields"];
			if (!checkPlainObject(rawFields)) {
				return Result.fail(`${path}.fields must be an object`);
			}
			const fields: Record<string, SearchField> = {};
			for (const [name, child] of Object.entries(rawFields)) {
				const field = readSearchField(child, `${path}.fields.${name}`);
				if (Result.isFailure(field)) {
					return Result.fail(field.failure);
				}
				setOwn(fields, name, field.success);
			}
			return Result.succeed({ kind: "object", fields });
		}
		case "record": {
			const rawKey = value["key"];
			if (!checkPlainObject(rawKey) || rawKey["type"] !== "string") {
				return Result.fail(`${path}.key must be a string key shape`);
			}
			const values = readPermittedStrings(
				rawKey["values"],
				`${path}.key.values`,
			);
			if (Result.isFailure(values)) {
				return Result.fail(values.failure);
			}
			const entry = readSearchFieldShape(value["value"], `${path}.value`);
			if (Result.isFailure(entry)) {
				return Result.fail(entry.failure);
			}
			return Result.succeed({
				kind: "record",
				key:
					values.success === undefined
						? { type: "string" }
						: { type: "string", values: values.success },
				value: entry.success,
			});
		}
		default:
			return Result.fail(`${path}.kind must be "object" or "record"`);
	}
}

/** Validates the structure of a `clientOnlySearchShape` received from the server. */
export function readClientOnlySearchShape(
	value: unknown,
	path = "$",
): Result.Result<SearchObjectShape, string> {
	const shape = readSearchShape(value, path);
	if (Result.isFailure(shape)) {
		return Result.fail(shape.failure);
	}
	if (shape.success.kind !== "object") {
		return Result.fail(`${path} must be an object search shape`);
	}
	const entries = Object.entries(shape.success.fields);
	if (entries.length === 0) {
		return Result.fail(`${path}.fields must declare at least one field`);
	}
	for (const [name, field] of entries) {
		if (name === "") {
			return Result.fail(
				`${path}.fields cannot declare an empty field name`,
			);
		}
		if (field.optional !== true) {
			return Result.fail(
				`${path}.fields.${name} must be optional for client-only search`,
			);
		}
	}
	return Result.succeed(shape.success);
}

/** Reports whether `queryKey` is owned by at least one client-only search shape. */
export function checkClientOnlySearchOwnsQueryKey(
	shapes: ReadonlyArray<SearchObjectShape>,
	queryKey: string,
): boolean {
	for (const shape of shapes) {
		if (Object.hasOwn(shape.fields, queryKey)) {
			return true;
		}
	}
	return false;
}

/**
 * Checks whether two same-pathname URLs differ exclusively in query parameters
 * owned by the declared client-only search shapes.
 */
export function checkOnlyClientOnlySearchChanged(input: {
	readonly currentUrl: URL;
	readonly nextUrl: URL;
	readonly clientOnlySearchShapes: ReadonlyArray<SearchObjectShape>;
}): boolean {
	if (
		input.clientOnlySearchShapes.length === 0 ||
		input.currentUrl.pathname !== input.nextUrl.pathname
	) {
		return false;
	}
	const allKeys = new Set<string>([
		...input.currentUrl.searchParams.keys(),
		...input.nextUrl.searchParams.keys(),
	]);
	for (const key of allKeys) {
		const leftValues = input.currentUrl.searchParams.getAll(key);
		const rightValues = input.nextUrl.searchParams.getAll(key);
		const sameValues =
			leftValues.length === rightValues.length &&
			leftValues.every((value, index) => value === rightValues[index]);
		if (
			!sameValues &&
			!checkClientOnlySearchOwnsQueryKey(
				input.clientOnlySearchShapes,
				key,
			)
		) {
			return false;
		}
	}
	return true;
}

function indexQuery(params: URLSearchParams): Map<string, Array<string>> {
	const index = new Map<string, Array<string>>();
	for (const [key, value] of params) {
		const existing = index.get(key);
		if (existing !== undefined) {
			existing.push(value);
		} else {
			index.set(key, [value]);
		}
	}
	return index;
}

function failInvalid(
	path: string,
	expected: string,
): Result.Result<never, SearchParseError> {
	return Result.fail({ kind: "invalid-search-param", path, expected });
}

function parseScalar(
	scalar: SearchScalar,
	raw: string,
	path: string,
): Result.Result<string | number | boolean, SearchParseError> {
	switch (scalar.type) {
		case "string": {
			if (scalar.values !== undefined && !scalar.values.includes(raw)) {
				return failInvalid(path, "a declared enum variant");
			}
			return Result.succeed(raw);
		}
		case "boolean": {
			const lower = raw.toLowerCase();
			if (lower === "true" || raw === "1" || lower === "on") {
				return Result.succeed(true);
			}
			if (lower === "false" || raw === "0") {
				return Result.succeed(false);
			}
			return failInvalid(path, "true, false, 1, 0, or on");
		}
		case "number": {
			if (!DECIMAL_NUMBER.test(raw)) {
				return failInvalid(path, "a finite decimal number");
			}
			const parsed = Number(raw);
			if (!Number.isFinite(parsed)) {
				return failInvalid(path, "a finite decimal number");
			}
			return Result.succeed(Object.is(parsed, -0) ? 0 : parsed);
		}
	}
}

function checkJsonValue(value: unknown, depth: number): boolean {
	if (typeof value === "number") {
		return Number.isFinite(value);
	}
	if (typeof value === "string") {
		return Result.isSuccess(checkWellFormedUnicode(value));
	}
	if (typeof value !== "object" || value === null) {
		return true;
	}
	if (depth >= MAX_JSON_FIELD_DEPTH) {
		return false;
	}
	if (Array.isArray(value)) {
		return value.every((item) => checkJsonValue(item, depth + 1));
	}
	return Object.entries(value).every(([key, child]) => {
		return (
			Result.isSuccess(checkWellFormedUnicode(key)) &&
			checkJsonValue(child, depth + 1)
		);
	});
}

function parseFieldValue(
	shape: SearchFieldShape,
	path: string,
	entered: ReadonlyArray<string>,
): Result.Result<unknown, SearchParseError> {
	switch (shape.kind) {
		case "scalar": {
			if (entered.length !== 1) {
				return failInvalid(path, "a single value");
			}
			return parseScalar(shape, entered[0]!, path);
		}
		case "scalar-array": {
			const items: Array<string | number | boolean> = [];
			for (const raw of entered) {
				const parsed = parseScalar(shape.item, raw, path);
				if (Result.isFailure(parsed)) {
					return Result.fail(parsed.failure);
				}
				items.push(parsed.success);
			}
			return Result.succeed(items);
		}
		case "json": {
			if (entered.length !== 1) {
				return failInvalid(path, "a single value");
			}
			const decoded = Result.try(() => JSON.parse(entered[0]!));
			if (
				Result.isFailure(decoded) ||
				!checkJsonValue(decoded.success, 0)
			) {
				return failInvalid(path, "valid JSON");
			}
			if (
				shape.value === "object" &&
				!checkPlainObject(decoded.success)
			) {
				return failInvalid(path, "a JSON object");
			}
			if (
				shape.value === "array" &&
				(!Array.isArray(decoded.success) ||
					decoded.success.some(checkNonNullScalar))
			) {
				return failInvalid(
					path,
					"a JSON array of objects, arrays, or null",
				);
			}
			return Result.succeed(decoded.success);
		}
	}
}

/** Parses URL query parameters according to `shape`. */
export function parseSearch(input: {
	readonly shape: SearchShape;
	readonly params: URLSearchParams;
}): Result.Result<Record<string, unknown>, SearchParseError> {
	const index = indexQuery(input.params);
	const result: Record<string, unknown> = {};
	switch (input.shape.kind) {
		case "object": {
			for (const [name, field] of Object.entries(input.shape.fields)) {
				const entered = index.get(name);
				if (entered === undefined) {
					if (field.optional === true) {
						continue;
					}
					if (
						field.kind === "scalar-array" ||
						(field.kind === "json" && field.value === "array")
					) {
						setOwn(result, name, []);
						continue;
					}
					return Result.fail({
						kind: "missing-search-param",
						path: name,
					});
				}
				const parsed = parseFieldValue(field, name, entered);
				if (Result.isFailure(parsed)) {
					return Result.fail(parsed.failure);
				}
				setOwn(result, name, parsed.success);
			}
			return Result.succeed(result);
		}
		case "record": {
			for (const [key, entered] of index.entries()) {
				if (TRANSPORT_QUERY_KEYS.includes(key)) {
					return failInvalid(
						key,
						"a non-reserved search parameter name",
					);
				}
				if (
					input.shape.key.values !== undefined &&
					!input.shape.key.values.includes(key)
				) {
					return failInvalid(key, "a declared enum variant");
				}
				const parsed = parseFieldValue(input.shape.value, key, entered);
				if (Result.isFailure(parsed)) {
					return Result.fail(parsed.failure);
				}
				setOwn(result, key, parsed.success);
			}
			return Result.succeed(result);
		}
	}
}

/**
 * Parses each optional top-level field of a client-only search shape from a
 * URL's query parameters. Fields that fail validation are omitted while valid
 * sibling fields are preserved.
 */
export function parseClientOnlySearch(input: {
	readonly shape: SearchObjectShape;
	readonly params: URLSearchParams;
}): Record<string, unknown> {
	const index = indexQuery(input.params);
	const parsed: Record<string, unknown> = {};
	for (const [name, field] of Object.entries(input.shape.fields)) {
		const entered = index.get(name);
		if (entered === undefined) {
			continue;
		}
		const decoded = parseFieldValue(field, name, entered);
		if (Result.isSuccess(decoded)) {
			setOwn(parsed, name, decoded.success);
		}
	}
	return parsed;
}

/**
 * Merges a route position's server-parsed search input with any client-only
 * search fields parsed from the active URL.
 */
export function mergeSearchInput(input: {
	readonly serverInput:
		| { readonly kind: "absent" }
		| { readonly kind: "present"; readonly value: unknown };
	readonly clientOnlySearchShape: SearchObjectShape | undefined;
	readonly params: URLSearchParams;
}): unknown {
	const serverValue =
		input.serverInput.kind === "present"
			? input.serverInput.value
			: undefined;
	if (input.clientOnlySearchShape === undefined) {
		return serverValue;
	}
	const clientValues = parseClientOnlySearch({
		shape: input.clientOnlySearchShape,
		params: input.params,
	});
	if (input.serverInput.kind === "absent") {
		return clientValues;
	}
	const merged: Record<string, unknown> = {};
	if (checkPlainObject(serverValue)) {
		for (const [name, value] of Object.entries(serverValue)) {
			setOwn(merged, name, value);
		}
	}
	for (const [name, value] of Object.entries(clientValues)) {
		setOwn(merged, name, value);
	}
	return merged;
}

function compareUtf16(left: string, right: string): number {
	return left < right ? -1 : left > right ? 1 : 0;
}

function joinDiagnosticPath(parent: string, child: string): string {
	return parent === "" ? child : `${parent}.${child}`;
}

function failSerialize(
	path: string,
	msg: string,
): Result.Result<never, SearchSerializeError> {
	return Result.fail({ kind: "unsupported-search-value", path, msg });
}

function checkNonNullScalar(
	value: unknown,
): value is string | number | boolean {
	return (
		typeof value === "string" ||
		typeof value === "number" ||
		typeof value === "boolean"
	);
}

function formatScalarText(
	value: string | number | boolean,
	path: string,
): Result.Result<string, SearchSerializeError> {
	if (typeof value === "string") {
		if (Result.isFailure(checkWellFormedUnicode(value))) {
			return failSerialize(path, "strings must be well-formed Unicode");
		}
		return Result.succeed(value);
	}
	if (typeof value === "boolean") {
		return Result.succeed(value ? "true" : "false");
	}
	if (!Number.isFinite(value)) {
		return failSerialize(path, "numbers must be finite");
	}
	return Result.succeed(Object.is(value, -0) ? "0" : String(value));
}

function formatCanonicalJson(
	value: unknown,
	path: string,
	ancestors: Set<object>,
): Result.Result<string, SearchSerializeError> {
	if (value === null) {
		return Result.succeed("null");
	}
	if (checkNonNullScalar(value)) {
		const text = formatScalarText(value, path);
		if (Result.isFailure(text)) {
			return text;
		}
		return Result.succeed(
			typeof value === "string"
				? JSON.stringify(text.success)
				: text.success,
		);
	}
	// The search root is already in the set when formatting a field.
	if (ancestors.size > MAX_JSON_FIELD_DEPTH) {
		return failSerialize(
			path,
			"JSON nesting exceeds the search depth limit",
		);
	}
	if (Array.isArray(value)) {
		if (ancestors.has(value)) {
			return failSerialize(path, "cycles have no URL spelling");
		}
		ancestors.add(value);
		const parts: Array<string> = [];
		for (let index = 0; index < value.length; index++) {
			const item = value[index];
			const itemPath = joinDiagnosticPath(path, String(index));
			if (item === undefined) {
				ancestors.delete(value);
				return failSerialize(
					itemPath,
					"arrays cannot contain undefined",
				);
			}
			const rendered = formatCanonicalJson(item, itemPath, ancestors);
			if (Result.isFailure(rendered)) {
				ancestors.delete(value);
				return rendered;
			}
			parts.push(rendered.success);
		}
		ancestors.delete(value);
		return Result.succeed(`[${parts.join(",")}]`);
	}
	if (checkPlainObject(value)) {
		if (ancestors.has(value)) {
			return failSerialize(path, "cycles have no URL spelling");
		}
		ancestors.add(value);
		const keys = Object.keys(value).sort(compareUtf16);
		const parts: Array<string> = [];
		for (const key of keys) {
			const childPath = joinDiagnosticPath(path, key);
			if (Result.isFailure(checkWellFormedUnicode(key))) {
				ancestors.delete(value);
				return failSerialize(
					childPath,
					"keys must be well-formed Unicode",
				);
			}
			const child = value[key];
			if (child === undefined) {
				continue;
			}
			const rendered = formatCanonicalJson(child, childPath, ancestors);
			if (Result.isFailure(rendered)) {
				ancestors.delete(value);
				return rendered;
			}
			parts.push(`${JSON.stringify(key)}:${rendered.success}`);
		}
		ancestors.delete(value);
		return Result.succeed(`{${parts.join(",")}}`);
	}
	return failSerialize(
		path,
		"only plain objects, arrays, strings, finite numbers, booleans, and null have a URL spelling",
	);
}

/**
 * Serializes a plain search input object into a form-urlencoded query string
 * without the leading `?`, matching the Rust server's `serialize_search_params`.
 */
export function serializeSearch(
	value: unknown,
): Result.Result<string, SearchSerializeError> {
	const attempt = Result.try(() => serializeSearchUnchecked(value));
	if (Result.isFailure(attempt)) {
		return failSerialize(
			"",
			"Search values could not be read or serialized.",
		);
	}
	return attempt.success;
}

function serializeSearchUnchecked(
	value: unknown,
): Result.Result<string, SearchSerializeError> {
	if (!checkPlainObject(value)) {
		return failSerialize("", "search input must be a plain object");
	}
	const ancestors = new Set<object>([value]);
	const keys = Object.keys(value).sort(compareUtf16);
	const params = new URLSearchParams();

	for (const key of keys) {
		if (Result.isFailure(checkWellFormedUnicode(key))) {
			return failSerialize(key, "keys must be well-formed Unicode");
		}
		const child = value[key];
		if (child === undefined || child === null) {
			continue;
		}
		if (checkNonNullScalar(child)) {
			const text = formatScalarText(child, key);
			if (Result.isFailure(text)) {
				return text;
			}
			params.append(key, text.success);
			continue;
		}
		if (Array.isArray(child)) {
			if (child.length === 0) {
				continue;
			}
			if (ancestors.has(child)) {
				return failSerialize(key, "cycles have no URL spelling");
			}
			let hasScalar = false;
			let hasNonScalar = false;
			for (let index = 0; index < child.length; index++) {
				const item = child[index];
				const itemPath = joinDiagnosticPath(key, String(index));
				if (item === undefined) {
					return failSerialize(
						itemPath,
						"arrays cannot contain undefined",
					);
				}
				if (checkNonNullScalar(item)) {
					hasScalar = true;
				} else if (
					item === null ||
					Array.isArray(item) ||
					checkPlainObject(item)
				) {
					hasNonScalar = true;
				} else {
					return failSerialize(
						itemPath,
						"only plain objects, arrays, strings, finite numbers, booleans, and null have a URL spelling",
					);
				}
			}
			if (hasScalar && hasNonScalar) {
				return failSerialize(
					key,
					"top-level search arrays cannot mix scalars with null, arrays, or objects",
				);
			}
			if (hasScalar) {
				for (let index = 0; index < child.length; index++) {
					const text = formatScalarText(
						child[index] as string | number | boolean,
						joinDiagnosticPath(key, String(index)),
					);
					if (Result.isFailure(text)) {
						return text;
					}
					params.append(key, text.success);
				}
			} else {
				const json = formatCanonicalJson(child, key, ancestors);
				if (Result.isFailure(json)) {
					return json;
				}
				params.append(key, json.success);
			}
			continue;
		}
		if (checkPlainObject(child)) {
			const json = formatCanonicalJson(child, key, ancestors);
			if (Result.isFailure(json)) {
				return json;
			}
			params.append(key, json.success);
			continue;
		}
		return failSerialize(
			key,
			"only plain objects, arrays, strings, finite numbers, booleans, and null have a URL spelling",
		);
	}

	return Result.succeed(params.toString());
}
