/** Fetch treats a dictionary member with value `undefined` as absent. */
export type FetchRequestOptions = {
	readonly [Key in keyof RequestInit]: RequestInit[Key] | undefined;
};

// Fetch reads dictionary fields by name, including inherited and non-enumerable
// properties. A spread can discard credentials policy and call unrelated getters.
export function withRequestFields(input: {
	readonly options: FetchRequestOptions | undefined;
	readonly fields: RequestInit;
	/** Records only the options that Request reads, for the caller's cache key. */
	readonly onOptionReadFn?: (key: PropertyKey, value: unknown) => void;
}): RequestInit {
	const { options, fields, onOptionReadFn } = input;
	if (options === undefined) {
		return fields;
	}
	return new Proxy(fields, {
		get(target, key) {
			if (Object.hasOwn(target, key)) {
				return Reflect.get(target, key);
			}
			const value: unknown = Reflect.get(options, key);
			onOptionReadFn?.(key, value);
			return value;
		},
	});
}
