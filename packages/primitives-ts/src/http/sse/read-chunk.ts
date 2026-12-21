import * as Effect from "effect/Effect";
import { responseBytes } from "../fetch/response-bytes.ts";

/** Snapshot one response chunk. The parser can keep unread bytes while the
 * consumer processes an event and the source can reuse its buffer. */
export function readSseChunk<E>(
	reader: ReadableStreamDefaultReader<Uint8Array>,
	onFailureFn: (cause: unknown) => E,
): Effect.Effect<ReadableStreamReadResult<Uint8Array>, E> {
	return Effect.tryPromise({
		try: async () => {
			const chunk = await reader.read();
			return chunk.done
				? chunk
				: {
						done: false as const,
						value: new Uint8Array(responseBytes(chunk.value)),
					};
		},
		catch: onFailureFn,
	});
}
