import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Stream from "effect/Stream";
import * as Subscription from "effect/ui/Subscription";
import { compareValuesForStructuralEquality } from "primitives-ts/value-comparison";
import { urlSyncTarget } from "../browser/url-sync.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import { clientStateAtom, VormaClient } from "../engine/public-client.ts";
import type {
	ClientEvent,
	ClientState,
	NavError,
	PageTarget,
	SyncUrlOptions,
	PagePattern,
} from "../engine/public-client.ts";
import { reportUnhandledNavError } from "../ui-adapter/index.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";

/** Options accepted by `urlSyncSubscription`. */
export type UrlSyncSubscriptionOptions<
	App extends AppContract,
	Pattern extends PagePattern<App> = PagePattern<App>,
	Msg = never,
> = PageTarget<App, Pattern> &
	Omit<SyncUrlOptions<App, never, never>, "targets"> & {
		/** Disables synchronization while false. Defaults to true. */
		readonly enabled?: boolean;
		/** Optional custom subscription name passed to Effect UI's `Subscription.direct`. */
		readonly name?: string;
		/** Optional extra dependency key values appended to the subscription identity. */
		readonly key?: Subscription.Deps;
		/** Optional callback converting a synchronization `NavError` into a component message. */
		readonly onErrorFn?: (error: NavError) => Msg;
	};

function normalizeDeps(
	deps: Subscription.Deps | undefined,
): ReadonlyArray<Subscription.Dep> {
	if (deps === undefined) {
		return [];
	}
	return typeof deps === "object" && deps !== null ? deps : [deps];
}

/**
 * Subscribes to a selected slice of `ClientState` from `AtomRegistry`,
 * dispatching `toMsgFn` initially and whenever the selected value changes
 * under structural equality, including property order. For pure view rendering, prefer reading
 * `VormaClientState`, `VormaPageState`, `VormaNavState`, or another `UiAtom`
 * directly in `reads`.
 */
export function clientStateSubscription<Selected, Msg>(options: {
	readonly name?: string;
	readonly key?: Subscription.Deps;
	readonly selectFn: (state: ClientState<RuntimeApp>) => Selected;
	readonly toMsgFn: (selected: Selected) => Msg;
}): Subscription.Subscription<Msg, AtomRegistry.AtomRegistry> {
	const name =
		options.name ?? EFFECT_UI_CONTRACT.subscriptionNames.clientState;
	return Subscription.direct(
		name,
		options.key,
		{ selectFn: options.selectFn, toMsgFn: options.toMsgFn },
		(context, controls) => {
			const registry = Context.get(context, AtomRegistry.AtomRegistry);
			let last:
				| { readonly kind: "unset" }
				| { readonly kind: "set"; readonly value: Selected } = {
				kind: "unset",
			};

			function publish(
				stateOption: Option.Option<ClientState<RuntimeApp>>,
			): void {
				if (Option.isNone(stateOption)) {
					return;
				}
				controls.enter((latest) => {
					const selected = latest.selectFn(stateOption.value);
					if (
						last.kind === "set" &&
						compareValuesForStructuralEquality({
							propertyOrder: "compare",
							left: last.value,
							right: selected,
						})
					) {
						return;
					}
					last = { kind: "set", value: selected };
					controls.emit(latest.toMsgFn(selected));
				});
			}

			const unsubscribe = registry.subscribe(clientStateAtom, publish);
			return {
				start: () => {
					publish(registry.get(clientStateAtom));
				},
				close: unsubscribe,
			};
		},
	);
}

/**
 * Subscribes to settled API endpoint calls and reported client failures from
 * `observeClientEvents()`.
 */
export function clientEventsSubscription<Msg>(options: {
	readonly name?: string;
	readonly key?: Subscription.Deps;
	readonly toMsgFn: (event: ClientEvent) => Msg | undefined;
}): Subscription.Subscription<Msg, VormaClient> {
	const name =
		options.name ?? EFFECT_UI_CONTRACT.subscriptionNames.clientEvents;
	return Subscription.direct(
		name,
		options.key,
		{ toMsgFn: options.toMsgFn },
		(context, controls) => {
			const client = Context.get(context, VormaClient);
			const fiber = Effect.runForkWith(context)(
				Stream.runForEach(client.events, (event) => {
					return Effect.sync(() => {
						controls.enter((latest) => {
							const msg = latest.toMsgFn(event);
							if (msg !== undefined) {
								controls.emit(msg);
							}
						});
					});
				}),
			);
			return () => {
				fiber.interruptUnsafe();
			};
		},
	);
}

/**
 * Synchronizes the browser URL with a typed Vorma page target while subscribed.
 * Each distinct target uses the options in effect when it was supplied.
 * Set `enabled: false` or omit the subscription to withdraw a pending update.
 */
export function urlSyncSubscription<
	const Pattern extends PagePattern<RuntimeApp>,
	Msg = never,
>(
	options: UrlSyncSubscriptionOptions<RuntimeApp, Pattern, Msg>,
): Subscription.Subscription<Msg, VormaClient> {
	const { name, key, enabled = true, onErrorFn } = options;
	const { identity, request } = urlSyncTarget(options);
	const deps: ReadonlyArray<Subscription.Dep> = [
		...normalizeDeps(key),
		enabled,
		identity,
	];
	const subscriptionName =
		name ?? EFFECT_UI_CONTRACT.subscriptionNames.urlSync;
	return Subscription.direct(
		subscriptionName,
		deps,
		{ onErrorFn },
		(context, controls) => {
			if (!enabled) {
				return () => {};
			}
			const client = Context.get(context, VormaClient);
			const fiber = Effect.runForkWith(context)(
				Effect.catch(client.syncUrl(request), (error) => {
					return Effect.sync(() => {
						controls.enter((latest) => {
							if (latest.onErrorFn !== undefined) {
								controls.emit(latest.onErrorFn(error));
							} else {
								reportUnhandledNavError(client, error);
							}
						});
					});
				}),
			);
			return () => {
				fiber.interruptUnsafe();
			};
		},
	);
}
