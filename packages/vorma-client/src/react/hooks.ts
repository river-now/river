import { useAtomValue } from "@effect/atom-react/Hooks";
import type * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import type * as Fiber from "effect/Fiber";
import * as Queue from "effect/Queue";
import * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import { useEffect, useRef, useMemo } from "react";
import {
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
	reportUnhandledNavError,
} from "../adapter/index.ts";
import type {
	InvalidTargetError,
	LinkState,
	LinkStateRules,
	NavError,
	NavTarget,
	PageTarget,
	SyncUrlOptions,
	ViewPattern,
	VormaClientService,
} from "../engine/public-client.ts";
import { activeThemeAtom } from "../engine/theme.ts";
import type { ThemePreference } from "../engine/theme.ts";
import type { RawTarget } from "../protocol/generated-types.ts";
import { useAdapterCtx } from "./runtime.tsx";

const INVALID_LINK_KEY = makeLinkAtomKey({
	href: undefined,
	targetPattern: undefined,
	rules: undefined,
});

/** Options accepted by `useUrlSync`. */
export type UseUrlSyncOptions<Pattern extends ViewPattern = ViewPattern> =
	PageTarget<Pattern> &
		Omit<SyncUrlOptions<never, never>, "targets"> & {
			/** Disables synchronization while false. Defaults to true. */
			readonly enabled?: boolean;
			/** Optional callback invoked when URL synchronization fails with a `NavError`. */
			readonly onErrorFn?: (error: NavError) => void;
		};

/** Returns the mounted `VormaClientService` for calling Effect commands or passing to `Effect.runFork`. */
export function useVormaClient(): VormaClientService {
	return useAdapterCtx().host.client;
}

/**
 * Returns the active theme or `undefined` if the theme is disabled or failed to initialize.
 * The setter returns a Result. A failed write still updates this document.
 */
export function useTheme() {
	const theme = useAtomValue(activeThemeAtom);
	return useMemo(() => {
		if (theme === undefined) {
			return undefined;
		}
		return {
			...theme.state,
			setPreference: (preference: ThemePreference) =>
				Effect.runSync(Effect.result(theme.setPreference(preference))),
		};
	}, [theme]);
}

/** Subscribes to a single link's active and pending state via `linkSnapshotAtomFamily`. */
export function useLinkState(
	target: NavTarget,
	rules?: LinkStateRules,
): Result.Result<LinkState, InvalidTargetError> {
	const { host } = useAdapterCtx();
	const resolved = host.client.toHref(target);
	const linkKey = Result.isSuccess(resolved)
		? makeLinkAtomKey({
				href: resolved.success,
				targetPattern: (target as RawTarget).pattern,
				rules,
			})
		: INVALID_LINK_KEY;
	const snapshot = useAtomValue(linkSnapshotAtomFamily(linkKey));
	return Result.isSuccess(resolved)
		? Result.succeed(snapshot.state)
		: Result.fail(resolved.failure);
}

type UrlSyncSession = {
	readonly queue: Queue.Queue<PageTarget, Cause.Done>;
	readonly fiber: Fiber.Fiber<void, never>;
	readonly status: { exited: boolean };
};

/**
 * Keeps the browser URL synchronized with a typed Vorma page target from React
 * state. Set `enabled: false` to pause synchronization cleanly.
 */
export function useUrlSync<const Pattern extends ViewPattern>(
	options: UseUrlSyncOptions<Pattern>,
): void {
	const { host } = useAdapterCtx();
	const {
		enabled = true,
		debounceMillis,
		replace,
		scrollToTop,
		scrollToHash,
		skipWorkIndicator,
		onErrorFn,
		...target
	} = options as RawTarget &
		Omit<SyncUrlOptions<never, never>, "targets"> & {
			readonly enabled?: boolean;
			readonly onErrorFn?: (error: NavError) => void;
		};

	const resolved = host.client.toHref(target as NavTarget);
	const targetIdentity = Result.isSuccess(resolved)
		? `href\0${resolved.success}`
		: `invalid\0${resolved.failure.msg}`;

	const latestRef = useRef({
		target: target as PageTarget,
		targetIdentity,
		onErrorFn,
	});
	latestRef.current = {
		target: target as PageTarget,
		targetIdentity,
		onErrorFn,
	};

	const sessionRef = useRef<UrlSyncSession | undefined>(undefined);
	const lastSyncedTargetRef = useRef<string | undefined>(undefined);

	function startSession(): UrlSyncSession {
		stopSession();
		const queue = Effect.runSync(Queue.unbounded<PageTarget, Cause.Done>());
		const status = { exited: false };
		const fiber = Effect.runForkWith(host.getServices())(
			Effect.catch(
				host.client.syncUrl({
					targets: Stream.fromQueue(queue),
					...(debounceMillis === undefined ? {} : { debounceMillis }),
					...(replace === undefined ? {} : { replace }),
					...(scrollToTop === undefined ? {} : { scrollToTop }),
					...(scrollToHash === undefined ? {} : { scrollToHash }),
					...(skipWorkIndicator === undefined
						? {}
						: { skipWorkIndicator }),
				}),
				(error) => {
					return Effect.sync(() => {
						status.exited = true;
						if (latestRef.current.onErrorFn !== undefined) {
							latestRef.current.onErrorFn(error);
						} else {
							reportUnhandledNavError(host.client, error);
						}
					});
				},
			).pipe(
				Effect.ensuring(
					Effect.sync(() => {
						status.exited = true;
					}),
				),
			),
		);
		const activeSession: UrlSyncSession = {
			queue,
			fiber,
			status,
		};
		sessionRef.current = activeSession;
		return activeSession;
	}

	function stopSession(): void {
		const session = sessionRef.current;
		sessionRef.current = undefined;
		if (session === undefined) {
			return;
		}
		Queue.endUnsafe(session.queue);
		session.fiber.interruptUnsafe();
	}

	useEffect(() => {
		if (!enabled) {
			lastSyncedTargetRef.current = undefined;
		}
		return () => {
			lastSyncedTargetRef.current = undefined;
		};
	}, [host, enabled]);

	useEffect(() => {
		if (!enabled) {
			stopSession();
			return;
		}
		const session = startSession();
		if (lastSyncedTargetRef.current !== latestRef.current.targetIdentity) {
			lastSyncedTargetRef.current = latestRef.current.targetIdentity;
			Queue.offerUnsafe(session.queue, latestRef.current.target);
		}
		return () => {
			stopSession();
		};
	}, [
		host,
		enabled,
		debounceMillis,
		replace,
		scrollToTop,
		scrollToHash,
		skipWorkIndicator,
	]);

	useEffect(() => {
		if (!enabled) {
			return;
		}
		if (lastSyncedTargetRef.current === targetIdentity) {
			return;
		}
		const current = sessionRef.current;
		const session =
			current === undefined || current.status.exited
				? startSession()
				: current;
		lastSyncedTargetRef.current = targetIdentity;
		Queue.offerUnsafe(session.queue, latestRef.current.target);
	}, [
		host,
		enabled,
		debounceMillis,
		replace,
		scrollToTop,
		scrollToHash,
		skipWorkIndicator,
		targetIdentity,
	]);
}
