/**
 * `@vorma/client/react/testing` provides React component testing helpers
 * (`VormaTestProvider` and `createVormaTestClient`) backed by a real scoped
 * `AtomRegistry` and React UI adapter context.
 * Applications importing this entry must declare `effect` 4.2.1 or later,
 * `@effect/atom-react` 4.2 or later, `react` 19 or later, and `@types/react`
 * 19 or later.
 */

import { RegistryContext } from "@effect/atom-react/RegistryContext";
import { useMemo } from "react";
import type { ComponentType, ReactElement, ReactNode } from "react";
import type { AppContract, RuntimeApp } from "../../engine/generated-types.ts";
import type { DefaultErrorProps } from "../../engine/public-client.ts";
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
import { UiAdapterContext } from "../runtime.tsx";
import type {
	DefaultLinkProps,
	ReactUiAdapterCtx,
	ReactErrorComponent,
} from "../runtime.tsx";

function defaultTestErrorComponent(): ReactElement | null {
	return null;
}

/** Props accepted by `VormaTestProvider`. */
export type VormaTestProviderProps<App extends AppContract> = {
	/** Create the client outside React. Keep the session active until React unmounts the provider or finishes static rendering. */
	readonly client: VormaTestClient<App>;
	/** Default link props supplied to every React `Link` inside this provider. */
	readonly defaultLinkProps?: DefaultLinkProps;
	/** Default error component supplied to the React UI adapter context. */
	readonly defaultErrorComponent?: ComponentType<DefaultErrorProps<App>>;
	/** React subtree rendered inside the Vorma React UI adapter and `AtomRegistry` providers. */
	readonly children?: ReactNode;
};

/**
 * Provides Vorma's `AtomRegistry` and React UI adapter context so that components
 * using `<Link>`, `useVormaClient`, `useLinkState`, `useUrlSync`, or Vorma
 * atoms render and interact in tests without booting a full browser client.
 * The provider borrows the test's client. React can discard a render
 * without running effects, so the test owns setup and cleanup.
 */
export function VormaTestProvider<App extends AppContract>(
	input: VormaTestProviderProps<App>,
): ReactElement {
	const props = input as unknown as VormaTestProviderProps<RuntimeApp>;
	const {
		client: activeClient,
		defaultLinkProps,
		defaultErrorComponent,
		children,
	} = props;
	if (activeClient === undefined || activeClient === null) {
		throw new Error(
			"VormaTestProvider requires a client that the test owns.",
		);
	}
	if ("state" in props || "handlers" in props) {
		throw new Error("Pass state and handlers to createVormaTestClient.");
	}
	const { host } = activeClient;
	if (host.getFrame() === undefined) {
		throw new Error(
			"Cannot mount VormaTestProvider on a disposed Vorma client.",
		);
	}
	const uiAdapterCtx = useMemo<ReactUiAdapterCtx>(() => {
		return {
			host,
			defaultErrorComponent:
				(defaultErrorComponent as ReactErrorComponent | undefined) ??
				defaultTestErrorComponent,
			defaultLinkProps,
		};
	}, [host, defaultErrorComponent, defaultLinkProps]);

	return (
		<RegistryContext.Provider value={host.registry}>
			<UiAdapterContext.Provider value={uiAdapterCtx}>
				{children}
			</UiAdapterContext.Provider>
		</RegistryContext.Provider>
	);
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
