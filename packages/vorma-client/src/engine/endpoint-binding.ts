import { ENDPOINT_OPTION_FIELDS } from "./contract.ts";
import type {
	EndpointDescriptor,
	RawEndpointOptions,
} from "./generated-types.ts";

type BoundEndpointCall<Descriptor, Options> = Descriptor &
	Pick<Options, keyof Options & keyof RawEndpointOptions>;

/** The generated module provides the descriptor. Request preparation reads
 * caller fields on the original object so that it can report getter failures
 * through the same error channel as a direct call. */
export function bindEndpointCall<
	const Descriptor extends EndpointDescriptor,
	Options extends RawEndpointOptions,
>(
	descriptor: Descriptor,
	options: Options | undefined,
): BoundEndpointCall<Descriptor, Options> {
	const call = { ...descriptor };
	if (options !== undefined) {
		for (const field of ENDPOINT_OPTION_FIELDS) {
			Object.defineProperty(call, field, {
				enumerable: true,
				get: () => Reflect.get(options, field),
			});
		}
	}
	return call as BoundEndpointCall<Descriptor, Options>;
}
