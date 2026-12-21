import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import { FetchError } from "./error.ts";
import { responseBytes } from "./response-bytes.ts";

function readFailure(cause: unknown): FetchError {
	return new FetchError({ cause });
}

/** Reads a Fetch response as UTF-8 text. Interruption cancels the owned
 * reader even when the stream is independent of the request's signal. */
export function readResponseText(
	response: Response,
): Effect.Effect<string, FetchError> {
	return Effect.acquireUseRelease(
		Effect.try({
			try: () => {
				if (response.bodyUsed) {
					throw new TypeError(
						"The response body has already been read.",
					);
				}
				return response.body?.getReader();
			},
			catch: readFailure,
		}),
		(reader) => {
			if (reader === undefined) {
				return Effect.succeed("");
			}
			return Effect.tryPromise({
				try: async () => {
					const decoder = new TextDecoder();
					let text = "";
					while (true) {
						const chunk = await reader.read();
						if (chunk.done) {
							return text + decoder.decode();
						}
						text += decoder.decode(responseBytes(chunk.value), {
							stream: true,
						});
					}
				},
				catch: readFailure,
			});
		},
		(reader, exit) => {
			return Effect.sync(() => {
				if (reader !== undefined) {
					// A custom underlying source may never finish cancellation.
					if (Exit.isFailure(exit)) {
						void reader.cancel().catch(() => undefined);
					}
					reader.releaseLock();
				}
			});
		},
	);
}
