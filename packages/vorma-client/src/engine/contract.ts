import type { RawEndpointOptions } from "./generated-types.ts";

/** Only these fields can come from the caller of a generated endpoint. */
export const ENDPOINT_OPTION_FIELDS = /* @__PURE__ */ Object.keys({
	params: true,
	splatValues: true,
	input: true,
	formInput: true,
	requestOptions: true,
	skipWorkIndicator: true,
	skipAutoRevalidate: true,
	supersedeKey: true,
} satisfies Record<keyof RawEndpointOptions, true>) as ReadonlyArray<
	keyof RawEndpointOptions
>;
