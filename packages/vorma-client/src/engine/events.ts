import * as Stream from "effect/Stream";
import { createBoundedBroadcast } from "primitives-ts/__internal";
import type { ClientCtx } from "./ctx.ts";
import type { NavError } from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import { getCoreState } from "./state.ts";
import type {
	ClientEvent,
	FailureSource,
	VormaClientService,
} from "./types.ts";

const reportedNavErrors = new WeakSet<NavError>();
const navFailureReporters = new WeakMap<
	VormaClientService<RuntimeApp>,
	(error: NavError) => void
>();

type PublishedEvent = Exclude<ClientEvent, { kind: "events-missed" }>;

export function createClientEvents() {
	const broadcast = createBoundedBroadcast<PublishedEvent>();
	const events = broadcast.deliveries.pipe(
		Stream.map(({ value, missed }): Array<ClientEvent> => {
			return missed === 0
				? [value]
				: [{ kind: "events-missed", count: missed }, value];
		}),
		Stream.flattenIterable,
	);
	return { events, publish: broadcast.publish, shutdown: broadcast.shutdown };
}

export function publishEvent(ctx: ClientCtx, event: PublishedEvent): void {
	if (getCoreState(ctx).lifecycle !== "disposed") {
		ctx.clientEvents.publish(event);
	}
}

/**
 * Reports a failure that Vorma handled itself. The report goes to
 * `console.error` and to the event stream, which can forward it to error
 * tracking without knowing its source.
 */
export function reportFailure(
	ctx: ClientCtx,
	source: FailureSource,
	cause: unknown,
): void {
	console.error(`Vorma reported a failure (${source}).`, cause);
	publishEvent(ctx, { kind: "failure-reported", source, cause });
}

/** Associates a client instance with its `"nav"` failure reporting callback. */
export function registerNavFailureReporter(
	client: VormaClientService<RuntimeApp>,
	reporterFn: (error: NavError) => void,
): void {
	navFailureReporters.set(client, reporterFn);
}

/** Records that `error` was already reported through the client's `"nav"` failure channel. */
export function markNavErrorReported(error: NavError): NavError {
	reportedNavErrors.add(error);
	return error;
}

/**
 * Reports an unhandled `NavError` through `client`'s `"nav"` failure channel
 * unless the navigation engine already reported that exact error.
 */
export function reportUnhandledNavError(
	client: VormaClientService<RuntimeApp>,
	error: NavError,
): void {
	if (reportedNavErrors.has(error)) {
		return;
	}
	reportedNavErrors.add(error);
	const reporterFn = navFailureReporters.get(client);
	if (reporterFn !== undefined) {
		reporterFn(error);
	} else {
		console.error("Vorma reported a failure (nav).", error);
	}
}
