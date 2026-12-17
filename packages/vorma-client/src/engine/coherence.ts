import * as Result from "effect/Result";
import { HTTP_PROTOCOL } from "../protocol/contract.ts";
import type { RouteRecord } from "../protocol/wire.ts";
import { checkCoherenceToken } from "../protocol/wire.ts";
import { getBootMetadata } from "./boot-metadata.ts";
import type { CommittedFrame } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";

const { coherence, responseHeaders } = HTTP_PROTOCOL;

export type ConfirmedInvalidation = {
	readonly source: "mutation" | "live";
	readonly unaffected: ReadonlySet<string>;
};

function canReuseProof(
	ctx: ClientCtx,
	frame: CommittedFrame,
	record: RouteRecord,
): boolean {
	return (
		frame.readSequence >= ctx.firstReusableSequence &&
		!ctx.invalidatedRecords.has(record)
	);
}

/** An immediate transition can keep displaying a layer after invalidation,
 * but a new frame must not inherit that layer's retired proof. */
export function retainMountedRecord(
	ctx: ClientCtx,
	frame: CommittedFrame,
	record: RouteRecord,
): RouteRecord {
	if (
		record.coherenceToken === undefined ||
		canReuseProof(ctx, frame, record)
	) {
		return record;
	}
	const { coherenceToken: _proof, ...withoutProof } = record;
	return withoutProof;
}

/** Preserve position even for untracked ancestors. Only mounted successful
 * results can back an unchanged marker, independently of cache retention. */
function mountedRecords(
	ctx: ClientCtx,
): ReadonlyArray<RouteRecord | undefined> {
	const { frame, lifecycle } = ctx.coreState;
	if (
		lifecycle !== "ready" ||
		frame.coherence === undefined ||
		frame.generation !== ctx.generation ||
		frame.assetBuildId !== getBootMetadata(ctx).clientBuildId
	) {
		return [];
	}
	return frame.entries.map((_, index) => {
		const record = frame.records[index];
		return record !== undefined &&
			index < (frame.error?.positionIndex ?? Infinity) &&
			record.hasServerLoader &&
			record.serverOutput.kind === "present" &&
			checkCoherenceToken(record.coherenceToken) &&
			canReuseProof(ctx, frame, record)
			? record
			: undefined;
	});
}

function collectTokens(records: ReadonlyArray<RouteRecord | undefined>) {
	const tokens = new Set<string>();
	for (const record of records) {
		if (record?.coherenceToken !== undefined) {
			tokens.add(record.coherenceToken);
		}
	}
	return tokens;
}

export function checkMountedRecordsAffected(
	ctx: ClientCtx,
	invalidation: ConfirmedInvalidation,
): boolean {
	return mountedRecords(ctx).some((record) => {
		return (
			record?.coherenceToken !== undefined &&
			!invalidation.unaffected.has(record.coherenceToken)
		);
	});
}

export function activeTokens(ctx: ClientCtx): ReadonlyArray<string> {
	const tokens = collectTokens(mountedRecords(ctx));
	for (const query of ctx.activeQueries) {
		const token = query.readCoherenceToken();
		if (token !== undefined) {
			tokens.add(token);
		}
	}
	return [...tokens];
}

export function encodeTokenHeader(
	tokens: ReadonlyArray<string>,
): string | undefined {
	if (tokens.length === 0 || tokens.length > coherence.maxHeaderTokens) {
		return undefined;
	}
	const encoded = JSON.stringify(tokens);
	return encoded.length <= coherence.maxHeaderBytes ? encoded : undefined;
}

export function pageSubmission(ctx: ClientCtx) {
	const records = mountedRecords(ctx);
	const header = encodeTokenHeader([...collectTokens(records)]);
	return header === undefined ? undefined : { header, records };
}

export function invalidateMountedRecords(
	ctx: ClientCtx,
	unaffectedTokens?: ReadonlySet<string>,
): void {
	if (unaffectedTokens === undefined) {
		ctx.firstReusableSequence = ctx.lastSequence + 1;
	} else {
		for (const record of ctx.coreState.frame?.records ?? []) {
			if (
				record.coherenceToken !== undefined &&
				!unaffectedTokens.has(record.coherenceToken)
			) {
				ctx.invalidatedRecords.add(record);
			}
		}
	}
	ctx.syncLiveInvalidation();
}

export function readQueryToken(
	ctx: ClientCtx,
	headers: Headers,
): string | undefined {
	const token = headers.get(responseHeaders.coherenceToken);
	return checkCoherenceToken(token) &&
		headers.get(responseHeaders.clientBuildId) ===
			getBootMetadata(ctx).clientBuildId
		? token
		: undefined;
}

/** Only an exact submitted token outside the invalidation set proves that a
 * result survived a write. A new, pending, or untracked result must refresh. */
export function readUnaffectedTokens(
	submitted: ReadonlyArray<string>,
	encoded: string | null,
): ReadonlySet<string> | undefined {
	if (encoded === null || encoded.length > coherence.live.maxFrameBytes) {
		return undefined;
	}
	const parsed = Result.try(() => JSON.parse(encoded) as unknown);
	if (Result.isFailure(parsed) || !Array.isArray(parsed.success)) {
		return undefined;
	}
	const unaffected = new Set(submitted);
	for (const index of parsed.success) {
		if (
			typeof index !== "number" ||
			!Number.isSafeInteger(index) ||
			index < 0 ||
			index >= submitted.length ||
			!unaffected.delete(submitted[index]!)
		) {
			return undefined;
		}
	}
	return unaffected;
}
