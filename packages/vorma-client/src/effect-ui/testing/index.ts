/**
 * `@vorma/client/effect-ui/testing` provides Effect UI component testing
 * helpers (`createVormaTestLayer` and `createVormaTestClient`) backed by a
 * real scoped `AtomRegistry`, `VormaCommandsLayer`, and Effect UI adapter
 * context.
 * Applications importing this entry must declare `effect` 4.2.1 or later.
 */

import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import type * as AtomRegistry from "effect/reactivity/AtomRegistry";
import type { VormaClient } from "../../engine/coordinator.ts";
import type { AppContract, RuntimeApp } from "../../engine/generated-types.ts";
import {
	buildMemoryPageResponse,
	createMemoryHost,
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
import { effectUiAdapterCtxAtom } from "../services.ts";
import type { EffectUiAdapterCtx } from "../services.ts";

const DefaultTestError = errorComponent<DefaultErrorProps<RuntimeApp>>(
	(h) => h.div,
);

/** Options accepted by `createVormaTestLayer`. */
export type VormaEffectUiTestLayerOptions<App extends AppContract> = {
	/** Pre-created `VormaTestClient`; mutually exclusive with `state` and `handlers`. */
	readonly client?: VormaTestClient<App>;
	/** Initial state seed used to create an internal `VormaTestClient` when `client` is omitted. */
	readonly state?: VormaTestStateSeed;
	/** Optional operation overrides used to create an internal `VormaTestClient` when `client` is omitted. */
	readonly handlers?: VormaTestClientHandlers<App>;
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
 *
 * Keep the layer's `Scope` open for the lifetime of any mounted component
 * (for example, wrap the test body with `Effect.scoped` and
 * `Effect.provide(createVormaTestLayer(...))`, pass it to Effect UI `TestHost`,
 * or build it inside the mount's `Scope` with `Layer.build`).
 */
export function createVormaTestLayer<App extends AppContract>(
	input?: VormaEffectUiTestLayerOptions<App>,
): Layer.Layer<VormaClient | AtomRegistry.AtomRegistry | VormaCommandServices> {
	const options = input as unknown as
		| VormaEffectUiTestLayerOptions<RuntimeApp>
		| undefined;
	if (
		options?.client !== undefined &&
		(options.state !== undefined || options.handlers !== undefined)
	) {
		throw new Error(
			"Pass either `client` or `state`/`handlers` to createVormaTestLayer, not both.",
		);
	}
	checkDefaultLinkAttrs(options?.defaultLinkProps);
	const baseLayer: Layer.Layer<VormaClient | AtomRegistry.AtomRegistry> =
		Layer.effectContext(
			Effect.gen(function* () {
				const ownsClient = options?.client === undefined;
				const activeClient =
					options?.client ??
					createVormaTestClient<RuntimeApp>({
						...(options?.state === undefined
							? {}
							: { state: options.state }),
						...(options?.handlers === undefined
							? {}
							: { handlers: options.handlers }),
					});
				const uiAdapterCtx: EffectUiAdapterCtx = {
					host: activeClient.host,
					defaultErrorComponent: errorComponent(
						options?.defaultErrorComponent ?? DefaultTestError,
					),
					defaultLinkProps: options?.defaultLinkProps,
				};
				activeClient.registry.set(
					effectUiAdapterCtxAtom,
					Option.some(uiAdapterCtx),
				);
				yield* Effect.addFinalizer(() => {
					return Effect.sync(() => {
						activeClient.registry.set(
							effectUiAdapterCtxAtom,
							Option.none(),
						);
						if (ownsClient) {
							activeClient.dispose();
						}
					});
				});
				return activeClient.host.getServices();
			}),
		);
	return Layer.provideMerge(VormaCommandsLayer, baseLayer);
}

export {
	buildMemoryPageResponse,
	createMemoryHost,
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
