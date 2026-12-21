import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import type { BrowserNavigationHost } from "./host.ts";
import { rememberRefreshFamilies } from "./refresh.ts";
import type { RuntimeViewDef } from "./views.ts";
import { checkRendererNeutralView } from "./views.ts";

/*
View modules load through native dynamic `import`. A view file's default
export is one view or an array of views, and a position's pattern selects the
member. The browser caches modules by URL.
*/

export type ModuleLoadError = {
	readonly kind: "module-load-error";
	readonly url: string;
	readonly cause: unknown;
};

export function selectView<View extends { readonly pattern: string }>(input: {
	readonly imported: unknown;
	readonly pattern: string;
	readonly checkViewFn: (value: unknown) => value is View;
}): Result.Result<View, string> {
	const { imported, pattern, checkViewFn } = input;
	const exported =
		typeof imported === "object" &&
		imported !== null &&
		"default" in imported
			? imported.default
			: undefined;
	const candidates: ReadonlyArray<unknown> = Array.isArray(exported)
		? exported
		: [exported];
	let selected: View | undefined;
	for (const candidate of candidates) {
		if (!checkViewFn(candidate) || candidate.pattern !== pattern) {
			continue;
		}
		if (selected !== undefined) {
			return Result.fail(
				`The view module's default export has multiple views for ${pattern}`,
			);
		}
		selected = candidate;
	}
	return selected === undefined
		? Result.fail(
				`The view module's default export has no view for ${pattern}`,
			)
		: Result.succeed(selected);
}

export function validateView(input: {
	readonly view: unknown;
	readonly pattern: string;
}): Result.Result<RuntimeViewDef, string> {
	if (!checkRendererNeutralView(input.view)) {
		return Result.fail(`Invalid view for ${input.pattern}.`);
	}
	if (input.view.pattern !== input.pattern) {
		return Result.fail(
			`The view for ${input.pattern} declares pattern ${input.view.pattern}`,
		);
	}
	const { staleTimeMillis, retainTimeMillis } = input.view;
	if (
		staleTimeMillis !== undefined &&
		!(Number.isFinite(staleTimeMillis) && staleTimeMillis > 0)
	) {
		return Result.fail(
			`The view for ${input.pattern} has a staleTimeMillis of ${String(staleTimeMillis)}, which is not a finite positive number of milliseconds`,
		);
	}
	if (
		retainTimeMillis !== undefined &&
		!(Number.isFinite(retainTimeMillis) && retainTimeMillis > 0)
	) {
		return Result.fail(
			`The view for ${input.pattern} has a retainTimeMillis of ${String(retainTimeMillis)}, which is not a finite positive number of milliseconds`,
		);
	}
	return Result.succeed(input.view);
}

/** Imports an ES module dynamically by URL. */
export function importDynamicModule(url: string): Promise<unknown> {
	return import(/* @vite-ignore */ url);
}

type ModuleLoader = BrowserNavigationHost<unknown>["loadModule"];

export function selectModuleLoader<MountTarget>(
	host: BrowserNavigationHost<MountTarget>,
	loadModuleFn: ModuleLoader | undefined,
): ModuleLoader {
	return loadModuleFn ?? ((url) => host.loadModule(url));
}

/** Loads a position's module and selects the view that has the position's pattern. */
export function loadView(input: {
	readonly url: string;
	readonly pattern: string;
	readonly loadModuleFn?: ModuleLoader;
}): Effect.Effect<RuntimeViewDef, ModuleLoadError> {
	const loadModule = input.loadModuleFn ?? importDynamicModule;
	return Effect.gen(function* () {
		const imported = yield* Effect.tryPromise({
			try: () => {
				return loadModule(input.url);
			},
			catch: (cause): ModuleLoadError => {
				return {
					kind: "module-load-error",
					url: input.url,
					cause,
				};
			},
		});
		const view = Result.flatMap(
			selectView({
				imported,
				pattern: input.pattern,
				checkViewFn: checkRendererNeutralView,
			}),
			(selected) =>
				validateView({ view: selected, pattern: input.pattern }),
		);
		if (Result.isFailure(view)) {
			return yield* Effect.fail<ModuleLoadError>({
				kind: "module-load-error",
				url: input.url,
				cause: view.failure,
			});
		}
		rememberRefreshFamilies(view.success, imported);
		return view.success;
	});
}
