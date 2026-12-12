import { useAtomValue } from "@effect/atom-react/Hooks";
import {
	RegistryContext,
	scheduleTask,
} from "@effect/atom-react/RegistryContext";
import type * as Scope from "effect/Scope";
import {
	Component,
	createContext,
	useContext,
	useLayoutEffect,
	useMemo,
} from "react";
import type { ComponentProps, ComponentType, ReactNode } from "react";
import {
	committedFrameAtom,
	createClientDefinitionWithAdapter,
	selectErrorComponents,
	toBrowserPageError,
} from "../adapter/index.ts";
import type {
	CoreOptions,
	Frame,
	FrameError,
	MountRootTeardown,
	PageError,
	RetainResourceFn,
	RouteEntry,
	VormaAdapterHost,
	VormaClientDefinition,
} from "../adapter/index.ts";
import { createBrowserHost } from "../browser/index.ts";
import type { LinkBehaviorProps } from "../engine/adapter-shared/link.ts";
import type {
	ErrorViewDeclaredErrorOf,
	ErrorViewPattern,
} from "../engine/public-client.ts";

/** Default props shared by every React `Link`; props on an individual `Link` take precedence. */
export type DefaultLinkProps = Partial<
	LinkBehaviorProps & Omit<ComponentProps<"a">, "href" | "children">
>;

export type ReactErrorComponent = ComponentType<{
	readonly error: PageError;
}>;

/** Options for creating a Vorma React client definition (`{ layer, boot }`). */
export type VormaClientOptions<
	Services = never,
	ServicesError = never,
> = CoreOptions<Services, ServicesError, HTMLElement> & {
	/** Optional explicit mount root element; defaults to `#vorma-root` when using the browser host. */
	readonly rootElement?: HTMLElement;
	/**
	 * Vorma calls this once after the first page commits to mount `RootOutlet`
	 * into `rootElement` and returns the unmount function called on disposal.
	 */
	readonly renderFn: (args: {
		readonly RootOutlet: ComponentType;
		readonly rootElement: HTMLElement;
	}) => MountRootTeardown;
	/** Handles boot failures and failures without a working route error component. */
	readonly defaultErrorComponent: ComponentType<{
		readonly error: PageError<ErrorViewDeclaredErrorOf<ErrorViewPattern>>;
	}>;
	/** Props that every `Link` starts from; a prop on the link wins. */
	readonly defaultLinkProps?: DefaultLinkProps;
};

export type ReactAdapterCtx = {
	readonly host: VormaAdapterHost;
	readonly defaultErrorComponent: ReactErrorComponent;
	readonly defaultLinkProps: DefaultLinkProps | undefined;
};

export const AdapterContext = createContext<ReactAdapterCtx | null>(null);

export function useAdapterCtx(): ReactAdapterCtx {
	const ctx = useContext(AdapterContext);
	if (ctx === null) {
		throw new Error(
			"A Vorma React component renders only inside the tree that createVormaClient mounts.",
		);
	}
	return ctx;
}

function useCommittedFrame(): Frame | undefined {
	return useAtomValue(committedFrameAtom);
}

type BoundaryCaughtState =
	| { readonly kind: "clear" }
	| { readonly kind: "caught"; readonly cause: unknown };

type BaseBoundaryProps = {
	readonly host: VormaAdapterHost;
	readonly positionIndex: number;
	readonly pattern: string | undefined;
	readonly revision: number;
	readonly children: ReactNode;
};

type FallbackBoundaryProps = BaseBoundaryProps & {
	readonly fallbackErrorComponent: ReactErrorComponent;
};

type PositionBoundaryProps = BaseBoundaryProps & {
	readonly frameFailure: FrameError | undefined;
	readonly frame: Frame;
	readonly defaultErrorComponent: ReactErrorComponent;
};

type BoundaryState = {
	readonly revision: number;
	readonly caught: BoundaryCaughtState;
};

abstract class BaseErrorBoundary<
	Props extends BaseBoundaryProps,
> extends Component<Props, BoundaryState> {
	override state: BoundaryState = {
		revision: this.props.revision,
		caught: { kind: "clear" },
	};

	private cachedError:
		| {
				readonly cause: unknown;
				readonly pattern: string | undefined;
				readonly error: PageError;
		  }
		| undefined;

	static getDerivedStateFromProps(
		props: BaseBoundaryProps,
		state: BoundaryState,
	): BoundaryState | null {
		return props.revision === state.revision
			? null
			: { revision: props.revision, caught: { kind: "clear" } };
	}

	static getDerivedStateFromError(cause: unknown): Partial<BoundaryState> {
		return { caught: { kind: "caught", cause } };
	}

	override componentDidCatch(cause: unknown): void {
		this.props.host.reportRenderFailure({
			revision: this.props.revision,
			positionIndex: this.props.positionIndex,
			pattern: this.props.pattern,
			cause,
		});
	}

	protected readRenderError(cause: unknown): PageError {
		if (
			this.cachedError !== undefined &&
			Object.is(this.cachedError.cause, cause) &&
			this.cachedError.pattern === this.props.pattern
		) {
			return this.cachedError.error;
		}
		const error = toBrowserPageError({
			kind: "render-failure",
			pattern: this.props.pattern,
			cause,
		});
		this.cachedError = { cause, pattern: this.props.pattern, error };
		return error;
	}
}

class FallbackBoundary extends BaseErrorBoundary<FallbackBoundaryProps> {
	override render(): ReactNode {
		if (this.state.caught.kind === "caught") {
			const Fallback = this.props.fallbackErrorComponent;
			return (
				<Fallback
					error={this.readRenderError(this.state.caught.cause)}
				/>
			);
		}
		return this.props.children;
	}
}

/**
 * Single per-position error boundary. Keeps the rendered error component
 * mounted across `reportRenderFailure`'s frame update for the same revision.
 */
class PositionBoundary extends BaseErrorBoundary<PositionBoundaryProps> {
	override render(): ReactNode {
		const activeError =
			this.state.caught.kind === "caught"
				? this.readRenderError(this.state.caught.cause)
				: this.props.frameFailure?.error;
		if (activeError !== undefined) {
			const { component: ErrorView, fallbacks } = selectErrorComponents(
				this.props,
			);
			let errorNode = <ErrorView error={activeError} />;
			// A route error view can load after a layout fallback has thrown.
			// Reset the enclosing boundaries when the new view takes precedence.
			const presentationKey =
				this.props.frameFailure?.presentation === undefined
					? undefined
					: this.props.revision;
			for (const fallback of fallbacks) {
				errorNode = (
					<FallbackBoundary
						key={presentationKey}
						host={this.props.host}
						positionIndex={this.props.positionIndex}
						pattern={this.props.pattern}
						revision={this.props.revision}
						fallbackErrorComponent={fallback}
					>
						{errorNode}
					</FallbackBoundary>
				);
			}
			return errorNode;
		}
		return this.props.children;
	}
}

type RuntimeViewComponent = ComponentType<{
	readonly pattern: string;
	readonly params: Readonly<Record<string, string>>;
	readonly splatValues: ReadonlyArray<string>;
	readonly input: unknown;
	readonly serverOutput: unknown;
	readonly clientOutput: unknown;
	readonly scope: Scope.Scope;
	readonly retainResource: RetainResourceFn;
	readonly Outlet: ComponentType;
}>;

function PassThroughComponent(props: { readonly Outlet: ComponentType }) {
	const Outlet = props.Outlet;
	return <Outlet />;
}

function MatchedView(props: {
	readonly entry: RouteEntry;
	readonly view: NonNullable<RouteEntry["view"]>;
	readonly Outlet: ComponentType;
}) {
	const { entry, Outlet } = props;
	const ViewComponent = (props.view.component ??
		PassThroughComponent) as RuntimeViewComponent;
	return useMemo(() => {
		return (
			<ViewComponent
				pattern={entry.pattern}
				params={entry.params}
				splatValues={entry.splatValues}
				input={entry.input}
				serverOutput={entry.serverOutput}
				clientOutput={entry.clientOutput}
				scope={entry.scope}
				retainResource={entry.retainResource}
				Outlet={Outlet}
			/>
		);
	}, [ViewComponent, entry, Outlet]);
}

function EntryAtPosition(props: { readonly positionIndex: number }) {
	const frame = useCommittedFrame();
	const positionIndex = props.positionIndex;
	const entry = frame?.entries[positionIndex];
	const Outlet = useMemo<ComponentType>(() => {
		return function Outlet() {
			return <ViewOutlet positionIndex={positionIndex + 1} />;
		};
	}, [positionIndex]);
	if (frame === undefined || entry === undefined) {
		return null;
	}
	if (entry.view === undefined) {
		return <ViewOutlet positionIndex={positionIndex + 1} />;
	}
	return (
		<MatchedView
			key={entry.pattern}
			entry={entry}
			view={entry.view}
			Outlet={Outlet}
		/>
	);
}

export function ViewOutlet(props: {
	readonly positionIndex: number;
}): ReactNode {
	const { host, defaultErrorComponent } = useAdapterCtx();
	const frame = useCommittedFrame();
	const revision = frame?.revision;
	useLayoutEffect(() => {
		if (props.positionIndex === 0 && revision !== undefined) {
			host.confirmFrameCommit(revision);
		}
	}, [host, props.positionIndex, revision]);
	if (frame === undefined) {
		return null;
	}
	const failure =
		frame.error !== undefined &&
		frame.error.positionIndex === props.positionIndex
			? frame.error
			: undefined;
	return (
		<PositionBoundary
			host={host}
			positionIndex={props.positionIndex}
			pattern={
				failure?.pattern ?? frame.entries[props.positionIndex]?.pattern
			}
			revision={frame.revision}
			frameFailure={failure}
			frame={frame}
			defaultErrorComponent={defaultErrorComponent}
		>
			<EntryAtPosition positionIndex={props.positionIndex} />
		</PositionBoundary>
	);
}

/** Creates an inert Vorma React client definition (`{ layer, boot }`). */
export function createVormaClient<Services = never, ServicesError = never>(
	options: VormaClientOptions<Services, ServicesError>,
): VormaClientDefinition<Services, ServicesError> {
	const {
		renderFn,
		defaultErrorComponent,
		defaultLinkProps,
		rootElement,
		host: providedHost,
		mountTarget,
		...coreOptions
	} = options;
	const navigationHost =
		providedHost ??
		createBrowserHost({
			...(rootElement === undefined ? {} : { rootElement }),
			...(coreOptions.loadModuleFn === undefined
				? {}
				: { loadModuleFn: coreOptions.loadModuleFn }),
		});
	const resolvedMountTarget = mountTarget ?? rootElement;
	return createClientDefinitionWithAdapter({
		options: {
			...coreOptions,
			host: navigationHost,
			...(resolvedMountTarget === undefined
				? {}
				: { mountTarget: resolvedMountTarget }),
		},
		scheduleTask,
		adapter: {
			mountRoot: ({ target, host }) => {
				const adapterCtx: ReactAdapterCtx = {
					host,
					defaultErrorComponent:
						defaultErrorComponent as ReactErrorComponent,
					defaultLinkProps,
				};
				function RootOutlet() {
					return (
						<RegistryContext.Provider value={host.registry}>
							<AdapterContext.Provider value={adapterCtx}>
								<ViewOutlet positionIndex={0} />
							</AdapterContext.Provider>
						</RegistryContext.Provider>
					);
				}
				return renderFn({ RootOutlet, rootElement: target });
			},
			awaitCommit: ({ frame, host }) =>
				host.awaitFrameCommit(frame.revision),
		},
	});
}
