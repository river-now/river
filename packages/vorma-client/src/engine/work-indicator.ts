import * as Effect from "effect/Effect";
import type * as Scope from "effect/Scope";
import type {
	ActivityIndicatorConfigError,
	ActivitySource,
} from "primitives-ts/async-work/activity-indicator";
import { createActivityIndicator } from "primitives-ts/async-work/activity-indicator";
import { coreStateAtom } from "./atoms.ts";
import type { CoreState } from "./core-state.ts";
import type { ClientCtx } from "./ctx.ts";
import { reportFailure } from "./events.ts";
import { getCoreState, patchState } from "./state.ts";

/** Default delay in milliseconds before the global work indicator starts. */
export const DEFAULT_WORK_INDICATOR_START_DELAY_MILLIS = 12;

/** Default delay in milliseconds between the end of work and the indicator stopping. */
export const DEFAULT_WORK_INDICATOR_STOP_DELAY_MILLIS = 12;

/** Default minimum time in milliseconds that the global work indicator stays active. */
export const DEFAULT_WORK_INDICATOR_MIN_ACTIVE_MILLIS = 0;

/** Includes any Effect in `ctx`'s work indicator until it succeeds, fails, or is interrupted. */
export function trackWorkOnCtx<A, E, R>(
	ctx: ClientCtx,
	effect: Effect.Effect<A, E, R>,
): Effect.Effect<A, E, R> {
	return ctx.applicationActivity.track(effect);
}

function checkClientWorkActive(ctx: ClientCtx, state: CoreState): boolean {
	const options = ctx.options.workIndicator;
	return (
		(options?.skipNavs !== true &&
			state.nav !== undefined &&
			!state.nav.skipWorkIndicator) ||
		(options?.skipRevalidations !== true &&
			(state.revalidation.phase === "scheduled" ||
				state.revalidation.phase === "running") &&
			!state.revalidation.skipWorkIndicator) ||
		(options?.skipApiEndpointCalls !== true &&
			state.apiEndpointCalls.some((call) => !call.skipWorkIndicator))
	);
}

/** Combines application and client activity in one scoped work indicator. */
export function startWorkIndicator(
	ctx: ClientCtx,
): Effect.Effect<void, ActivityIndicatorConfigError, Scope.Scope> {
	const options = ctx.options.workIndicator;
	const clientWorkSource: ActivitySource = {
		getActiveCount: () =>
			checkClientWorkActive(ctx, getCoreState(ctx)) ? 1 : 0,
		subscribe: (listener) => {
			return ctx.registry.subscribe(coreStateAtom, () => {
				listener();
			});
		},
	};
	return createActivityIndicator({
		sources: [ctx.applicationActivity, clientWorkSource],
		startDelayMillis:
			options?.startDelayMillis ??
			DEFAULT_WORK_INDICATOR_START_DELAY_MILLIS,
		stopDelayMillis:
			options?.stopDelayMillis ??
			DEFAULT_WORK_INDICATOR_STOP_DELAY_MILLIS,
		minActiveMillis:
			options?.minActiveMillis ??
			DEFAULT_WORK_INDICATOR_MIN_ACTIVE_MILLIS,
		onChangeFn: (state) => {
			if (
				getCoreState(ctx).workIndicatorActive !==
				state.isIndicatorActive
			) {
				patchState(ctx, {
					workIndicatorActive: state.isIndicatorActive,
				});
			}
		},
		onSourceErrorFn: (cause) => reportFailure(ctx, "listener", cause),
	}).pipe(Effect.asVoid);
}
