import * as Result from "effect/Result";

/** These options select formatting for JSON with recursively sorted object keys. */
export type JsonStringifyOptions = {
	/** Output formatting mode: compact single-line JSON or pretty-printed JSON with a space/tab indent string. */
	readonly format:
		| { readonly kind: "compact" }
		| { readonly kind: "pretty"; readonly indent: string };
};

/** These errors describe JSON conversion failures and invalid formatting. */
export type JsonStringifyError =
	/** Pretty-print indent string is empty or contains characters other than spaces and tabs. */
	| { readonly kind: "invalid-indent" }
	/** Root value has no JSON representation, such as `undefined`, a function, or a symbol. */
	| { readonly kind: "no-json-value" }
	/** Conversion or formatting failed, including output exceeding the runtime's string limit. */
	| {
			readonly kind: "serialization-failed";
			/** Underlying error thrown during conversion or formatting. */
			readonly cause: unknown;
	  };

/**
 * This function serializes with object keys sorted lexicographically by UTF-16
 * code units at every depth, including numeric-looking keys. Array order is preserved.
 * Pretty indentation must be a nonempty string of spaces and/or tabs.
 *
 * Native JSON.stringify converts the input once before ordering: toJSON and
 * getters retain their normal invocation behavior, undefined object properties
 * are omitted, array holes become null, and nonfinite numbers become null.
 * Cycles, unconverted bigint values, and throwing getters/toJSON return a typed
 * failure. A root value without a JSON representation returns no-json-value.
 *
 * Repeated references are valid. Native scalar encodings, including raw JSON
 * numeric literals on runtimes that support them, are preserved without parsing
 * numbers through a JavaScript Number. The operation retains the native JSON
 * text and an intermediate structure while ordering and formatting it.
 *
 * The function has no size or depth limit, so its memory and time grow with
 * the input. Use it only for trusted values.
 */
export function stringifyJsonStable(
	value: unknown,
	options: JsonStringifyOptions,
): Result.Result<string, JsonStringifyError> {
	const { format } = options;
	const { kind } = format;
	const indent = kind === "compact" ? "" : format.indent;
	if (kind === "pretty" && !/^[\t ]+$/.test(indent)) {
		return Result.fail({ kind: "invalid-indent" });
	}
	const serialized = Result.try({
		try: () => {
			const text = JSON.stringify(value);
			return text === undefined
				? undefined
				: renderJson(parseSerializedJson(text), indent);
		},
		catch: (cause): JsonStringifyError => {
			return {
				kind: "serialization-failed",
				cause,
			};
		},
	});
	if (Result.isFailure(serialized)) {
		return Result.fail(serialized.failure);
	}
	if (serialized.success === undefined) {
		return Result.fail({ kind: "no-json-value" });
	}
	return Result.succeed(serialized.success);
}

type JsonObjectEntry = {
	readonly decodedKey: string;
	readonly rawKey: string;
	readonly value: JsonNode;
};

type JsonNode =
	| { readonly kind: "scalar"; readonly text: string }
	| { readonly kind: "array"; readonly items: Array<JsonNode> }
	| { readonly kind: "object"; readonly entries: Array<JsonObjectEntry> };

type ParseFrame =
	| {
			readonly kind: "array";
			readonly node: Extract<JsonNode, { kind: "array" }>;
	  }
	| {
			readonly kind: "object-key";
			readonly node: Extract<JsonNode, { kind: "object" }>;
	  }
	| {
			readonly kind: "object-value";
			readonly node: Extract<JsonNode, { kind: "object" }>;
			readonly decodedKey: string;
			readonly rawKey: string;
	  };

function createJsonNode(token: string): JsonNode {
	return token === "["
		? { kind: "array", items: [] }
		: token === "{"
			? { kind: "object", entries: [] }
			: { kind: "scalar", text: token };
}

/** This parser reads only valid compact text produced by native JSON.stringify. */
function parseSerializedJson(text: string): JsonNode {
	const frames: Array<ParseFrame> = [];
	function pushFrame(node: JsonNode): void {
		switch (node.kind) {
			case "array":
				frames.push({ kind: "array", node });
				break;
			case "object":
				frames.push({ kind: "object-key", node });
				break;
			case "scalar":
				break;
		}
	}
	// Scalar tokens retain their exact spelling; object keys keep both decoded order and raw token text.
	const tokens = text.matchAll(/"(?:[^"\\]+|\\.)*"|[{}[\]:,]|[^{}[\]:,"]+/g);
	const first = tokens.next();
	if (first.done) {
		throw new Error("Native JSON output must contain a root value.");
	}
	const root = createJsonNode(first.value[0]);
	pushFrame(root);
	for (const [token] of tokens) {
		if (token === ":" || token === ",") {
			continue;
		}
		if (token === "}" || token === "]") {
			frames.pop();
			continue;
		}
		const parent = frames[frames.length - 1];
		if (parent === undefined) {
			throw new Error(
				"Native JSON output must contain exactly one root value.",
			);
		}
		if (parent.kind === "object-key") {
			frames[frames.length - 1] = {
				kind: "object-value",
				node: parent.node,
				decodedKey: JSON.parse(token) as string,
				rawKey: token,
			};
			continue;
		}
		const node = createJsonNode(token);
		if (parent.kind === "array") {
			parent.node.items.push(node);
		} else {
			parent.node.entries.push({
				decodedKey: parent.decodedKey,
				rawKey: parent.rawKey,
				value: node,
			});
			frames[frames.length - 1] = {
				kind: "object-key",
				node: parent.node,
			};
		}
		pushFrame(node);
	}
	return root;
}

type RenderStep = string | { readonly node: JsonNode; readonly depth: number };

function compareObjectEntries(
	left: JsonObjectEntry,
	right: JsonObjectEntry,
): number {
	return left.decodedKey < right.decodedKey
		? -1
		: left.decodedKey > right.decodedKey
			? 1
			: 0;
}

function renderJson(root: JsonNode, indent: string): string {
	const pending: Array<RenderStep> = [{ node: root, depth: 0 }];
	const output: Array<string> = [];
	while (pending.length !== 0) {
		const step = pending.pop()!;
		if (typeof step === "string") {
			output.push(step);
			continue;
		}
		const { node, depth } = step;
		if (node.kind === "scalar") {
			output.push(node.text);
			continue;
		}
		if (node.kind === "object") {
			node.entries.sort(compareObjectEntries);
		}
		const count =
			node.kind === "array" ? node.items.length : node.entries.length;
		const open = node.kind === "array" ? "[" : "{";
		const close = node.kind === "array" ? "]" : "}";
		output.push(open);
		if (count === 0) {
			output.push(close);
			continue;
		}
		const line = indent === "" ? "" : `\n${indent.repeat(depth + 1)}`;
		pending.push(
			indent === "" ? close : `\n${indent.repeat(depth)}${close}`,
		);
		for (let index = count - 1; index >= 0; index--) {
			if (node.kind === "array") {
				pending.push({
					node: node.items[index]!,
					depth: depth + 1,
				});
			} else {
				const entry = node.entries[index]!;
				pending.push({
					node: entry.value,
					depth: depth + 1,
				});
				pending.push(`${entry.rawKey}:${indent === "" ? "" : " "}`);
			}
			pending.push(`${index === 0 ? "" : ","}${line}`);
		}
	}
	return output.join("");
}
