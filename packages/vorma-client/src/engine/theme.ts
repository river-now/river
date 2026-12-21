import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Atom from "effect/reactivity/Atom";
import {
	THEME_PREFERENCES,
	THEME_PREFERENCE_LIGHT,
	THEME_PREFERENCE_DARK,
	THEME_PREFERENCE_SYSTEM,
} from "../protocol/contract.ts";
import { VormaClient } from "./coordinator.ts";
import { getClientBinding } from "./ctx.ts";

/** Vorma builds omit the controller for applications without a theme.
 * Unbundled hosts read the document configuration directly. */
export const THEME_ENABLED =
	(import.meta as ImportMeta & { readonly vormaTheme?: boolean })
		.vormaTheme !== false;

export {
	THEME_PREFERENCES,
	THEME_PREFERENCE_DARK,
	THEME_PREFERENCE_LIGHT,
	THEME_PREFERENCE_SYSTEM,
};

/** A browser theme preference that an application can persist. */
export type ThemePreference = (typeof THEME_PREFERENCES)[number];

/** Checks whether a value names a supported theme preference. */
export function checkThemePreference(value: unknown): value is ThemePreference {
	return THEME_PREFERENCES.some((preference) => preference === value);
}

/** The selected preference and the light/dark value applied to the document. */
export type ThemeState = {
	/** User-selected theme preference (`light`, `dark`, or `system`). */
	readonly preference: ThemePreference;
	/** Effective light or dark theme applied to the document root. */
	readonly resolvedTheme: Exclude<
		ThemePreference,
		typeof THEME_PREFERENCE_SYSTEM
	>;
};

/** Returns the next selection in the system, light, dark, system cycle. */
export function getNextThemePreference(
	preference: ThemePreference,
): ThemePreference {
	switch (preference) {
		case THEME_PREFERENCE_SYSTEM:
			return THEME_PREFERENCE_LIGHT;
		case THEME_PREFERENCE_LIGHT:
			return THEME_PREFERENCE_DARK;
		case THEME_PREFERENCE_DARK:
			return THEME_PREFERENCE_SYSTEM;
	}
}

/** A failed browser-storage operation retains its original cause. */
export class ThemeStorageError
	extends /* @__PURE__ */ Data.TaggedError("ThemeStorageError")<{
		/** Storage operation (`read` or `write`) that threw. */
		readonly operation: "read" | "write";
		/** Underlying error thrown by `localStorage`. */
		readonly cause: unknown;
	}> {}

/** The client has no active theme installation. */
export class ThemeUnavailableError
	extends /* @__PURE__ */ Data.TaggedError("ThemeUnavailableError")<{}> {}

/** An active theme and its scoped preference writer. */
export type ActiveTheme = {
	/** The selected preference and the light or dark theme in effect. */
	readonly state: ThemeState;
	/** Applies and saves the preference while the document theme is active. */
	readonly setPreference: (
		preference: ThemePreference,
	) => Effect.Effect<void, ThemeStorageError | ThemeUnavailableError>;
};

export const activeThemeAtom = /* @__PURE__ */ Atom.make<
	ActiveTheme | undefined
>(undefined).pipe(Atom.keepAlive);

/** The current theme, or `undefined` when the document has no active theme. */
export const themeAtom: Atom.Atom<ThemeState | undefined> =
	/* @__PURE__ */ Atom.readable((get) => get(activeThemeAtom)?.state);

/** Applies the preference while this client's theme is active. A storage
 * failure leaves the new theme active in this document. A retired client
 * fails with `ThemeUnavailableError` even if another client uses its registry. */
export function setThemePreference(
	preference: ThemePreference,
): Effect.Effect<void, ThemeUnavailableError | ThemeStorageError, VormaClient> {
	return Effect.gen(function* () {
		const client = yield* VormaClient;
		const binding = getClientBinding(client);
		if (
			binding === undefined ||
			binding.ctx.decisions.lifecycle === "disposed"
		) {
			return yield* Effect.fail(new ThemeUnavailableError());
		}
		const theme = binding.ctx.registry.get(activeThemeAtom);
		if (theme === undefined) {
			return yield* Effect.fail(new ThemeUnavailableError());
		}
		return yield* Effect.suspend(() => {
			return binding.ctx.decisions.lifecycle === "disposed"
				? Effect.fail(new ThemeUnavailableError())
				: theme.setPreference(preference);
		});
	});
}
