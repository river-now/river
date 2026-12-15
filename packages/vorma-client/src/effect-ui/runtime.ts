import * as Cause from "effect/Cause";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as AtomRegistry from "effect/reactivity/AtomRegistry";
import * as Schema from "effect/Schema";
import * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import * as Command from "effect/ui/Command";
import * as Component from "effect/ui/Component";
import * as BrowserHost from "effect/ui/html/BrowserHost";
import * as Html from "effect/ui/html/Html";
import * as Mount from "effect/ui/Mount";
import * as UiSchema from "effect/ui/UiSchema";
import type * as View from "effect/ui/View";
import { createBrowserHost } from "../browser/index.ts";
import { createStartupRenderer } from "../browser/startup.ts";
import type { StartupFallbackOptions } from "../browser/startup.ts";
import type { AppContract, RuntimeApp } from "../engine/generated-types.ts";
import type { VormaClient } from "../engine/public-client.ts";
import {
	createClientDefinitionWithUiAdapter,
	selectErrorComponents,
	toBrowserPageError,
} from "../ui-adapter/index.ts";
import type {
	SharedClientOptions,
	PageError,
	RetainResourceFn,
	RouteEntry,
	VormaUiAdapterHost,
	VormaClientDefinition,
} from "../ui-adapter/index.ts";
import { VormaCommandsLayer } from "./commands.ts";
import type { VormaCommandServices } from "./commands.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";
import { errorComponent } from "./read-only.ts";
import { opaqueSchema } from "./schemas.ts";
import type {
	DefaultErrorProps,
	DefaultLinkProps,
	EffectUiErrorComponent,
	EffectUiRuntimeComponent,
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
		/** Props that every `Link` starts from; props or attributes on an individual `Link` take precedence. */
		readonly defaultLinkProps?: DefaultLinkProps;
		/** Optional root key forwarded to `BrowserHost.mountEffect` for repeated mounts in one document. */
		readonly key?: string;
	};

type RuntimeViewProps = {
	readonly pattern: string;
	readonly params: Readonly<Record<string, string>>;
	readonly splatValues: ReadonlyArray<string>;
	readonly input: unknown;
	readonly serverOutput: unknown;
	readonly clientOutput: unknown;
	readonly scope: Scope.Scope;
	readonly retainResource: RetainResourceFn<RuntimeApp>;
};

type PositionRecoveryState =
	| { readonly kind: "healthy"; readonly epoch: number }
	| {
			readonly kind: "failed";
			readonly epoch: number;
			readonly failedAtRevision: number;
	  };

type RenderErrorCacheEntry = {
	readonly cause: unknown;
	readonly pattern: string | undefined;
	readonly error: PageError;
};

const viewPropsByEntry = new WeakMap<RouteEntry, RuntimeViewProps>();
const renderErrorCacheByHost = new WeakMap<
	VormaUiAdapterHost,
	Map<number, RenderErrorCacheEntry>
>();

function projectViewProps(entry: RouteEntry): RuntimeViewProps {
	const cached = viewPropsByEntry.get(entry);
	if (cached !== undefined) {
		return cached;
	}
	const projected: RuntimeViewProps = {
		pattern: entry.pattern,
		params: entry.params,
		splatValues: entry.splatValues,
		input: entry.input,
		serverOutput: entry.serverOutput,
		clientOutput: entry.clientOutput,
		scope: entry.scope,
		retainResource: entry.retainResource,
	};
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

function checkHasOutletSlot(component: EffectUiRuntimeComponent): boolean {
	return component.definition.slots.includes(
		EFFECT_UI_CONTRACT.slotNames.outlet,
	);
}

const CommitRevisionMount = Mount.make(
	EFFECT_UI_CONTRACT.mountNames.commitRevision,
	{
		args: {
			revision: Schema.Number,
		},
		paint: () => undefined,
	},
	(node: HTMLElement, _initial, changes) => {
		return Effect.gen(function* () {
			// Apply `display: contents` through CSSOM rather than an inline `style`
			// attribute so `#vorma-root` flex and grid layouts pass straight through
			// the outlet wrapper under strict production `style-src` CSP.
			if (
				node.style.getPropertyValue(
					EFFECT_UI_CONTRACT.css.displayProperty,
				) === ""
			) {
				node.style.setProperty(
					EFFECT_UI_CONTRACT.css.displayProperty,
					EFFECT_UI_CONTRACT.css.displayContentsValue,
				);
				yield* Scope.addFinalizer(
					yield* Scope.Scope,
					Effect.sync(() => {
						if (
							node.style.getPropertyValue(
								EFFECT_UI_CONTRACT.css.displayProperty,
							) === EFFECT_UI_CONTRACT.css.displayContentsValue
						) {
							node.style.removeProperty(
								EFFECT_UI_CONTRACT.css.displayProperty,
							);
						}
					}),
				);
			}
			const registry = yield* AtomRegistry.AtomRegistry;
			yield* Stream.runForEach(changes, ({ revision }) => {
				return Effect.sync(() => {
					const uiAdapterCtx = Option.getOrUndefined(
						registry.get(effectUiAdapterCtxAtom),
					);
					uiAdapterCtx?.host.confirmFrameCommit(revision);
				});
			});
			return Component.noop;
		});
	},
);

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

type RuntimeComponentCall = (
	h: View.HelperBase<PositionOutletMsg, unknown>,
	options: {
		readonly key: string;
		readonly props: unknown;
		readonly slots?: Readonly<
			Record<string, View.Input<PositionOutletMsg, any>>
		>;
		readonly onFailure?: (failure: {
			readonly cause: Cause.Cause<unknown>;
		}) => PositionOutletMsg | undefined;
		readonly fallback?: (failure: {
			readonly cause: Cause.Cause<unknown>;
		}) => View.Content<PositionOutletMsg>;
	},
) => View.Child<PositionOutletMsg>;

function renderErrorNode(input: {
	readonly h: Html.H<PositionOutletMsg>;
	readonly host: VormaUiAdapterHost;
	readonly revision: number;
	readonly positionIndex: number;
	readonly pattern: string | undefined;
	readonly error: PageError;
	readonly component: EffectUiRuntimeComponent;
	readonly fallbacks: ReadonlyArray<EffectUiRuntimeComponent>;
}): View.Child<PositionOutletMsg> {
	const errorCall = input.component as unknown as RuntimeComponentCall;
	const [next, ...remaining] = input.fallbacks;
	const errorKey = `${EFFECT_UI_CONTRACT.keys.positionErrorPrefix}${input.positionIndex}:${input.revision}:${input.fallbacks.length}`;
	if (next === undefined) {
		return errorCall(input.h, {
			key: errorKey,
			props: { error: input.error },
		});
	}
	return errorCall(input.h, {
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
	model: opaqueSchema<PositionRecoveryState>(),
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
	view: (h, model): View.Content<PositionOutletMsg> => {
		const uiAdapterCtx = Option.getOrUndefined(h.reads.uiAdapterCtx);
		const slot = h.reads.slot;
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
		const nextOutlet = (
			VormaPositionOutlet as unknown as RuntimeComponentCall
		)(h, {
			key: `${EFFECT_UI_CONTRACT.keys.positionOutletPrefix}${positionIndex + 1}`,
			props: { positionIndex: positionIndex + 1 },
		});
		if (entry.view === undefined || entry.view.component === undefined) {
			return nextOutlet;
		}

		const viewComponent = entry.view.component as EffectUiRuntimeComponent;
		const viewCall = viewComponent as unknown as RuntimeComponentCall;
		const viewKey = `${EFFECT_UI_CONTRACT.keys.positionViewPrefix}${positionIndex}:${entry.pattern}:${model.epoch}`;
		const viewProps = projectViewProps(entry);
		const slots = checkHasOutletSlot(viewComponent)
			? { [EFFECT_UI_CONTRACT.slotNames.outlet]: nextOutlet }
			: undefined;

		return viewCall(h, {
			key: viewKey,
			props: viewProps,
			...(slots === undefined ? {} : { slots }),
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
		});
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
		const revision = h.reads.revision;
		if (revision === undefined) {
			return h.div.attr(EFFECT_UI_CONTRACT.attrs.outlet, "");
		}
		return h.div
			.attr(EFFECT_UI_CONTRACT.attrs.outlet, "")
			.onMount(CommitRevisionMount({ revision }))
			.children(
				VormaPositionOutlet(h, {
					key: `${EFFECT_UI_CONTRACT.keys.positionOutletPrefix}0`,
					props: { positionIndex: 0 },
				}),
			);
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
		Effect.runSyncWith(fullServices)(
			BrowserHost.mountEffect(VormaFrameOutlet, {}, target, {
				head: false,
				...(input.key === undefined ? {} : { key: input.key }),
			}),
		);
	};
}

/**
 * Creates an inert Vorma Effect UI client definition (`{ layer, boot }`).
 * The outlet wraps the root view in a `display: contents` element. Direct-child
 * selectors on the mount target therefore select the wrapper.
 *
 * Under Vorma's strict content security policy, use CSS classes or set CSSOM
 * properties in a mount. Effect UI's `.style(...)` writes an inline attribute
 * that the browser blocks under that policy.
 */
export function createVormaClient<Services = never, ServicesError = never>(
	options: VormaClientOptions<RuntimeApp, Services, ServicesError>,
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
				defaultErrorComponent: errorComponent(
					defaultErrorComponent,
				) as unknown as EffectUiRuntimeComponent,
				defaultLinkProps,
				key,
			}),
			awaitCommit: ({ frame, host }) =>
				host.awaitFrameCommit(frame.revision),
		},
	});
}
