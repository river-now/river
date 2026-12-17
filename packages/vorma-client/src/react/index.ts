/**
 * `@vorma/client/react` provides the React UI adapter: mounting the root outlet,
 * rendering views, error components, and links, exposing reactive client state
 * for React through `@effect/atom-react`, and binding React component types.
 * Import the application API from `vorma.gen.app.ts`.
 * Applications must declare `effect` 4.2.1 or later, `@effect/atom-react` 4.2 or
 * later, `react` 19 or later, and the matching React types.
 */
export { useTheme } from "./runtime-api.ts";
export type {
	ChildErrorProps,
	DefaultErrorProps,
	ErrorViewProps,
	DefaultLinkProps,
	LinkProps,
	UseUrlSyncOptions,
	VormaClientOptions,
	ViewProps,
	ViewOptions,
	ViewDef,
	NotFoundViewProps,
	NotFoundViewOptions,
	NotFoundViewDef,
} from "./runtime-api.ts";
