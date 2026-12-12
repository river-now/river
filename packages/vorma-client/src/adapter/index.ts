/**
 * Public renderer adapter interface (`@vorma/client/adapter`).
 * React, Effect UI, native, and custom renderers use this contract to mount a
 * root target and confirm frame commits.
 * Applications and custom adapters that import this entry must declare `effect`
 * 4.2 or later.
 */

export {
	brandRendererNeutralView,
	checkNavigableHref,
	committedFrameAtom,
	createClientDefinitionWithAdapter,
	linkSnapshotAtomFamily,
	makeLinkAtomKey,
	reportUnhandledNavError,
	resolveTargetHref,
	selectErrorComponents,
	toBrowserPageError,
	type AdapterDefinitionOptions,
	type Frame,
	type FrameCommitAck,
	type FrameError,
	type LinkAtomKey,
	type LinkAtomSnapshot,
	type LinkIntent,
	type MountRootTeardown,
	type RendererAdapter,
	type RouteEntry,
	type VormaAdapterHost,
} from "../engine/adapter-api.ts";
export {
	EMPTY_HOST_STYLESHEETS,
	type CancelTraversalResult,
	type HostBootstrapData,
	type HostDocumentLoad,
	type HostDocumentPlan,
	type HostEventHandlers,
	type HostHistoryEntry,
	type HostHistoryPosition,
	type HostHistoryWrite,
	type HostPointerModality,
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
	BeforeLeaveCtx,
	BeforeLeaveFn,
	BeforePageCommitCtx,
	BeforePageCommitFn,
	ErrorViewProps,
	ClientLoaderCtx,
	ClientLoaderFn,
	NotFoundClientLoaderCtx,
	NotFoundClientLoaderFn,
	NotFoundViewDef,
	NotFoundViewOptions,
	NotFoundViewProps,
	RendererNeutralViewDef,
	RendererNeutralViewProps,
	ViewDef,
	ViewOptions,
	ViewProps,
} from "../engine/views.ts";
export type {
	ClientState,
	CoreOptions,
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
