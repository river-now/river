import { useAtomValue } from "@effect/atom-react/Hooks";
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import * as Stream from "effect/Stream";
import { useEffect, useLayoutEffect, useRef, useMemo } from "react";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type { RawTarget } from "../engine/generated-types.ts";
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
import {
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
	reportUnhandledNavError,
} from "../ui-adapter/index.ts";
import { useUiAdapterCtx } from "./runtime.tsx";

const INVALID_LINK_KEY = makeLinkAtomKey({
	href: undefined,
	targetPattern: undefined,
	rules: undefined,
});

/** Options accepted by `useUrlSync`. */
export type UseUrlSyncOptions<
	App extends AppContract,
	Pattern extends ViewPattern<App> = ViewPattern<App>,
> = PageTarget<App, Pattern> &
	Omit<SyncUrlOptions<App, never, never>, "targets"> & {
		/** Disables synchronization while false. Defaults to true. */
		readonly enabled?: boolean;
		/** Optional callback invoked when URL synchronization fails with a `NavError`. */
		readonly onErrorFn?: (error: NavError) => void;
	};

/** Returns the mounted `VormaClientService` for calling Effect commands or passing to `Effect.runFork`. */
export function useVormaClient(): VormaClientService<RuntimeApp> {
	return useUiAdapterCtx().host.client;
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
	target: NavTarget<RuntimeApp>,
	rules?: LinkStateRules,
): Result.Result<LinkState, InvalidTargetError> {
	const { host } = useUiAdapterCtx();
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

/**
 * Keeps the browser URL synchronized with a typed Vorma page target from React
 * state. Each distinct target uses the options in effect when it was supplied.
 * Set `enabled: false` to withdraw a pending update and pause synchronization.
 */
export function useUrlSync<const Pattern extends ViewPattern<RuntimeApp>>(
	options: UseUrlSyncOptions<RuntimeApp, Pattern>,
): void {
	const { host } = useUiAdapterCtx();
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
		Omit<SyncUrlOptions<RuntimeApp, never, never>, "targets"> & {
			readonly enabled?: boolean;
			readonly onErrorFn?: (error: NavError) => void;
		};

	const resolved = host.client.toHref(target as NavTarget<RuntimeApp>);
	const targetIdentity = Result.isSuccess(resolved)
		? `href\0${resolved.success}`
		: `invalid\0${resolved.failure.msg}`;

	const errorHandler = useRef(onErrorFn);
	useLayoutEffect(() => {
		errorHandler.current = onErrorFn;
	}, [onErrorFn]);

	// A change to options alone must neither discard a pending target nor
	// reapply a previous target after an independent navigation.
	useEffect(() => {
		if (!enabled) {
			return;
		}
		const fiber = Effect.runForkWith(host.getServices())(
			Effect.catch(
				host.client.syncUrl({
					targets: Stream.make(target as PageTarget<RuntimeApp>),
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
						if (errorHandler.current !== undefined) {
							errorHandler.current(error);
						} else {
							reportUnhandledNavError(host.client, error);
						}
					});
				},
			),
		);
		return () => {
			fiber.interruptUnsafe();
		};
	}, [host, enabled, targetIdentity]);
}
