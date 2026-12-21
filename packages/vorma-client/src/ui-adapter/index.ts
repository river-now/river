/**
 * Public UI adapter interface (`@vorma/client/ui-adapter`).
 * React, Effect UI, native, and custom renderers use this contract to mount a
 * root target and confirm frame commits.
 * Applications and custom UI adapters that import this entry must declare `effect`
 * 4.2.1 or later.
 */

export {
	brandRendererNeutralView,
	checkNavigableHref,
	committedFrameAtom,
	createClientDefinitionWithUiAdapter,
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
	reportUnhandledNavError,
	resolveTargetHref,
	selectErrorComponents,
	toBrowserPageError,
	type UiAdapterDefinitionOptions,
	type UiAdapterFrame,
	type FrameCommitAck,
	type FrameError,
	type LinkAtomKey,
	type LinkAtomSnapshot,
	type LinkIntent,
	type LinkIntentSource,
	type MountRootTeardown,
	type UiAdapter,
	type RouteEntry,
	type VormaUiAdapterHost,
} from "../engine/ui-adapter-api.ts";
export {
	decideHistoryReturn,
	sameHistoryEntry,
	selectWrittenPosition,
	type HistoryPlacement,
} from "../engine/history.ts";
export {
	EMPTY_HOST_STYLESHEETS,
	type CancelTraversalResult,
	type HostBootstrapData,
	type HostDocumentLoad,
	type HostDocumentLoadResult,
	type HostDocumentPlan,
	type HostEventHandlers,
	type HostHistoryEntry,
	type HostHistoryFailure,
	type HostUnverifiedWrite,
	type HostHistoryPosition,
	type HostHistoryWrite,
	type HostResidentImmediatePack,
	type HostScrollPosition,
	type HostScrollTarget,
	type HostStylesheetSet,
	type HostUnsettledTraversal,
	type NavigationHost,
} from "../engine/host.ts";
export type { RetainResourceFn } from "../engine/resources.ts";
export { defineErrorView } from "../engine/views.ts";
export type {
	ChildErrorProps,
	DefaultErrorProps,
	BeforeLeaveCtx,
	BeforeLeaveFn,
	BeforePageCommitCtx,
	BeforePageCommitFn,
	ErrorViewProps,
	ClientLoaderCtx,
	ClientLoaderFn,
	NoClientLoader,
	NotFoundClientLoaderCtx,
	NotFoundClientLoaderFn,
	NotFoundViewDef,
	NotFoundViewOptions,
	NotFoundViewProps,
	RendererNeutralErrorViewDef,
	RendererNeutralViewDef,
	RendererNeutralViewOptions,
	RendererNeutralViewProps,
	ViewDef,
	ViewOptions,
	ViewProps,
} from "../engine/views.ts";
export type {
	ClientState,
	SharedClientOptions,
	LayerDataState,
	NavOptions,
	NavResult,
	PageError,
	PrefetchResult,
	SyncUrlOptions,
	TransitionMode,
	VormaClientDefinition,
	VormaClientService,
} from "../engine/types.ts";

export type { ActiveTheme, ThemeStorageError } from "../engine/theme.ts";

export type { ClientContract } from "../protocol/wire.ts";
