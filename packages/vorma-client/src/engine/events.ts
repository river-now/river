import * as Stream from "effect/Stream";
import { createBoundedBroadcast } from "primitives-ts/__internal";
import type { FailureSource } from "../protocol/contract.ts";
import {
	BUILD_REFUSAL_MSG,
	THEME_FAILURE_MESSAGES,
	invalidImmediateViewMessage,
	reportedFailureMessage,
} from "../protocol/contract.ts";
import type { ClientCtx } from "./ctx.ts";
import { getClientBinding } from "./ctx.ts";
import type { NavError } from "./errors.ts";
import type { RuntimeApp } from "./generated-types.ts";
import { reportDiagnostic } from "./runtime.ts";
import { getCoreState } from "./state.ts";
import type { ClientEvent, VormaClientService } from "./types.ts";

const reportedNavErrors = new WeakSet<NavError>();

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
 * Automatic diagnostics may reach shared logs. Only an explicit subscriber
 * gets the cause, which can include application data, headers, and full URLs.
 */
export function reportFailure(
	ctx: ClientCtx,
	report:
		| FailureSource
		| {
				readonly source: "theme";
				readonly operation: "install" | "storage";
		  }
		| { readonly source: "revalidation"; readonly reason: "build-skew" }
		| { readonly source: "immediate-pack"; readonly pattern: string },
	cause: unknown,
): void {
	const source = typeof report === "string" ? report : report.source;
	const msg = reportedFailureMessage(source);
	if (typeof report === "string") {
		reportDiagnostic(msg);
	} else {
		switch (report.source) {
			case "theme":
				reportDiagnostic(msg, THEME_FAILURE_MESSAGES[report.operation]);
				break;
			case "revalidation":
				reportDiagnostic(msg, BUILD_REFUSAL_MSG);
				break;
			case "immediate-pack":
				reportDiagnostic(
					msg,
					invalidImmediateViewMessage(report.pattern),
				);
				break;
		}
	}
	publishEvent(ctx, { kind: "failure-reported", source, cause });
}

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
	const reporterFn = getClientBinding(client)?.reportNavFailureFn;
	if (reporterFn !== undefined) {
		reporterFn(error);
	} else {
		reportDiagnostic(reportedFailureMessage("nav"));
	}
}
