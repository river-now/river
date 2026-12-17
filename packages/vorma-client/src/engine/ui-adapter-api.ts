import * as Cause from "effect/Cause";
import * as Clock from "effect/Clock";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Atom from "effect/reactivity/Atom";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Result from "effect/Result";
import * as Scope from "effect/Scope";
import { installInChildScope } from "primitives-ts/__internal";
import {
	applicationContextsAtom,
	coreCommittedFrameAtom,
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
} from "./atoms.ts";
import type { LinkAtomKey, LinkAtomSnapshot } from "./atoms.ts";
import { admitBootstrap } from "./boot.ts";
import { createClientCtx, createManagedClientFromCtx } from "./client.ts";
import {
	commitRenderFailure,
	selectStylesheets,
	awaitFrameCommit as awaitRenderedFrameCommit,
	confirmFrameCommit as confirmRenderedFrameCommit,
} from "./commit.ts";
import { VormaClient, VormaInternalCtx } from "./coordinator.ts";
import type {
	CoreFrame,
	FrameError,
	RouteEntry as CoreRouteEntry,
} from "./core-state.ts";
import type {
	ClientCtx,
	FrameCommitAck,
	MountRootTeardown,
	RendererBinding,
} from "./ctx.ts";
import { prepareErrorView, resolveBundledErrorView } from "./error-view.ts";
import { ClientBootError } from "./errors.ts";
import { reportFailure, reportUnhandledNavError } from "./events.ts";
import type { AppContract, RuntimeApp } from "./generated-types.ts";
import type { NavigationHost } from "./host.ts";
import { createLinkIntent as createInternalLinkIntent } from "./link-intent.ts";
import type { LinkIntent } from "./link-intent.ts";
import { toBrowserPageError } from "./page-error.ts";
import type { RetainResourceFn } from "./resources.ts";
import { addSyncFinalizer, checkScopeClosed, closeScope } from "./runtime.ts";
import { getCoreState, updateState } from "./state.ts";
import { checkNavigableHref, resolveTargetHref } from "./targets.ts";
import type {
	SharedClientOptions,
	VormaClientDefinition,
	VormaClientService,
} from "./types.ts";
import { brandRendererNeutralView } from "./views.ts";
import type { RendererNeutralViewDef } from "./views.ts";

export type {
	FrameCommitAck,
	MountRootTeardown,
	RendererBinding,
} from "./ctx.ts";
export type { FrameError };
export { reportUnhandledNavError, toBrowserPageError };
export type { LinkIntent };
export {
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
	type LinkAtomKey,
	type LinkAtomSnapshot,
};

/** One matched route position projected for UI adapters. */
export type RouteEntry = {
	/** Route pattern of this matched position. */
	readonly pattern: string;
	/** Decoded dynamic path parameters for this position. */
	readonly params: Readonly<Record<string, string>>;
	/** Decoded trailing splat segments for this position, or an empty array. */
	readonly splatValues: ReadonlyArray<string>;
	/** The search input that the server parsed for this position, or undefined when the position declares none. */
	readonly input: unknown;
	/** The view's client definition, or undefined for a view without one. */
	readonly view: RendererNeutralViewDef | undefined;
	/** Output returned by this position's server loader, or `undefined` when absent. */
	readonly serverOutput: unknown;
	/** Undefined when the view has no client loader or its loader failed or did not run. */
	readonly clientOutput: unknown;
	/** Route-scoped Effect `Scope` owned by this mounted layer; closes after unmount. */
	readonly scope: Scope.Scope;
	/** Ref-counted keyed resource helper shared between `clientLoader` and this mounted layer. */
	readonly retainResource: RetainResourceFn<RuntimeApp>;
};

/** Committed page snapshot projected for UI adapters. */
export type UiAdapterFrame = {
	/** Advances with each frame so a late render failure can be matched to the frame that failed. */
	readonly revision: number;
	/** Full committed destination URL of this frame. */
	readonly href: string;
	/** Successful positions from outermost layout up to the first failure, exclusive. */
	readonly entries: ReadonlyArray<RouteEntry>;
	/** First position error on this frame, or `undefined` when every position succeeded. */
	readonly error: FrameError | undefined;
};

const projectedEntries = new WeakMap<CoreRouteEntry, RouteEntry>();
const projectedFrames = new WeakMap<CoreFrame, UiAdapterFrame>();

function projectUiAdapterEntry(entry: CoreRouteEntry): RouteEntry {
	const cached = projectedEntries.get(entry);
	if (cached !== undefined) {
		return cached;
	}
	const { match } = entry;
	const projected: RouteEntry = {
		pattern: match.pattern,
		params: match.params,
		splatValues: match.splatValues,
		input: match.input,
		view: entry.view,
		serverOutput: match.serverOutput,
		clientOutput: match.clientOutput,
		scope: entry.layerResources.scope,
		retainResource: entry.layerResources.retainResource,
	};
	projectedEntries.set(entry, projected);
	return projected;
}

export function projectUiAdapterFrame(
	frame: CoreFrame | undefined,
): UiAdapterFrame | undefined {
	if (frame === undefined) {
		return undefined;
	}
	const cached = projectedFrames.get(frame);
	if (cached !== undefined) {
		return cached;
	}
	const projected: UiAdapterFrame = {
		revision: frame.revision,
		href: frame.href,
		entries: frame.entries.map(projectUiAdapterEntry),
		error: frame.error,
	};
	projectedFrames.set(frame, projected);
	return projected;
}

/** Committed frame atom already projected to the public UI adapter `UiAdapterFrame` snapshot. */
export const committedFrameAtom: Atom.Atom<UiAdapterFrame | undefined> =
	Atom.readable((get) => projectUiAdapterFrame(get(coreCommittedFrameAtom)));

/**
 * Try the route's own presentation, then successful ancestor layouts from
 * nearest to outermost, then the application default. A component that fails
 * must not catch its own failure, even if several layouts share it.
 */
export function selectErrorComponents<ErrorComponent>(input: {
	readonly frame: UiAdapterFrame;
	readonly defaultErrorComponent: ErrorComponent;
	readonly positionIndex: number;
}): {
	readonly component: ErrorComponent;
	readonly fallbacks: ReadonlyArray<ErrorComponent>;
} {
	const { frame, positionIndex, defaultErrorComponent } = input;
	const components = new Set<ErrorComponent>();
	if (
		frame.error?.positionIndex === positionIndex &&
		frame.error.presentation !== undefined
	) {
		components.add(frame.error.presentation.component as ErrorComponent);
	}
	for (let i = positionIndex - 1; i >= 0; i--) {
		const component = frame.entries[i]?.view?.childErrorComponent;
		if (component !== undefined) {
			components.add(component as ErrorComponent);
		}
	}
	components.add(defaultErrorComponent);
	const [component = defaultErrorComponent, ...fallbacks] = components;
	return { component, fallbacks };
}

export { checkNavigableHref, resolveTargetHref };
export { brandRendererNeutralView };

/** Bridge passed by `@vorma/client` to a UI adapter. */
export type VormaUiAdapterHost = {
	/** The Vorma client service owned by this UI adapter host. */
	readonly client: VormaClientService<RuntimeApp>;
	/** The scoped `AtomRegistry` owned by this UI adapter host. */
	readonly registry: AtomRegistry.AtomRegistry;
	/** Assembled Effect services for this mounted client (`VormaClient | AtomRegistry | Services`). */
	readonly getServices: () => Context.Context<
		VormaClient | AtomRegistry.AtomRegistry
	>;
	/** Returns the active host base URL used to resolve relative link hrefs. */
	readonly getBaseHref: () => string;
	/** Returns the latest projected committed frame, or `undefined` before first commit or after disposal. */
	readonly getFrame: () => UiAdapterFrame | undefined;
	/** Subscribes to projected committed `UiAdapterFrame` updates and returns an unsubscribe function. */
	readonly subscribeToFrame: (
		listener: (frame: UiAdapterFrame | undefined) => void,
	) => () => void;
	/**
	 * Signals that the renderer has committed `revision` to the screen and
	 * unmounted departing views. Settles pending commit acknowledgments up to
	 * `revision` (releasing departing output scopes) and applies scroll and
	 * focus for `revision`.
	 */
	readonly confirmFrameCommit: (revision: number) => void;
	/**
	 * Returns an Effect that completes once `confirmFrameCommit` has been
	 * called for `revision` (or a newer revision). Asynchronous UI adapters return
	 * this from `UiAdapter.awaitCommit`. Disposal interrupts pending waits.
	 */
	readonly awaitFrameCommit: (revision: number) => Effect.Effect<void>;
	/** Reports an uncaught render failure at `positionIndex` for `revision` into client error state. */
	readonly reportRenderFailure: (input: {
		readonly revision: number;
		readonly positionIndex: number;
		readonly pattern: string | undefined;
		readonly cause: unknown;
	}) => void;
	/** Reports a link target resolution or interaction failure through client failure events. */
	readonly reportLinkFailure: (cause: unknown) => void;
	/** Creates a per-link prefetch intent controller bound to this client instance. */
	readonly createLinkIntent: (input: {
		readonly getHref: () => string | undefined;
	}) => LinkIntent;
};

/** Platform-neutral UI adapter contract for React, Effect UI, native, and custom renderers. */
export type UiAdapter<MountTarget = unknown> = {
	/** Writes a static fallback after failed startup releases the renderer and services. */
	readonly renderStartupFailure?: (target: MountTarget) => void;
	/**
	 * Mounts the root on the target. Register resources in `scope` as soon as
	 * the UI adapter acquires them. Vorma closes the scope even if mounting throws.
	 * If the UI adapter returns a teardown function, Vorma awaits it first.
	 */
	readonly mountRoot: (input: {
		readonly target: MountTarget;
		readonly host: VormaUiAdapterHost;
		readonly scope: Scope.Scope;
	}) => MountRootTeardown | undefined;
	/**
	 * Called after the root mounts and after subsequent frame publications.
	 * Return `void` (or omit) for synchronous confirmation,
	 * or return a `Promise<void>` / `Effect.Effect<void>` (for example,
	 * `host.awaitFrameCommit(frame.revision)`) to hold departing output scopes
	 * open until departing views finish unmounting. If confirmation fails,
	 * the client keeps those scopes until a later frame is confirmed or the
	 * renderer is torn down. A later confirmation interrupts obsolete Effect waits.
	 */
	readonly awaitCommit?: (input: {
		readonly frame: UiAdapterFrame;
		readonly host: VormaUiAdapterHost;
	}) => FrameCommitAck;
};

function reportRenderFailureOnCtx(
	ctx: ClientCtx,
	input: {
		readonly revision: number;
		readonly positionIndex: number;
		readonly pattern: string | undefined;
		readonly cause: unknown;
	},
): void {
	reportFailure(ctx, "render", input.cause);
	const state = getCoreState(ctx);
	const frame = state.frame;
	if (
		state.lifecycle === "disposed" ||
		frame === undefined ||
		frame.revision !== input.revision ||
		!Number.isInteger(input.positionIndex) ||
		input.positionIndex < 0 ||
		input.positionIndex > frame.entries.length ||
		(frame.error !== undefined &&
			frame.error.positionIndex < input.positionIndex)
	) {
		return;
	}
	const existing = frame.error;
	const handlingError = existing?.positionIndex === input.positionIndex;
	if (!handlingError && input.positionIndex === frame.entries.length) {
		return;
	}
	if (handlingError && !existing.presentation?.stylesheets.length) {
		return;
	}
	// Keep the UI adapter's mounted fallback and the original page error when
	// the error component fails. Only the successful layouts still own CSS.
	const reported: FrameError = handlingError
		? {
				...existing,
				presentation: {
					component: existing.presentation?.component,
					stylesheets: [],
				},
			}
		: {
				positionIndex: input.positionIndex,
				pattern: input.pattern,
				error: toBrowserPageError({
					kind: "render-failure",
					pattern: input.pattern,
					cause: input.cause,
				}),
			};
	// A local boundary is immediately available. Publish only the final
	// presentation, so a fallback never mounts for an intermediate frame.
	const failure = handlingError
		? reported
		: resolveBundledErrorView(ctx, reported);
	const assets = frame.records[input.positionIndex]?.errorView;
	const failedRevision = frame.revision;
	function present(error: FrameError) {
		const current = getCoreState(ctx).frame;
		if (
			current === undefined ||
			(current.revision !== failedRevision && current.error !== failure)
		) {
			return;
		}
		const { host } = ctx;
		const applied = Result.flatMap(
			selectStylesheets(current, error),
			(stylesheets) => {
				if (
					host.moduleDelivery === "bundled" ||
					(stylesheets.length === current.stylesheets.length &&
						stylesheets.every(
							(sheet, index) =>
								sheet === current.stylesheets[index],
						))
				) {
					return Result.succeed(current.stylesheets);
				}
				return Result.flatMap(
					host.planDocumentUpdate({
						head: current.head,
						previousDocumentAttrs: current.documentAttrs,
						nextDocumentAttrs: current.documentAttrs,
						stylesheets,
						stylesheetsOnly: true,
					}),
					(plan) => {
						return Result.map(
							host.applyDocumentUpdate(plan),
							() => stylesheets,
						);
					},
				);
			},
		);
		const retiring = !handlingError && error === failure;
		if (Result.isFailure(applied)) {
			reportFailure(ctx, "error-view", applied.failure);
			// A document error cannot keep the failed subtree mounted.
			if (!retiring) {
				return;
			}
		}
		if (
			getCoreState(ctx).frame !== current ||
			getCoreState(ctx).lifecycle === "disposed"
		) {
			return;
		}
		const stylesheets = Result.isSuccess(applied)
			? applied.success
			: current.stylesheets;
		if (retiring) {
			const published = commitRenderFailure(
				ctx,
				current,
				error,
				stylesheets,
			);
			if (Result.isFailure(published)) {
				reportFailure(ctx, "render", published.failure.cause);
			}
			return;
		}
		const next = { ...current, error, stylesheets };
		updateState(ctx, (state) => {
			return state.frame === current ? { ...state, frame: next } : state;
		});
	}
	present(failure);
	if (
		!handlingError &&
		assets !== undefined &&
		ctx.host.moduleDelivery !== "bundled" &&
		getCoreState(ctx).frame?.error === failure
	) {
		// The failed layer can already be closed, or retained by a cache.
		// Error assets belong to the active failure alone.
		const superseded = Effect.callback<void>((resume) => {
			const unsubscribe = ctx.registry.subscribe(
				coreCommittedFrameAtom,
				(next) => {
					if (next?.error !== failure) {
						resume(Effect.void);
					}
				},
				{ immediate: true },
			);
			return Effect.sync(unsubscribe);
		});
		ctx.runtime.forkInScope(
			ctx.scope,
			Effect.raceFirst(
				superseded,
				Effect.scoped(
					Effect.map(
						prepareErrorView(ctx, failure, assets),
						(error) => {
							if (error?.presentation !== undefined) {
								present(error);
							}
						},
					),
				),
			),
		);
	}
}

/** Creates a `VormaUiAdapterHost` bound directly to `ctx` and `client`. */
export function createUiAdapterHost(
	ctx: ClientCtx,
	client: VormaClientService<RuntimeApp>,
	getServices: () => Context.Context<VormaClient | AtomRegistry.AtomRegistry>,
): VormaUiAdapterHost {
	return {
		client,
		registry: ctx.registry,
		getServices,
		getBaseHref: () => ctx.host.getCurrentHref(),
		getFrame: () => {
			const core = getCoreState(ctx);
			return core.lifecycle === "disposed"
				? undefined
				: projectUiAdapterFrame(core.frame);
		},
		subscribeToFrame: (listener) => {
			if (getCoreState(ctx).lifecycle === "disposed") {
				return () => undefined;
			}
			const subscription = Scope.forkUnsafe(ctx.scope, "sequential");
			addSyncFinalizer(
				subscription,
				ctx.registry.subscribe(committedFrameAtom, listener),
			);
			return () => closeScope(subscription);
		},
		confirmFrameCommit: (revision) =>
			confirmRenderedFrameCommit(ctx, revision),
		awaitFrameCommit: (revision) => awaitRenderedFrameCommit(ctx, revision),
		reportRenderFailure: (input) => reportRenderFailureOnCtx(ctx, input),
		reportLinkFailure: (cause) => reportFailure(ctx, "link", cause),
		createLinkIntent: ({ getHref }) =>
			createInternalLinkIntent({ ctx, getHref }),
	};
}

/** Options passed to `createClientDefinitionWithUiAdapter` by a UI adapter. */
export type UiAdapterDefinitionOptions<
	App extends AppContract,
	Services = never,
	ServicesError = never,
	MountTarget = unknown,
> = {
	/** Core client options supplied by the application (including `host`). */
	readonly options: SharedClientOptions<
		App,
		Services,
		ServicesError,
		MountTarget
	> & {
		readonly host: NavigationHost<MountTarget>;
	};
	/** UI adapter implementation bound to this client definition. */
	readonly uiAdapter: UiAdapter<MountTarget>;
	/** Optional task scheduler for `AtomRegistry.make` (e.g., `@effect/atom-react`'s `scheduleTask`). */
	readonly scheduleTask?: ((f: () => void) => () => void) | undefined;
};

/**
 * Creates an inert `VormaClientDefinition` (`{ layer, boot }`) bound to a
 * UI adapter and `NavigationHost`. Acquiring `layer` or `boot` inside an
 * Effect `Scope` builds `options.services` sharing `Atom.runtime.memoMap`,
 * boots the client, mounts the renderer, forks `options.browserProgram`, and
 * tears everything down in strict reverse order (awaiting async unmount
 * teardown) when the `Scope` closes.
 */
export function createClientDefinitionWithUiAdapter<
	Services = never,
	ServicesError = never,
	MountTarget = unknown,
>(
	input: UiAdapterDefinitionOptions<
		RuntimeApp,
		Services,
		ServicesError,
		MountTarget
	> & { readonly clientContract: ClientCtx["clientContract"] },
): VormaClientDefinition<RuntimeApp, Services, ServicesError> {
	const assembleContext: Effect.Effect<
		Context.Context<VormaClient | AtomRegistry.AtomRegistry | Services>,
		ClientBootError | ServicesError,
		Scope.Scope
	> = Effect.gen(function* () {
		const navigationHost = input.options.host;
		if (navigationHost === undefined) {
			return yield* Effect.fail(
				new ClientBootError({
					reason: "failure",
					msg: "A NavigationHost is required to boot a Vorma client.",
					cause: new Error(
						"Missing NavigationHost in SharedClientOptions.host.",
					),
				}),
			);
		}
		const outerScope = yield* Effect.scope;
		const ambientContext = yield* Effect.context<never>();
		const clock =
			input.options.clock ?? Context.get(ambientContext, Clock.Clock);
		const registry = AtomRegistry.make(
			input.scheduleTask === undefined
				? {}
				: { scheduleTask: input.scheduleTask },
		);

		// Dispose the registry after the renderer, client outputs, and application services.
		yield* Effect.addFinalizer(() => {
			return Effect.sync(() => {
				registry.set(applicationContextsAtom, Option.none());
				registry.dispose();
			});
		});

		let host: VormaUiAdapterHost | undefined;
		let effectiveServices: Context.Context<never> = ambientContext;

		const awaitCommitFn = input.uiAdapter.awaitCommit;
		const renderer: RendererBinding<MountTarget> = {
			mountRoot: (target, scope) => {
				if (host === undefined) {
					throw new Error(
						"UI adapter host was not initialized before mount.",
					);
				}
				return input.uiAdapter.mountRoot({ target, host, scope });
			},
			...(awaitCommitFn === undefined
				? {}
				: {
						awaitCommit: (coreFrame) => {
							if (host === undefined) {
								throw new Error(
									"UI adapter host was not initialized before commit.",
								);
							}
							const projected = projectUiAdapterFrame(coreFrame)!;
							return awaitCommitFn({ frame: projected, host });
						},
					}),
		};

		const activeCtx = createClientCtx({
			clientContract: input.clientContract,
			host: navigationHost,
			registry,
			getServices: () => effectiveServices,
			options: input.options,
			renderer,
			clock,
		});

		const managed = createManagedClientFromCtx(activeCtx);

		const coreServices = Context.add(
			Context.add(
				Context.add(
					Context.add(ambientContext, VormaClient, managed.client),
					VormaInternalCtx,
					activeCtx,
				),
				AtomRegistry.AtomRegistry,
				registry,
			),
			Clock.Clock,
			clock,
		);
		effectiveServices = coreServices;

		// Reserve teardown order before any application service can reenter
		// shutdown. Client outputs and the renderer must close before services.
		const serviceScope = yield* Scope.fork(outerScope, "sequential");
		yield* Effect.addFinalizer(managed.disposeEffect);
		const admitted = yield* admitBootstrap(activeCtx);

		const appServicesContext: Context.Context<Services> =
			input.options.services === undefined
				? (Context.empty() as Context.Context<Services>)
				: yield* Layer.buildWithMemoMap(
						input.options.services,
						registry.get(Atom.runtime.memoMap),
						serviceScope,
					).pipe(Effect.provide(coreServices));
		if (checkScopeClosed(outerScope)) {
			return yield* Effect.interrupt;
		}

		effectiveServices = Context.merge(
			ambientContext,
			appServicesContext as Context.Context<never>,
		);
		effectiveServices = Context.add(
			effectiveServices,
			VormaClient,
			managed.client,
		);
		effectiveServices = Context.add(
			effectiveServices,
			VormaInternalCtx,
			activeCtx,
		);
		effectiveServices = Context.add(
			effectiveServices,
			AtomRegistry.AtomRegistry,
			registry,
		);
		effectiveServices = Context.add(effectiveServices, Clock.Clock, clock);

		host = createUiAdapterHost(activeCtx, managed.client, () => {
			return effectiveServices as Context.Context<
				VormaClient | AtomRegistry.AtomRegistry
			>;
		});
		registry.set(applicationContextsAtom, Option.some(effectiveServices));

		yield* managed.boot(admitted);

		const assembledContext = effectiveServices as Context.Context<
			VormaClient | AtomRegistry.AtomRegistry | Services
		>;

		// Forked after the client finalizer so LIFO stops `browserProgram` FIRST.
		if (input.options.browserProgram !== undefined) {
			yield* Effect.forkIn(
				input.options.browserProgram.pipe(
					Effect.provide(assembledContext),
					Effect.catchCause((cause) => {
						return Cause.hasInterruptsOnly(cause)
							? Effect.void
							: Effect.sync(() => {
									reportFailure(
										activeCtx,
										"listener",
										Cause.squash(cause),
									);
								});
					}),
				),
				outerScope,
			);
		}

		// A host hook may have closed the caller's scope during boot.
		if (checkScopeClosed(outerScope)) {
			return yield* Effect.interrupt;
		}
		return assembledContext;
	});

	// A caller may finalize unrelated clients in parallel. Each client still
	// needs its own ordered teardown from browser program through registry.
	const acquireContext = installInChildScope(assembleContext).pipe(
		Effect.onError((cause) => {
			return Effect.sync(() => {
				const render = input.uiAdapter.renderStartupFailure;
				if (
					render === undefined ||
					input.options.host === undefined ||
					Cause.hasInterruptsOnly(cause)
				) {
					return;
				}
				const failure = Cause.findError(cause);
				if (
					Result.isSuccess(failure) &&
					failure.success instanceof ClientBootError &&
					failure.success.reason !== "failure"
				) {
					return;
				}
				const rendered = Result.try(() => {
					const target = input.options.host.resolveMountTarget(
						input.options.mountTarget,
					);
					if (Result.isSuccess(target)) {
						render(target.success);
					}
				});
				if (Result.isFailure(rendered)) {
					console.error("The startup fallback failed.");
				}
			});
		}),
	);
	const layer = Layer.effectContext(acquireContext);
	const boot = Effect.map(acquireContext, (services) =>
		Context.get(services, VormaClient),
	);

	return { layer, boot };
}
