import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import { installInChildScope } from "primitives-ts/__internal";
import {
	checkThemePreference,
	ThemeStorageError,
	ThemeUnavailableError,
} from "../engine/theme.ts";
import type {
	ThemeState,
	ThemePreference,
	ActiveTheme,
} from "../engine/theme.ts";
import {
	DOM_EVENT_CHANGE,
	DOM_EVENT_PAGESHOW,
	DOM_EVENT_STORAGE,
	THEME_DARK_MEDIA_QUERY,
	THEME_META_SELECTOR,
	THEME_PREFERENCES,
	THEME_PREFERENCE_DARK,
	THEME_PREFERENCE_LIGHT,
	THEME_PREFERENCE_SYSTEM,
} from "../protocol/contract.ts";
import { applyThemeMeta } from "./theme-meta.ts";

export type ThemeConfig = {
	/** `localStorage` key used to persist the theme preference. */
	readonly storageKey: string;
	/** The preference to use when storage has no valid selection or cannot be read initially. */
	readonly defaultPreference: ThemePreference;
};

/** Rejects installing a second theme owner on the same browser window. */
export class ThemeAlreadyInstalledError
	extends /* @__PURE__ */ Data.TaggedError(
		"ThemeAlreadyInstalledError",
	)<{}> {}

/** Browser API setup failed while installing theme management. */
export class ThemeBrowserError
	extends /* @__PURE__ */ Data.TaggedError("ThemeBrowserError")<{
		/** Underlying error thrown by the browser DOM or media-query API. */
		readonly cause: unknown;
	}> {}

/** Installation rejects a second owner of the same window's root theme classes. */
export type ThemeInstallError = ThemeAlreadyInstalledError | ThemeBrowserError;

type ThemeLifecycle =
	| { readonly kind: "initializing" }
	| { readonly kind: "active"; readonly state: ThemeState }
	| { readonly kind: "disposed" };

const installedWindows = new WeakSet<Window>();

function parseStoredPreference(
	value: string | null,
): ThemePreference | undefined {
	return checkThemePreference(value) ? value : undefined;
}

function addScopedListener(input: {
	readonly target: EventTarget;
	readonly eventName: string;
	readonly listener: EventListener;
}): Effect.Effect<void, ThemeBrowserError, Scope.Scope> {
	return Effect.acquireRelease(
		Effect.try({
			try: () => {
				input.target.addEventListener(input.eventName, input.listener);
			},
			catch: (cause) => new ThemeBrowserError({ cause }),
		}),
		() => {
			return Effect.sync(() => {
				Result.try(() => {
					input.target.removeEventListener(
						input.eventName,
						input.listener,
					);
				});
			});
		},
	).pipe(Effect.asVoid);
}

/** A document owns its root classes and browser listeners until the client scope closes. */
export function installTheme(input: {
	readonly window: Window;
	readonly onChangeFn: (theme: ActiveTheme | undefined) => void;
	readonly config: ThemeConfig;
	readonly onStorageErrorFn: (error: ThemeStorageError) => void;
}): Effect.Effect<void, ThemeInstallError, Scope.Scope> {
	const install: Effect.Effect<void, ThemeInstallError, Scope.Scope> =
		Effect.gen(function* () {
			const { window: targetWindow, onStorageErrorFn } = input;
			const { storageKey, defaultPreference } = input.config;

			function readPreference(): Result.Result<
				ThemePreference,
				ThemeStorageError
			> {
				return Result.try({
					try: () => {
						return (
							parseStoredPreference(
								targetWindow.localStorage.getItem(storageKey),
							) ?? defaultPreference
						);
					},
					catch: (cause) =>
						new ThemeStorageError({ operation: "read", cause }),
				});
			}

			let lifecycle: ThemeLifecycle = { kind: "initializing" };

			yield* Effect.acquireRelease(
				Effect.suspend(() => {
					if (installedWindows.has(targetWindow)) {
						return Effect.fail(new ThemeAlreadyInstalledError());
					}
					installedWindows.add(targetWindow);
					return Effect.void;
				}),
				() => {
					return Effect.sync(() => {
						installedWindows.delete(targetWindow);
					});
				},
			);

			const mediaQuery = yield* Effect.try({
				try: () => targetWindow.matchMedia(THEME_DARK_MEDIA_QUERY),
				catch: (cause) => new ThemeBrowserError({ cause }),
			});

			function resolveState(preference: ThemePreference): ThemeState {
				return Object.freeze({
					preference,
					resolvedTheme:
						preference === THEME_PREFERENCE_SYSTEM
							? mediaQuery.matches
								? THEME_PREFERENCE_DARK
								: THEME_PREFERENCE_LIGHT
							: preference,
				});
			}

			function applyDocumentTheme(state: ThemeState): void {
				const classes = targetWindow.document.documentElement.classList;
				classes.remove(...THEME_PREFERENCES);
				classes.add(state.preference);
				if (state.preference === THEME_PREFERENCE_SYSTEM) {
					classes.add(state.resolvedTheme);
				}
				for (const meta of targetWindow.document.head.querySelectorAll<HTMLMetaElement>(
					THEME_META_SELECTOR,
				)) {
					applyThemeMeta(meta);
				}
			}

			function publishState(next: ThemeState): void {
				if (lifecycle.kind !== "active") {
					return;
				}
				if (
					lifecycle.state.preference !== next.preference ||
					lifecycle.state.resolvedTheme !== next.resolvedTheme
				) {
					lifecycle = { kind: "active", state: next };
					input.onChangeFn({ state: next, setPreference });
				}
			}

			function applyPreference(preference: ThemePreference): void {
				const next = resolveState(preference);
				applyDocumentTheme(next);
				publishState(next);
			}

			function refreshStoredPreference(): void {
				if (lifecycle.kind !== "active") {
					return;
				}
				const preference = readPreference();
				if (Result.isFailure(preference)) {
					applyPreference(lifecycle.state.preference);
					onStorageErrorFn(preference.failure);
				} else {
					applyPreference(preference.success);
				}
			}

			function handleSystemChange(): void {
				if (
					lifecycle.kind === "active" &&
					lifecycle.state.preference === THEME_PREFERENCE_SYSTEM
				) {
					applyPreference(THEME_PREFERENCE_SYSTEM);
				}
			}

			function handleStorage(event: Event): void {
				if (lifecycle.kind !== "active") {
					return;
				}
				const storageEvent = event as StorageEvent;
				if (
					storageEvent.key !== null &&
					storageEvent.key !== storageKey
				) {
					return;
				}
				const storage = Result.try({
					try: () => targetWindow.localStorage,
					catch: (cause) =>
						new ThemeStorageError({ operation: "read", cause }),
				});
				if (Result.isFailure(storage)) {
					onStorageErrorFn(storage.failure);
				} else if (storageEvent.storageArea === storage.success) {
					refreshStoredPreference();
				}
			}

			yield* addScopedListener({
				target: mediaQuery,
				eventName: DOM_EVENT_CHANGE,
				listener: handleSystemChange,
			});
			yield* addScopedListener({
				target: targetWindow,
				eventName: DOM_EVENT_STORAGE,
				listener: handleStorage,
			});
			yield* addScopedListener({
				target: targetWindow,
				eventName: DOM_EVENT_PAGESHOW,
				listener: refreshStoredPreference,
			});

			const initialPreference = readPreference();
			const initial = yield* Effect.try({
				try: () => {
					const resolved = resolveState(
						Result.isSuccess(initialPreference)
							? initialPreference.success
							: defaultPreference,
					);
					applyDocumentTheme(resolved);
					return resolved;
				},
				catch: (cause) => new ThemeBrowserError({ cause }),
			});

			lifecycle = { kind: "active", state: initial };

			// Register disposal after listeners so LIFO transitions to disposed
			// before listener teardown runs.
			yield* Effect.addFinalizer(() => {
				return Effect.sync(() => {
					if (lifecycle.kind === "active") {
						lifecycle = { kind: "disposed" };
						input.onChangeFn(undefined);
					}
				});
			});

			if (Result.isFailure(initialPreference)) {
				onStorageErrorFn(initialPreference.failure);
			}

			function setPreference(preference: ThemePreference) {
				return Effect.suspend<
					void,
					ThemeStorageError | ThemeUnavailableError,
					never
				>(() => {
					if (lifecycle.kind !== "active") {
						return Effect.fail(new ThemeUnavailableError());
					}
					const saved = Result.try({
						try: () => {
							targetWindow.localStorage.setItem(
								storageKey,
								preference,
							);
						},
						catch: (cause) => {
							return new ThemeStorageError({
								operation: "write",
								cause,
							});
						},
					});
					applyPreference(preference);
					return Result.isFailure(saved)
						? Effect.fail(saved.failure)
						: Effect.void;
				});
			}
			input.onChangeFn({ state: initial, setPreference });
		});
	return installInChildScope(() => install);
}

export function installDocumentTheme(input: {
	readonly config: string;
	readonly onChangeFn: (theme: ActiveTheme | undefined) => void;
	readonly onStorageErrorFn: (error: ThemeStorageError) => void;
}) {
	return Effect.gen(function* () {
		const values: unknown = yield* Effect.try({
			try: () => JSON.parse(input.config) as unknown,
			catch: (cause) => new ThemeBrowserError({ cause }),
		});
		if (
			!Array.isArray(values) ||
			values.length !== 2 ||
			typeof values[0] !== "string" ||
			!checkThemePreference(values[1])
		) {
			return yield* Effect.fail(
				new ThemeBrowserError({
					cause: new Error("Invalid Vorma theme configuration."),
				}),
			);
		}
		yield* installTheme({
			window,
			config: { storageKey: values[0], defaultPreference: values[1] },
			onChangeFn: input.onChangeFn,
			onStorageErrorFn: input.onStorageErrorFn,
		});
	});
}
