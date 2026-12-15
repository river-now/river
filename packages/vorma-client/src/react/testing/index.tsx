/**
 * `@vorma/client/react/testing` provides React component testing helpers
 * (`VormaTestProvider` and `createVormaTestClient`) backed by a real scoped
 * `AtomRegistry` and React UI adapter context.
 * Applications importing this entry must declare `effect` 4.2.1 or later,
 * `@effect/atom-react` 4.2 or later, `react` 19 or later, and `@types/react`
 * 19 or later.
 */

import { RegistryContext } from "@effect/atom-react/RegistryContext";
import { useEffect, useMemo } from "react";
import type { ComponentType, ReactElement, ReactNode } from "react";
import type { AppContract, RuntimeApp } from "../../engine/generated-types.ts";
import type { DefaultErrorProps } from "../../engine/public-client.ts";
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
	/** Pre-created `VormaTestClient`; mutually exclusive with `state` and `handlers`. */
	readonly client?: VormaTestClient<App>;
	/** Initial state seed used to create an internal `VormaTestClient` when `client` is omitted. */
	readonly state?: VormaTestStateSeed;
	/** Optional operation overrides used to create an internal `VormaTestClient` when `client` is omitted. */
	readonly handlers?: VormaTestClientHandlers<App>;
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
 */
export function VormaTestProvider<App extends AppContract>(
	input: VormaTestProviderProps<App>,
): ReactElement {
	const props = input as unknown as VormaTestProviderProps<RuntimeApp>;
	if (
		props.client !== undefined &&
		(props.state !== undefined || props.handlers !== undefined)
	) {
		throw new Error(
			"Pass either `client` or `state`/`handlers` to VormaTestProvider, not both.",
		);
	}
	const fallbackEntry = useMemo(() => {
		if (props.client !== undefined) {
			return undefined;
		}
		return {
			client: createVormaTestClient<RuntimeApp>({
				...(props.state === undefined ? {} : { state: props.state }),
				...(props.handlers === undefined
					? {}
					: { handlers: props.handlers }),
			}),
			pendingDispose: false,
		};
	}, [props.client, props.state, props.handlers]);

	useEffect(() => {
		if (fallbackEntry === undefined) {
			return;
		}
		// Cancel a StrictMode simulated-unmount microtask disposal when React remounts synchronously.
		fallbackEntry.pendingDispose = false;
		return () => {
			fallbackEntry.pendingDispose = true;
			queueMicrotask(() => {
				if (fallbackEntry.pendingDispose) {
					fallbackEntry.client.dispose();
				}
			});
		};
	}, [fallbackEntry]);

	const activeClient = props.client ?? fallbackEntry!.client;
	const uiAdapterCtx = useMemo<ReactUiAdapterCtx>(() => {
		return {
			host: activeClient.host,
			defaultErrorComponent:
				(props.defaultErrorComponent as
					| ReactErrorComponent
					| undefined) ?? defaultTestErrorComponent,
			defaultLinkProps: props.defaultLinkProps,
		};
	}, [
		activeClient.host,
		props.defaultErrorComponent,
		props.defaultLinkProps,
	]);

	return (
		<RegistryContext.Provider value={activeClient.registry}>
			<UiAdapterContext.Provider value={uiAdapterCtx}>
				{props.children}
			</UiAdapterContext.Provider>
		</RegistryContext.Provider>
	);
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
