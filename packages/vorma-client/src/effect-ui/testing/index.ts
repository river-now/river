/**
 * `@vorma/client/effect-ui/testing` provides Effect UI component testing
 * helpers (`createVormaTestLayer` and `createVormaTestClient`) backed by a
 * real scoped `AtomRegistry`, `VormaCommandsLayer`, and Effect UI adapter
 * context.
 * Applications importing this entry must declare `effect` 4.2.1 or later.
 */

import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Scope from "effect/Scope";
import type { VormaClient } from "../../engine/coordinator.ts";
import { VormaInternalCtx } from "../../engine/coordinator.ts";
import type { AppContract, RuntimeApp } from "../../engine/generated-types.ts";
import {
	buildMemoryPageResponse,
	createMemoryHost,
	createScopedVormaTestClient,
	createVormaTestClient,
} from "../../testing/index.ts";
import type {
	MemoryEndpointHandler,
	MemoryEndpointReply,
	MemoryHost,
	MemoryHostOptions,
	MemoryRouteHandler,
	MemoryRoutePayload,
	MemoryScrollAndFocusCall,
	MemoryStylesheetMode,
	MemoryWireRoute,
	VormaTestAssetPreloadCall,
	VormaTestCalls,
	VormaTestClient,
	VormaTestClientHandlers,
	VormaTestClientOptions,
	VormaTestNavCall,
	VormaTestPageMatch,
	VormaTestPrefetchCall,
	VormaTestRenderFailure,
	VormaTestStateSeed,
} from "../../testing/index.ts";
import { VormaCommandsLayer } from "../commands.ts";
import type { VormaCommandServices } from "../commands.ts";
import { errorComponent } from "../read-only.ts";
import { checkDefaultLinkAttrs } from "../schemas.ts";
import type {
	DefaultErrorProps,
	DefaultLinkProps,
	EffectUiErrorComponent,
} from "../schemas.ts";
import { mountEffectUiAdapterCtx } from "../services.ts";
import type { EffectUiAdapterCtx } from "../services.ts";

const DefaultTestError = errorComponent<DefaultErrorProps<RuntimeApp>>(
	(h) => h.div,
);

type TestLayerClientOptions<App extends AppContract> =
	| {
			/** Borrow the client's state and handlers for this layer. */
			readonly client: VormaTestClient<App>;
			/** Configure state when creating the borrowed client. */
			readonly state?: never;
			/** Configure handlers when creating the borrowed client. */
			readonly handlers?: never;
	  }
	| {
			/** Omit the client to let the layer own a new client. */
			readonly client?: never;
			/** Initial page state for the new client. */
			readonly state?: VormaTestStateSeed;
			/** Operation overrides for the new client. */
			readonly handlers?: VormaTestClientHandlers<App>;
	  };

/** Options accepted by `createVormaTestLayer`. */
export type VormaEffectUiTestLayerOptions<App extends AppContract> =
	TestLayerClientOptions<App> & {
		/** Default link props supplied to every Effect UI `Link` rendered under this test layer. */
		readonly defaultLinkProps?: DefaultLinkProps;
		/** Default error component stored in the Effect UI adapter context. */
		readonly defaultErrorComponent?: EffectUiErrorComponent<
			DefaultErrorProps<App>
		>;
	};

/**
 * Creates a scoped Effect `Layer` providing `VormaClient`, `AtomRegistry`,
 * `VormaCommandsLayer`, and the Effect UI adapter context so that components
 * using Effect UI `Link`, `VormaPageState`, `VormaLinkState`, or Vorma
 * Commands can be mounted and tested without booting a full browser client.
 * Only one active adapter can supply the configuration in a given client's
 * registry. Reuse the same layer for components sharing that client.
 * The layer waits for cleanup of a client that it creates. The caller
 * owns a supplied client and must dispose it after the layer closes.
 *
 * Keep the layer's `Scope` open for the lifetime of any mounted component
 * (for example, wrap the test body with `Effect.scoped` and
 * `Effect.provide(createVormaTestLayer(...))`, pass it to Effect UI `TestHost`,
 * or build it inside the mount's `Scope` with `Layer.build`).
 */
export function createVormaTestLayer<App extends AppContract>(
	input?: VormaEffectUiTestLayerOptions<App>,
): Layer.Layer<VormaClient | AtomRegistry.AtomRegistry | VormaCommandServices> {
	const { client, state, handlers, defaultLinkProps, defaultErrorComponent } =
		(input ?? {}) as unknown as VormaEffectUiTestLayerOptions<RuntimeApp>;
	if (client === null) {
		throw new TypeError("Supply a test client or omit the client option.");
	}
	if (
		client !== undefined &&
		(state !== undefined || handlers !== undefined)
	) {
		throw new Error(
			"Pass either `client` or `state`/`handlers` to createVormaTestLayer, not both.",
		);
	}
	checkDefaultLinkAttrs(defaultLinkProps);
	const errorView =
		defaultErrorComponent === undefined
			? DefaultTestError
			: errorComponent(defaultErrorComponent);
	const baseLayer: Layer.Layer<VormaClient | AtomRegistry.AtomRegistry> =
		Layer.effectContext(
			Effect.gen(function* () {
				const activeClient =
					client ??
					(yield* createScopedVormaTestClient<RuntimeApp>({
						...(state === undefined ? {} : { state }),
						...(handlers === undefined ? {} : { handlers }),
					}));
				const services = activeClient.host.getServices();
				const ctx = Context.getUnsafe(services, VormaInternalCtx);
				// A supplied client's session may end before the test layer.
				const mountScope = Scope.forkUnsafe(ctx.scope, "sequential");
				yield* Effect.addFinalizer((exit) =>
					Scope.close(mountScope, exit),
				);
				const uiAdapterCtx: EffectUiAdapterCtx = {
					host: activeClient.host,
					defaultErrorComponent: errorView,
					defaultLinkProps,
				};
				mountEffectUiAdapterCtx(ctx, mountScope, uiAdapterCtx);
				return services;
			}),
		);
	return Layer.provideMerge(VormaCommandsLayer, baseLayer);
}

export {
	buildMemoryPageResponse,
	createMemoryHost,
	createScopedVormaTestClient,
	createVormaTestClient,
	type MemoryEndpointHandler,
	type MemoryEndpointReply,
	type MemoryHost,
	type MemoryHostOptions,
	type MemoryRouteHandler,
	type MemoryRoutePayload,
	type MemoryScrollAndFocusCall,
	type MemoryStylesheetMode,
	type MemoryWireRoute,
	type VormaTestAssetPreloadCall,
	type VormaTestCalls,
	type VormaTestClient,
	type VormaTestClientHandlers,
	type VormaTestClientOptions,
	type VormaTestNavCall,
	type VormaTestPageMatch,
	type VormaTestPrefetchCall,
	type VormaTestRenderFailure,
	type VormaTestStateSeed,
};
