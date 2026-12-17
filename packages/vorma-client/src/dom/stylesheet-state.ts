/** What gives a loading stylesheet's request its priority. */
export type StylesheetRequestPriority =
	/** A style preload for the same URL, inserted before the stylesheet link. */
	| { readonly kind: "style-preload"; readonly preloadLink: HTMLLinkElement }
	/** A low-priority stylesheet link for an asset preload or a background pack. */
	| { readonly kind: "background" };

export type PreparationState =
	| {
			readonly kind: "loading";
			readonly priority: StylesheetRequestPriority;
			/** Removes the stylesheet link's `load` and `error` listeners. */
			readonly removeListenersFn: () => void;
	  }
	/** The stylesheet loaded, and it does not apply. */
	| { readonly kind: "loaded" }
	/** The stylesheet failed to load, and its link left the document. */
	| { readonly kind: "failed" }
	| {
			readonly kind: "applied";
			/** Only the load belongs to this owner. The requested URL stays on the DOM link. */
			readonly replacement?:
				| {
						readonly kind: "loading";
						readonly target: string;
						readonly cancelFn: () => void;
				  }
				| {
						readonly kind: "lazy";
						readonly ready: Promise<HTMLLinkElement | undefined>;
				  }
				| { readonly kind: "failed" };
	  }
	/** The last hold was released before a commit applied the stylesheet. */
	| { readonly kind: "removed" };

export type StylesheetEvent =
	| "load"
	| "error"
	| "release"
	| "apply"
	| "deactivate";

export function transitionStylesheet(
	state: PreparationState,
	event: StylesheetEvent,
): PreparationState {
	switch (event) {
		case "load":
			return state.kind === "loading" ? { kind: "loaded" } : state;
		case "error":
			return state.kind === "loading" ? { kind: "failed" } : state;
		case "release":
			return state.kind === "loading" || state.kind === "loaded"
				? { kind: "removed" }
				: state;
		case "deactivate":
			return state.kind === "applied" ? { kind: "loaded" } : state;
		case "apply":
			return state.kind === "loaded" ? { kind: "applied" } : state;
	}
}
