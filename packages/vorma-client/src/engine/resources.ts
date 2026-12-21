import type * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as MutableHashMap from "effect/MutableHashMap";
import * as Option from "effect/Option";
import * as RcMap from "effect/RcMap";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Scope from "effect/Scope";
import { createJoinableScope } from "primitives-ts/__internal";
import type { VormaClient } from "./coordinator.ts";
import type { AppContract, RuntimeApp } from "./generated-types.ts";
import type { ClientServices } from "./generated-types.ts";
import { checkScopeClosed } from "./runtime.ts";

const borrow = Symbol();
declare const requires: unique symbol;

type ClientEnvironment<App extends AppContract> =
	| VormaClient
	| AtomRegistry.AtomRegistry
	| ClientServices<App>;

/** The generation scope cancels pending reads. Displayed outputs keep their holds until the renderer releases them. */
export type ClientGeneration = {
	readonly scope: Scope.Closeable;
	readonly documentScope: Scope.Closeable;
	readonly getServices: () => Context.Context<never>;
};

type Borrower = {
	readonly owner: ClientGeneration;
	readonly scope: Scope.Closeable;
};

/** A declaration identifies a family of resources. Each client generation owns its instances. */
export type Resource<
	Args extends [] | [key: unknown],
	Value,
	E = never,
	R = never,
> = {
	readonly [requires]?: R;
	readonly [borrow]: (layer: Borrower, args: Args) => Effect.Effect<Value, E>;
};

/**
 * Retains one instance per declaration and key for this route layer. Repeated
 * reads share a hold. The final view or cache release closes the resource.
 * Closing the layer interrupts pending reads.
 */
export type RetainResourceFn<App extends AppContract> = <
	Args extends [] | [key: unknown],
	Value,
	E,
>(
	resource: Resource<Args, Value, E, ClientEnvironment<App>>,
	...args: NoInfer<Args>
) => Effect.Effect<Value, E>;

export function createResourceRetainer(
	layer: Borrower,
): RetainResourceFn<RuntimeApp> {
	return (resource, ...args) => resource[borrow](layer, args);
}

/**
 * Define once alongside the feature that uses the resource, then call
 * `yield* ctx.retainResource(workspace, workspaceId)` in a client loader or use
 * `props.retainResource` in a mounted view. Omit the key for a zero-argument
 * acquisition. Keys must be immutable and use Effect equality.
 *
 * Overlapping callers within a client generation share acquisition, including
 * its typed failure. Full client invalidation starts a new generation. A later
 * call can retry after failure. Acquisition runs with the client's services
 * and a fresh resource scope, so the first caller cannot override services
 * for other consumers.
 */
export function defineResource<Args extends [] | [key: unknown], Value, E, R>(
	acquireFn: (...args: Args) => Effect.Effect<Value, E, R>,
): Resource<Args, Value, E, Exclude<R, Scope.Scope>> {
	type Shared = {
		readonly scope: Scope.Closeable;
		readonly map: RcMap.RcMap<Args, Value, E>;
		holds: number;
	};
	const generations = new WeakMap<ClientGeneration, Shared>();
	const layers = new WeakMap<
		Scope.Scope,
		MutableHashMap.MutableHashMap<Args, Value>
	>();

	function open(owner: ClientGeneration): Shared {
		const scope = Scope.makeUnsafe();
		// Evict before publishing a failure. A waiter can retry before other
		// waiters release their failed holds. A closed entry may already have
		// a replacement for the same key.
		function lookup(args: Args): Effect.Effect<Value, E, R | Scope.Scope> {
			return Effect.suspend(() => acquireFn(...args)).pipe(
				Effect.onError(() => {
					return Effect.flatMap(Effect.scope, (entry) => {
						return checkScopeClosed(entry)
							? Effect.void
							: RcMap.invalidate(map, args);
					});
				}),
			);
		}
		const map: RcMap.RcMap<Args, Value, E> = Effect.runSyncWith(
			owner.getServices() as Context.Context<R>,
		)(Scope.provide(scope)(RcMap.make({ lookup })));
		const shared = { scope, map, holds: 0 };
		generations.set(owner, shared);
		return shared;
	}

	function retain(
		{ owner, scope }: Borrower,
		key: Args,
	): Effect.Effect<Value, E> {
		return Effect.uninterruptibleMask((restore) => {
			if (
				checkScopeClosed(scope) ||
				checkScopeClosed(owner.scope) ||
				checkScopeClosed(owner.documentScope)
			) {
				return Effect.interrupt;
			}
			const held = layers.get(scope);
			if (held !== undefined) {
				const value = MutableHashMap.get(held, key);
				if (Option.isSome(value)) {
					return Effect.succeed(value.value);
				}
			}
			const shared = generations.get(owner) ?? open(owner);
			// Failed or cancelled acquisitions stay attached until their
			// cleanup finishes. A successful read stays for the layer's lifetime.
			const { scope: hold, close } = createJoinableScope(scope);
			shared.holds++;
			Effect.runSync(
				Scope.addFinalizer(
					hold,
					Effect.suspend(() => {
						if (checkScopeClosed(scope)) {
							layers.delete(scope);
						}
						shared.holds--;
						if (shared.holds !== 0) {
							return Effect.void;
						}
						generations.delete(owner);
						return Scope.close(shared.scope, Exit.void);
					}),
				),
			);
			const get: Effect.Effect<Value, E> = Effect.updateContext(
				Scope.provide(hold)(RcMap.get(shared.map, key)),
				owner.getServices,
			);
			return Effect.gen(function* () {
				// Closing this layer must interrupt its waiter even if another
				// layer still owns the shared acquisition.
				const fiber = yield* Effect.forkIn(get, hold, {
					startImmediately: true,
				});
				Fiber.runIn(fiber, owner.scope);
				const value = yield* restore(Fiber.join(fiber));
				if (
					checkScopeClosed(hold) ||
					checkScopeClosed(owner.scope) ||
					checkScopeClosed(owner.documentScope)
				) {
					return yield* Effect.interrupt;
				}
				const values =
					layers.get(scope) ?? MutableHashMap.empty<Args, Value>();
				if (MutableHashMap.has(values, key)) {
					yield* close(Exit.void);
				} else {
					MutableHashMap.set(values, key, value);
					layers.set(scope, values);
				}
				return value;
			}).pipe(
				Effect.onExit((exit) => {
					return Exit.isFailure(exit) ? close(exit) : Effect.void;
				}),
			);
		});
	}

	return { [borrow]: retain };
}
