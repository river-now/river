const typedArrayPrototype: object = Object.getPrototypeOf(Uint8Array.prototype);

// Fetch requires Uint8Array. The intrinsic getter works across realms
// even when the source overrides its own tag.
export function responseBytes(value: Uint8Array): Uint8Array {
	if (
		Reflect.get(typedArrayPrototype, Symbol.toStringTag, value) !==
		Uint8Array.name
	) {
		throw new TypeError("The response body contains a non-byte chunk.");
	}
	return value;
}
