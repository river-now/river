import type { RuntimeApp } from "../engine/generated-types.ts";
import type { SharedClientOptions } from "../engine/types.ts";
import { captureClientOptions } from "../engine/ui-adapter-api.ts";
import { createBrowserHost } from "./index.ts";

/** Both browser adapters use the same host, mount target, and module loader defaults. */
export function resolveBrowserClientOptions<Services, ServicesError>(
	options: SharedClientOptions<
		RuntimeApp,
		Services,
		ServicesError,
		HTMLElement
	> & {
		readonly rootElement?: HTMLElement;
	},
) {
	const { host, rootElement } = options;
	const captured = captureClientOptions(options);
	const { loadModuleFn } = captured;
	const mountTarget = captured.mountTarget ?? rootElement;
	return {
		...captured,
		host:
			host ??
			createBrowserHost({
				...(rootElement === undefined ? {} : { rootElement }),
				...(loadModuleFn === undefined ? {} : { loadModuleFn }),
			}),
		...(mountTarget === undefined ? {} : { mountTarget }),
	};
}
