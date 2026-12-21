import * as Result from "effect/Result";

type ValuePair = {
	readonly left: unknown;
	readonly right: unknown;
	readonly requireIdentity: boolean;
};

// Clock replacements can change global Date while structuredClone still creates native dates.
const datePrototype = Date.prototype;

const REG_EXP_STATE_GETTER_NAMES = [
	"source",
	"dotAll",
	"global",
	"hasIndices",
	"ignoreCase",
	"multiline",
	"sticky",
	"unicode",
	"unicodeSets",
] as const;

let regExpStateDescriptors: ReadonlyArray<PropertyDescriptor> | undefined;

function getRegExpStateDescriptors(): ReadonlyArray<PropertyDescriptor> {
	if (regExpStateDescriptors === undefined) {
		const descriptors: Array<PropertyDescriptor> = [];
		for (const name of REG_EXP_STATE_GETTER_NAMES) {
			const descriptor = Object.getOwnPropertyDescriptor(
				RegExp.prototype,
				name,
			);
			if (descriptor?.get !== undefined) {
				descriptors.push(descriptor);
			}
		}
		regExpStateDescriptors = descriptors;
	}
	return regExpStateDescriptors;
}

/**
 * This function uses Object.is for primitives and identity for unrecognized
 * objects. Arrays and plain objects compare their own enumerable string and
 * symbol properties. By default, this comparison ignores property order.
 * Set propertyOrder to "compare" when iteration order affects the result.
 * Array holes differ from explicit undefined. Prototypes must match.
 *
 * Dates, URLs, and regular expressions compare their built-in state and
 * enumerable properties. Regular-expression state includes lastIndex. Search
 * parameters (`URLSearchParams`), headers (`Headers`), and form data
 * (`FormData`) compare their entries in iteration order, by name and by value,
 * and their enumerable properties; a form-data file value compares by
 * identity, and headers iterate in the sorted, combined order that `Headers`
 * defines.
 * Maps and sets retain iteration order; map keys and set members use identity,
 * while map values compare recursively. Supported containers must use this
 * realm's built-in prototypes; other objects and subclasses use identity.
 *
 * Cycles and shared references within inspected containers must have matching
 * relationships. Distinct containers with enumerable accessors compare unequal;
 * getters are not invoked.
 * Non-enumerable custom properties and property mutability are not compared.
 * Property reflection can invoke proxy traps; exceptions from those traps propagate.
 * Inputs must remain unchanged during comparison. The operation uses an explicit
 * work stack, so nesting does not consume the JavaScript call stack.
 */
export function compareValuesForStructuralEquality(input: {
	readonly left: unknown;
	readonly right: unknown;
	/** Compare or ignore enumerable own key order at every depth. The default is "ignore". */
	readonly propertyOrder?: "compare" | "ignore";
}): boolean {
	return compareValues(input, "structural");
}

/**
 * Check whether two structured-clone snapshots describe the same data.
 * Own enumerable keys, Map entries and Set members keep their iteration
 * order. Keys and members participate in the same graph as values, so a
 * clone preserves aliases without preserving identity across the snapshots.
 *
 * Supports primitives, plain objects, arrays, Dates, regular expressions,
 * Maps, Sets, fixed ArrayBuffers and their typed arrays and DataViews.
 * Views compare by type, byte range and complete backing buffer, including
 * any shared references to that buffer. For buffers and views only the
 * native state participates. Structured cloning discards their custom
 * properties, including any accessors. Objects must use this realm's
 * built-in prototypes. Detached, resizable, shared or unrecognized data
 * (including Errors, Blobs and Files) cannot confirm a match.
 *
 * Supply actual snapshots with their original prototypes. Keep them
 * unchanged during comparison. Replacing a prototype can hide native state.
 * Enumerable accessors on inspected properties and failed reflection return
 * false. This function cannot establish whether arbitrary inputs are cloneable.
 */
export function compareStructuredCloneValues(input: {
	readonly left: unknown;
	readonly right: unknown;
}): boolean {
	const compared = Result.try(() => compareValues(input, "structured-clone"));
	return Result.isSuccess(compared) && compared.success;
}

type Comparison = "structural" | "structured-clone";

function compareValues(
	input: {
		readonly left: unknown;
		readonly right: unknown;
		readonly propertyOrder?: "compare" | "ignore";
	},
	comparison: Comparison,
): boolean {
	const { left: first, right: second } = input;
	const snapshots = comparison === "structured-clone";
	// Absent state has no graph to inspect.
	if (first === undefined || second === undefined) {
		return first === second;
	}
	if (!snapshots && Object.is(first, second)) {
		return true;
	}
	const pending: Array<ValuePair> = [
		{ left: first, right: second, requireIdentity: false },
	];
	const leftToRight = new WeakMap<object, object>();
	const rightToLeft = new WeakMap<object, object>();
	while (pending.length !== 0) {
		const { left, right, requireIdentity } = pending.pop()!;
		const sameIdentity = Object.is(left, right);
		if (requireIdentity && !sameIdentity) {
			return false;
		}
		if (
			typeof left !== "object" ||
			left === null ||
			typeof right !== "object" ||
			right === null
		) {
			if (
				!sameIdentity ||
				(snapshots &&
					(typeof left === "symbol" || typeof left === "function"))
			) {
				return false;
			}
			continue;
		}
		if (leftToRight.has(left) || rightToLeft.has(right)) {
			if (
				leftToRight.get(left) !== right ||
				rightToLeft.get(right) !== left
			) {
				return false;
			}
			continue;
		}
		leftToRight.set(left, right);
		rightToLeft.set(right, left);
		const prototype = Object.getPrototypeOf(left);
		if (prototype !== Object.getPrototypeOf(right)) {
			return false;
		}
		// A view contributes only its native state. Enumerating its keys
		// would allocate a string for every index before comparing the bytes.
		if (
			snapshots &&
			(ArrayBuffer.isView(left) || ArrayBuffer.isView(right))
		) {
			if (!compareViews({ prototype, left, right, pending })) {
				return false;
			}
			continue;
		}
		if (snapshots && prototype === ArrayBuffer.prototype) {
			if (!compareBuffers({ left, right })) {
				return false;
			}
			continue;
		}
		if (Array.isArray(left) || Array.isArray(right)) {
			if (prototype !== Array.prototype) {
				if (snapshots || !sameIdentity) {
					return false;
				}
				continue;
			}
			if (
				!Array.isArray(left) ||
				!Array.isArray(right) ||
				left.length !== right.length
			) {
				return false;
			}
		} else if (prototype !== Object.prototype && prototype !== null) {
			const compared = Result.try(() => {
				return compareBuiltInState({
					prototype,
					left,
					right,
					pending,
					comparison,
				});
			});
			// Native methods reject objects that inherit a built-in prototype without its internal slots.
			if (Result.isFailure(compared) || compared.success === undefined) {
				if (snapshots || !sameIdentity) {
					return false;
				}
				continue;
			}
			if (!compared.success) {
				return false;
			}
		}
		const leftKeys = getEnumerableKeys(left);
		const rightKeys = getEnumerableKeys(right);
		if (
			leftKeys.length !== rightKeys.length ||
			((snapshots || input.propertyOrder === "compare") &&
				leftKeys.some((key, index) => key !== rightKeys[index]))
		) {
			return false;
		}
		for (const key of leftKeys) {
			const leftDescriptor = Object.getOwnPropertyDescriptor(left, key)!;
			const rightDescriptor = Object.getOwnPropertyDescriptor(right, key);
			if (
				rightDescriptor?.enumerable !== true ||
				"value" in leftDescriptor !== "value" in rightDescriptor
			) {
				return false;
			}
			if ("value" in leftDescriptor) {
				pending.push({
					left: leftDescriptor.value,
					right: rightDescriptor.value,
					requireIdentity: false,
				});
			} else if (snapshots || !sameIdentity) {
				return false;
			}
		}
	}
	return true;
}

function compareBuiltInState({
	prototype,
	left,
	right,
	pending,
	comparison,
}: {
	prototype: object;
	left: object;
	right: object;
	pending: Array<ValuePair>;
	comparison: Comparison;
}): boolean | undefined {
	const snapshots = comparison === "structured-clone";
	if (prototype === datePrototype) {
		if (
			!Object.is(
				datePrototype.getTime.call(left),
				datePrototype.getTime.call(right),
			)
		) {
			return false;
		}
	} else if (!snapshots && prototype === URL.prototype) {
		if (
			URL.prototype.toString.call(left) !==
			URL.prototype.toString.call(right)
		) {
			return false;
		}
	} else if (
		!snapshots &&
		(prototype === URLSearchParams.prototype ||
			prototype === Headers.prototype ||
			prototype === FormData.prototype)
	) {
		const leftEntries = readEntryList({ prototype, value: left });
		const rightEntries = readEntryList({ prototype, value: right });
		if (leftEntries.length !== rightEntries.length) {
			return false;
		}
		for (const [index, [name, value]] of leftEntries.entries()) {
			const rightEntry = rightEntries[index];
			if (rightEntry === undefined || rightEntry[0] !== name) {
				return false;
			}
			pending.push({
				left: value,
				right: rightEntry[1],
				requireIdentity: typeof value !== "string",
			});
		}
	} else if (prototype === RegExp.prototype) {
		const leftRegExp = left as RegExp;
		const rightRegExp = right as RegExp;
		if (
			!getRegExpStateDescriptors().every((descriptor) => {
				return Object.is(
					descriptor.get!.call(leftRegExp),
					descriptor.get!.call(rightRegExp),
				);
			})
		) {
			return false;
		}
		pending.push({
			left: leftRegExp.lastIndex,
			right: rightRegExp.lastIndex,
			requireIdentity: false,
		});
	} else if (prototype === Map.prototype) {
		const leftEntries = Map.prototype.entries.call(left) as MapIterator<
			[unknown, unknown]
		>;
		const rightEntries = Map.prototype.entries.call(right) as MapIterator<
			[unknown, unknown]
		>;
		while (true) {
			const leftEntry = leftEntries.next();
			const rightEntry = rightEntries.next();
			if (leftEntry.done || rightEntry.done) {
				if (leftEntry.done !== rightEntry.done) {
					return false;
				}
				break;
			}
			pending.push({
				left: leftEntry.value[0],
				right: rightEntry.value[0],
				requireIdentity: !snapshots,
			});
			pending.push({
				left: leftEntry.value[1],
				right: rightEntry.value[1],
				requireIdentity: false,
			});
		}
	} else if (prototype === Set.prototype) {
		const leftValues = Set.prototype.values.call(
			left,
		) as SetIterator<unknown>;
		const rightValues = Set.prototype.values.call(
			right,
		) as SetIterator<unknown>;
		while (true) {
			const leftMember = leftValues.next();
			const rightMember = rightValues.next();
			if (leftMember.done || rightMember.done) {
				if (leftMember.done !== rightMember.done) {
					return false;
				}
				break;
			}
			pending.push({
				left: leftMember.value,
				right: rightMember.value,
				requireIdentity: !snapshots,
			});
		}
	} else {
		return undefined;
	}
	return true;
}

function compareBuffers(input: {
	readonly left: object;
	readonly right: object;
}): boolean {
	function bytes(value: object) {
		// The intrinsic getter rejects a lookalike with no buffer slots.
		const size = Reflect.get(ArrayBuffer.prototype, "byteLength", value);
		if (
			!(value instanceof ArrayBuffer) ||
			Reflect.get(ArrayBuffer.prototype, "resizable", value)
		) {
			return undefined;
		}
		// Construction rejects a detached buffer even when its reported size is zero.
		return new Uint8Array(value, 0, size);
	}
	const left = bytes(input.left);
	const right = bytes(input.right);
	if (
		left === undefined ||
		right === undefined ||
		left.length !== right.length
	) {
		return false;
	}
	for (let index = 0; index < left.length; index++) {
		if (left[index] !== right[index]) {
			return false;
		}
	}
	return true;
}

const typedArrayPrototype: object = Object.getPrototypeOf(Uint8Array.prototype);
const typedArrayNames = new Map<object, string>(
	[
		Int8Array,
		Uint8Array,
		Uint8ClampedArray,
		Int16Array,
		Uint16Array,
		Int32Array,
		Uint32Array,
		BigInt64Array,
		BigUint64Array,
		Float32Array,
		Float64Array,
	].map((type) => [type.prototype, type.name]),
);
// Float16Array is newer than the package's ES2022 runtime requirement.
const float16Array: unknown = Reflect.get(globalThis, "Float16Array");
if (typeof float16Array === "function") {
	typedArrayNames.set(float16Array.prototype, float16Array.name);
}

function compareViews(input: {
	readonly prototype: object | null;
	readonly left: object;
	readonly right: object;
	readonly pending: Array<ValuePair>;
}): boolean {
	const { prototype, left, right, pending } = input;
	if (!ArrayBuffer.isView(left) || !ArrayBuffer.isView(right)) {
		return false;
	}
	const getters =
		prototype === DataView.prototype
			? DataView.prototype
			: typedArrayPrototype;
	// Obtain the element type from the native slot. A subclass or a view
	// with a replaced prototype is not a native snapshot of that type.
	if (getters === typedArrayPrototype) {
		const type =
			prototype === null ? undefined : typedArrayNames.get(prototype);
		if (
			type === undefined ||
			type !== Reflect.get(getters, Symbol.toStringTag, left) ||
			type !== Reflect.get(getters, Symbol.toStringTag, right)
		) {
			return false;
		}
	}
	// Read through the intrinsic getters so that shadowing properties
	// cannot disguise a different byte range or underlying buffer.
	if (
		Reflect.get(getters, "byteOffset", left) !==
			Reflect.get(getters, "byteOffset", right) ||
		Reflect.get(getters, "byteLength", left) !==
			Reflect.get(getters, "byteLength", right)
	) {
		return false;
	}
	const leftBuffer = Reflect.get(getters, "buffer", left);
	const rightBuffer = Reflect.get(getters, "buffer", right);
	if (
		Object.getPrototypeOf(leftBuffer) !== ArrayBuffer.prototype ||
		Object.getPrototypeOf(rightBuffer) !== ArrayBuffer.prototype
	) {
		return false;
	}
	pending.push({
		left: leftBuffer,
		right: rightBuffer,
		requireIdentity: false,
	});
	return true;
}

/** The entries of search parameters, headers, or form data, in iteration order, through the built-in method of the value's own prototype. */
function readEntryList(input: {
	readonly prototype: object;
	readonly value: object;
}): Array<readonly [string, unknown]> {
	const { prototype, value } = input;
	const entries: Array<readonly [string, unknown]> = [];
	function collect(entryValue: unknown, name: string): void {
		entries.push([name, entryValue]);
	}
	if (prototype === URLSearchParams.prototype) {
		URLSearchParams.prototype.forEach.call(value, collect);
	} else if (prototype === Headers.prototype) {
		Headers.prototype.forEach.call(value, collect);
	} else {
		FormData.prototype.forEach.call(value, collect);
	}
	return entries;
}

function getEnumerableKeys(value: object): Array<PropertyKey> {
	return Reflect.ownKeys(value).filter((key) =>
		Object.prototype.propertyIsEnumerable.call(value, key),
	);
}
