import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Scope from "effect/Scope";
import type { RouteEntry } from "./core-state.ts";
import type { RuntimeApp } from "./generated-types.ts";
import { createResourceRetainer } from "./resources.ts";
import type { ClientGeneration, RetainResourceFn } from "./resources.ts";
import { addSyncFinalizer, createRetainedResource } from "./runtime.ts";

/** Reference-counted Effect `Scope` and keyed resource ownership for one route layer. */
export type LayerResources = {
	/** Effect `Scope` owned by this layer; stays open until all frames and caches release it. */
	readonly scope: Scope.Closeable;
	/** True when any finalizer was registered on `scope` or `retainResource` was invoked. */
	readonly used: boolean;
	/** Ref-counted keyed resource helper shared between `clientLoader` and mounted views. */
	readonly retainResource: RetainResourceFn<RuntimeApp>;
	/** Adds a hold on this layer; returns a release callback or `undefined` if already closed. */
	readonly retain: () => (() => void) | undefined;
};

/**
 * Creates a `LayerResources` container that belongs to one client generation.
 * When `preparationScope` is provided, an initial hold binds the layer to
 * `preparationScope` until a committed frame or cache retains it.
 */
export function createLayerResources(input: {
	readonly preparationScope?: Scope.Closeable | undefined;
	readonly owner: ClientGeneration;
	readonly onCleanupErrorFn: (cause: unknown) => void;
}): LayerResources {
	const scope = Scope.makeUnsafe("sequential");
	// Immediate navigation can discard a plan before any application code
	// uses its layers. Attach cleanup to the document on the first hold.
	let output: ReturnType<typeof createRetainedResource> | undefined;
	function retain() {
		output ??= createRetainedResource({
			owner: input.owner.documentScope,
			dispose: Scope.close(scope, Exit.void).pipe(
				Effect.catchCause((cause) => {
					return Effect.sync(() =>
						input.onCleanupErrorFn(Cause.squash(cause)),
					);
				}),
			),
		});
		return output.retain();
	}
	if (input.preparationScope !== undefined) {
		const releasePreparation = retain();
		if (releasePreparation !== undefined) {
			addSyncFinalizer(
				input.preparationScope,
				releasePreparation,
				input.onCleanupErrorFn,
			);
		}
	}

	return {
		scope,
		get used() {
			return scope.state._tag === "Open";
		},
		retainResource: createResourceRetainer({ owner: input.owner, scope }),
		retain,
	};
}

/**
 * Retains every layer in `entries` and returns a release callback that releases
 * holds in deterministic reverse hierarchical order (innermost child before
 * parent layout).
 */
export function retainLayerResources(
	entries: ReadonlyArray<RouteEntry>,
): () => void {
	const seen = new Set<LayerResources>();
	const ordered: Array<LayerResources> = [];
	for (const entry of entries) {
		if (!seen.has(entry.layerResources)) {
			seen.add(entry.layerResources);
			ordered.push(entry.layerResources);
		}
	}
	const releases: Array<() => void> = [];
	for (const resource of ordered) {
		const release = resource.retain();
		if (release !== undefined) {
			releases.push(release);
		}
	}
	let done = false;
	return () => {
		if (done) {
			return;
		}
		done = true;
		for (let index = releases.length - 1; index >= 0; index -= 1) {
			releases[index]!();
		}
	};
}
