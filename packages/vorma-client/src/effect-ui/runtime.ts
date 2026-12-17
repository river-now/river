import * as Cause from "effect/Cause";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Schema from "effect/Schema";
import * as Scope from "effect/Scope";
import * as Command from "effect/ui/Command";
import * as Component from "effect/ui/Component";
import * as BrowserHost from "effect/ui/html/BrowserHost";
import * as Html from "effect/ui/html/Html";
import * as Renderer from "effect/ui/Renderer";
import * as UiSchema from "effect/ui/UiSchema";
import type * as View from "effect/ui/View";
import { createBrowserHost } from "../browser/index.ts";
import { createStartupRenderer } from "../browser/startup.ts";
import type { StartupFallbackOptions } from "../browser/startup.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type { VormaClient } from "../engine/public-client.ts";
import type { ClientContract } from "../protocol/wire.ts";
import {
	createClientDefinitionWithUiAdapter,
	selectErrorComponents,
	toBrowserPageError,
} from "../ui-adapter/index.ts";
import type {
	SharedClientOptions,
	PageError,
	RouteEntry,
	VormaUiAdapterHost,
	VormaClientDefinition,
} from "../ui-adapter/index.ts";
import { VormaCommandsLayer } from "./commands.ts";
import type { VormaCommandServices } from "./commands.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { errorComponent, layoutForProps } from "./read-only.ts";
import { MountedViewProps, checkDefaultLinkAttrs } from "./schemas.ts";
import type {
	DefaultErrorProps,
	DefaultLinkProps,
	EffectUiErrorComponent,
	EffectUiRuntimeComponent,
	OutletSlotName,
} from "./schemas.ts";
import {
	effectUiAdapterCtxAtom,
	VormaUiAdapterCtxShared,
	VormaCommittedFrameRevision,
	VormaPositionSlot,
} from "./services.ts";
import type { EffectUiAdapterCtx } from "./services.ts";

/** Services automatically supplied by `@vorma/client/effect-ui` to every mounted component tree. */
export type VormaProvidedServices =
	| Html.Host
	| VormaClient
	| AtomRegistry.AtomRegistry
	| VormaCommandServices;

/** Options for creating a Vorma Effect UI client definition (`{ layer, boot }`). */
export type VormaClientOptions<
	App extends AppContract,
	Services = never,
	ServicesError = never,
> = SharedClientOptions<App, Services, ServicesError, HTMLElement> &
	StartupFallbackOptions & {
		/** Optional explicit mount root element; defaults to `#vorma-root` when using the browser host. */
		readonly rootElement?: HTMLElement;
		/** Handles page errors without a working route error component. */
		readonly defaultErrorComponent: EffectUiErrorComponent<
			DefaultErrorProps<App>,
			VormaProvidedServices | NoInfer<Services>
		>;
		/** Defaults for omitted and explicitly undefined `Link` props. */
		readonly defaultLinkProps?: DefaultLinkProps;
		/** Optional root key forwarded to `BrowserHost.mountEffect` for repeated mounts in one document. */
		readonly key?: string;
	};

const PositionRecovery = Schema.Union([
	Schema.Struct({ kind: Schema.Literal("healthy"), epoch: Schema.Number }),
	Schema.Struct({
		kind: Schema.Literal("failed"),
		epoch: Schema.Number,
		failedAtRevision: Schema.Number,
	}),
]);

type PositionRecoveryState = typeof PositionRecovery.Type;

type RenderErrorCacheEntry = {
	readonly cause: unknown;
	readonly pattern: string | undefined;
	readonly error: PageError;
};

const viewPropsByEntry = new WeakMap<RouteEntry, MountedViewProps>();
const renderErrorCacheByHost = new WeakMap<
	VormaUiAdapterHost,
	Map<number, RenderErrorCacheEntry>
>();

function projectViewProps(entry: RouteEntry): MountedViewProps {
	const cached = viewPropsByEntry.get(entry);
	if (cached !== undefined) {
		return cached;
	}
	const projected = new MountedViewProps(entry);
	viewPropsByEntry.set(entry, projected);
	return projected;
}

function readCachedRenderError(input: {
	readonly host: VormaUiAdapterHost;
	readonly positionIndex: number;
	readonly pattern: string | undefined;
	readonly cause: unknown;
}): PageError {
	let byPosition = renderErrorCacheByHost.get(input.host);
	if (byPosition === undefined) {
		byPosition = new Map();
		renderErrorCacheByHost.set(input.host, byPosition);
	}
	const existing = byPosition.get(input.positionIndex);
	if (
		existing !== undefined &&
		Object.is(existing.cause, input.cause) &&
		existing.pattern === input.pattern
	) {
		return existing.error;
	}
	const error = toBrowserPageError({
		kind: "render-failure",
		pattern: input.pattern,
		cause: input.cause,
	});
	byPosition.set(input.positionIndex, {
		cause: input.cause,
		pattern: input.pattern,
		error,
	});
	return error;
}

function checkHasOutletSlot(
	component: EffectUiRuntimeComponent,
): component is Component.Mountable<
	MountedViewProps,
	never,
	Component.Requirements<EffectUiRuntimeComponent>,
	OutletSlotName
> {
	return component.definition.slots.includes(
		EFFECT_UI_CONTRACT.slotNames.outlet,
	);
}

class ReportRenderFailureCommand extends Command.Service<ReportRenderFailureCommand>()(
	EFFECT_UI_CONTRACT.commandNames.reportRenderFailure,
	{
		args: {
			revision: Schema.Number,
			positionIndex: Schema.Number,
			pattern: Schema.UndefinedOr(Schema.String),
			cause: Schema.Unknown,
		},
		success: Schema.Unknown,
		error: Schema.Never,
	},
) {
	static readonly layer = this.toLayer(
		Effect.gen(function* () {
			const registry = yield* AtomRegistry.AtomRegistry;
			return ({ revision, positionIndex, pattern, cause }) => {
				return Effect.sync(() => {
					const uiAdapterCtx = Option.getOrUndefined(
						registry.get(effectUiAdapterCtxAtom),
					);
					uiAdapterCtx?.host.reportRenderFailure({
						revision,
						positionIndex,
						pattern,
						cause,
					});
					return Component.noop;
				});
			};
		}),
	);
}

const PositionOutletMessage = UiSchema.TaggedEnum({
	SlotChanged: {},
	RenderFailed: {
		revision: Schema.Number,
		pattern: Schema.UndefinedOr(Schema.String),
		cause: Schema.Unknown,
	},
});

type PositionOutletMsg = typeof PositionOutletMessage.Type;

function renderErrorNode(input: {
	readonly h: Html.H<PositionOutletMsg>;
	readonly host: VormaUiAdapterHost;
	readonly revision: number;
	readonly positionIndex: number;
	readonly pattern: string | undefined;
	readonly error: PageError;
	readonly component: EffectUiRuntimeComponent;
	readonly fallbacks: ReadonlyArray<EffectUiRuntimeComponent>;
}): View.Child<
	PositionOutletMsg,
	Component.Requirements<EffectUiRuntimeComponent>
> {
	const { component } = input;
	if (!Component.isComponent(component)) {
		throw new TypeError("Expected a mounted Effect UI error component.");
	}
	const [next, ...remaining] = input.fallbacks;
	const errorKey = `${EFFECT_UI_CONTRACT.keys.positionErrorPrefix}${input.positionIndex}:${input.revision}:${input.fallbacks.length}`;
	if (next === undefined) {
		return component(input.h, {
			key: errorKey,
			props: { error: input.error },
		});
	}
	return component(input.h, {
		key: errorKey,
		props: { error: input.error },
		onFailure: (failure) => {
			return PositionOutletMessage.RenderFailed({
				revision: input.revision,
				pattern: input.pattern,
				cause: Cause.squash(failure.cause),
			});
		},
		fallback: (failure) => {
			return renderErrorNode({
				...input,
				component: next,
				fallbacks: remaining,
				error: readCachedRenderError({
					host: input.host,
					positionIndex: input.positionIndex,
					pattern: input.pattern,
					cause: Cause.squash(failure.cause),
				}),
			});
		},
	});
}

/**
 * Per-position route outlet reading only its own `VormaPositionSlot` family
 * entry. When a navigation changes only a descendant route, unchanged ancestor
 * `VormaPositionOutlet` instances and their mounted view components do not
 * re-render.
 */
const VormaPositionOutlet = Html.component({
	name: EFFECT_UI_CONTRACT.componentNames.positionOutlet,
	props: Schema.Struct({
		positionIndex: Schema.Number,
	}),
	model: PositionRecovery,
	message: PositionOutletMessage,
	reads: {
		uiAdapterCtx: VormaUiAdapterCtxShared,
		slot: {
			provider: VormaPositionSlot,
			select: (model, props) => {
				return {
					positionIndex: props.positionIndex,
					trackRevision: model.kind !== "healthy",
				};
			},
			onChange: () => PositionOutletMessage.SlotChanged(),
		},
	},
}).make({
	init: (): PositionRecoveryState => {
		return { kind: "healthy", epoch: 0 };
	},
	update: ($, message) => {
		const uiAdapterCtx = Option.getOrUndefined($.reads.uiAdapterCtx);
		const liveRevision = uiAdapterCtx?.host.getFrame()?.revision;
		return PositionOutletMessage.match(message, {
			SlotChanged: (): PositionRecoveryState => {
				if (
					$.model.kind !== "healthy" &&
					liveRevision !== $.model.failedAtRevision
				) {
					return { kind: "healthy", epoch: $.model.epoch + 1 };
				}
				return $.model;
			},
			RenderFailed: ({ revision, pattern, cause }) => {
				if (uiAdapterCtx === undefined) {
					return $.model;
				}
				if (liveRevision !== revision) {
					return {
						kind: "healthy",
						epoch: $.model.epoch + 1,
					} satisfies PositionRecoveryState;
				}
				const nextModel: PositionRecoveryState =
					$.model.kind !== "healthy" &&
					$.model.failedAtRevision === revision
						? $.model
						: {
								kind: "failed",
								epoch: $.model.epoch,
								failedAtRevision: revision,
							};
				return $.set(nextModel).run(
					ReportRenderFailureCommand.make({
						revision,
						positionIndex: $.props.positionIndex,
						pattern,
						cause,
					}).pipe(Command.map(() => Component.noop)),
				);
			},
		});
	},
	view: (
		h,
		model,
	): View.Content<
		PositionOutletMsg,
		Component.Requirements<EffectUiRuntimeComponent>
	> => {
		const uiAdapterCtx = Option.getOrUndefined(h.reads.uiAdapterCtx);
		const slot = h.reads.slot();
		if (uiAdapterCtx === undefined) {
			return h.text("");
		}
		const { host } = uiAdapterCtx;
		const positionIndex = h.props.positionIndex;
		const liveRevision = host.getFrame()?.revision ?? 0;
		const frame = slot.failedFrame;
		if (frame?.error !== undefined) {
			return renderErrorNode({
				h,
				host,
				revision: frame.revision,
				positionIndex,
				pattern: frame.error.pattern,
				error: frame.error.error,
				...selectErrorComponents({
					frame,
					positionIndex,
					defaultErrorComponent: uiAdapterCtx.defaultErrorComponent,
				}),
			});
		}

		const entry = slot.entry;
		if (entry === undefined) {
			return h.text("");
		}
		const nextOutlet = VormaPositionOutlet(h, {
			key: `${EFFECT_UI_CONTRACT.keys.positionOutletPrefix}${positionIndex + 1}`,
			props: { positionIndex: positionIndex + 1 },
		});
		if (entry.view === undefined || entry.view.component === undefined) {
			return nextOutlet;
		}

		const viewProps = projectViewProps(entry);
		if (!Component.isComponent(entry.view.component)) {
			throw new TypeError(
				"Expected a mounted Effect UI route component.",
			);
		}
		const viewComponent: EffectUiRuntimeComponent = layoutForProps(
			entry.view.component,
			viewProps,
		);
		const viewKey = `${EFFECT_UI_CONTRACT.keys.positionViewPrefix}${positionIndex}:${entry.pattern}:${model.epoch}`;
		const options = {
			key: viewKey,
			props: viewProps,
			onFailure: (failure) => {
				return PositionOutletMessage.RenderFailed({
					revision: host.getFrame()?.revision ?? liveRevision,
					pattern: entry.pattern,
					cause: Cause.squash(failure.cause),
				});
			},
			// The error frame owns the fallback. Mounting a second instance
			// under the failed view would immediately tear it down again.
			fallback: () => h.text(""),
		} satisfies View.Child.Options<
			MountedViewProps,
			never,
			PositionOutletMsg
		> & {
			readonly fallback: () => View.Text;
		};
		return checkHasOutletSlot(viewComponent)
			? viewComponent(h, {
					...options,
					slots: {
						[EFFECT_UI_CONTRACT.slotNames.outlet]: nextOutlet,
					},
				})
			: viewComponent(h, options);
	},
});

const VormaFrameOutlet = Html.component({
	name: EFFECT_UI_CONTRACT.componentNames.frameOutlet,
	props: Schema.Struct({}),
	model: Schema.Struct({}),
	message: Schema.Never,
	reads: {
		revision: VormaCommittedFrameRevision,
	},
}).make({
	init: () => {
		return {};
	},
	update: ($) => $.model,
	view: (h) => {
		// Subscribe even when the layout suppresses its outlet. Every frame
		// needs an acknowledgment, including a frame with no changed children.
		if (h.reads.revision === undefined) {
			return h.text("");
		}
		return VormaPositionOutlet(h, {
			key: `${EFFECT_UI_CONTRACT.keys.positionOutletPrefix}0`,
			props: { positionIndex: 0 },
		});
	},
});

function createEffectUiMountRoot(input: {
	readonly defaultErrorComponent: EffectUiRuntimeComponent;
	readonly defaultLinkProps: DefaultLinkProps | undefined;
	readonly key: string | undefined;
}): (args: {
	readonly target: HTMLElement;
	readonly host: VormaUiAdapterHost;
	readonly scope: Scope.Scope;
}) => undefined {
	return ({ target, host, scope: mountScope }) => {
		const initialFrame = host.getFrame();
		if (initialFrame === undefined) {
			throw new Error(
				"A Vorma Effect UI root requires a committed page frame before mount.",
			);
		}
		const uiAdapterCtx: EffectUiAdapterCtx = {
			host,
			defaultErrorComponent: input.defaultErrorComponent,
			defaultLinkProps: input.defaultLinkProps,
		};
		host.registry.set(effectUiAdapterCtxAtom, Option.some(uiAdapterCtx));

		Effect.runSync(
			Scope.addFinalizer(
				mountScope,
				Effect.sync(() => {
					host.registry.set(effectUiAdapterCtxAtom, Option.none());
				}),
			),
		);

		// `host.getServices()` already includes `VormaClient` and `AtomRegistry`.
		const baseServices = Context.add(
			host.getServices(),
			Scope.Scope,
			mountScope,
		);
		const commandServices = Effect.runSyncWith(baseServices)(
			Layer.buildWithScope(
				Layer.mergeAll(
					VormaCommandsLayer,
					ReportRenderFailureCommand.layer,
				),
				mountScope,
			),
		);
		const fullServices = Context.merge(baseServices, commandServices);
		// Capture the revision before rendering. A mount may publish another
		// frame during commit, before this flush's after callback runs.
		let revision: number | undefined;
		const root = Component.provide(
			VormaFrameOutlet,
			Layer.effectDiscard(
				Renderer.onFlush({
					before: () => {
						revision = host.getFrame()?.revision;
					},
					after: () => {
						const committed = revision;
						revision = undefined;
						if (committed !== undefined) {
							host.confirmFrameCommit(committed);
						}
					},
				}),
			),
		);
		Effect.runSyncWith(fullServices)(
			BrowserHost.mountEffect(root, {}, target, {
				head: false,
				...(input.key === undefined ? {} : { key: input.key }),
			}),
		);
	};
}

/**
 * Creates an inert Vorma Effect UI client definition (`{ layer, boot }`).
 * The route renders directly into the mount target.
 *
 * Under Vorma's strict content security policy, use CSS classes or
 * `.onMount(cssomStyle(...))`. Effect UI's `.style(...)` writes an inline attribute
 * that the browser blocks under that policy.
 */
export function createVormaClient<Services = never, ServicesError = never>(
	options: VormaClientOptions<RuntimeApp, Services, ServicesError> & {
		readonly clientContract: ClientContract;
	},
): VormaClientDefinition<RuntimeApp, Services, ServicesError> {
	const {
		defaultErrorComponent,
		defaultLinkProps,
		key,
		rootElement,
		host: providedHost,
		mountTarget,
		...coreOptions
	} = options;
	checkDefaultLinkAttrs(defaultLinkProps);
	const navigationHost =
		providedHost ??
		createBrowserHost({
			...(rootElement === undefined ? {} : { rootElement }),
			...(coreOptions.loadModuleFn === undefined
				? {}
				: { loadModuleFn: coreOptions.loadModuleFn }),
		});
	const resolvedMountTarget = mountTarget ?? rootElement;
	return createClientDefinitionWithUiAdapter({
		clientContract: options.clientContract,
		options: {
			...coreOptions,
			host: navigationHost,
			...(resolvedMountTarget === undefined
				? {}
				: { mountTarget: resolvedMountTarget }),
		},
		uiAdapter: {
			renderStartupFailure: createStartupRenderer(options),
			mountRoot: createEffectUiMountRoot({
				defaultErrorComponent: errorComponent(defaultErrorComponent),
				defaultLinkProps,
				key,
			}),
			awaitCommit: ({ frame, host }) =>
				host.awaitFrameCommit(frame.revision),
		},
	});
}
