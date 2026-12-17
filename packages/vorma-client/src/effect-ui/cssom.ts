import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import * as Component from "effect/ui/Component";
import type * as Html from "effect/ui/html/Html";
import * as Mount from "effect/ui/Mount";
import { DOCUMENT_PROTOCOL } from "../protocol/contract.ts";
import { EFFECT_UI_CONTRACT } from "./contract.ts";

export const CssomDeclarations = Schema.Record(
	Schema.String,
	Schema.Union([
		Schema.String,
		Schema.Literal(false),
		Schema.Null,
		Schema.Undefined,
	]),
);

function cssName(name: string): string {
	if (name.startsWith("--")) {
		return name;
	}
	const lower = name.toLowerCase();
	// Native CSS names are case-insensitive, even single words like CoLoR.
	// Only convert JavaScript spellings such as marginTop to kebab case.
	if (
		name === lower ||
		name.includes("-") ||
		globalThis.CSS?.supports?.(lower, EFFECT_UI_CONTRACT.css.initial)
	) {
		return lower;
	}
	return name
		.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)
		.replace(/^(webkit|moz|ms)-/, "-$1-");
}

type Target = HTMLElement | SVGElement;
type Declarations = typeof CssomDeclarations.Type;

type StyleLayers = {
	readonly defaultStyle?: Declarations | undefined;
	readonly style: Declarations | undefined;
};

// Resolve names only at the DOM mount. Replacing a key with object spread
// would keep its old position, before a later shorthand in the defaults.
function resolveDeclarations({ defaultStyle, style }: StyleLayers) {
	const merged = new Map<string, Exclude<Html.StyleValue, undefined>>();
	for (const layer of [defaultStyle, style]) {
		if (layer === undefined) {
			continue;
		}
		for (const [name, value] of Object.entries(layer)) {
			if (value === undefined) {
				continue;
			}
			const key = cssName(name);
			merged.delete(key);
			merged.set(key, value);
		}
	}
	return merged;
}

function readDeclaration(style: CSSStyleDeclaration, name: string) {
	return {
		name,
		value: style.getPropertyValue(name),
		priority: style.getPropertyPriority(name),
	};
}

function matchesDeclaration(
	style: CSSStyleDeclaration,
	entry: ReturnType<typeof readDeclaration>,
) {
	return (
		style.getPropertyValue(entry.name) === entry.value &&
		style.getPropertyPriority(entry.name) === entry.priority
	);
}

function makePropertyExpander(node: Target) {
	const probe = node.ownerDocument.createElement(
		DOCUMENT_PROTOCOL.elements.div,
	).style;
	return (name: string) => {
		probe.setProperty(name, EFFECT_UI_CONTRACT.css.initial);
		const names = Array.from(probe);
		probe.removeProperty(name);
		return names;
	};
}

function noStylesToRelease() {}

// CSSOM enumerates the expanded longhands, even when a shorthand has no
// serialized value. Record ownership only at the boundaries of a whole paint.
export function paintCssom(node: Target, layers: StyleLayers) {
	const entries = resolveDeclarations(layers);
	if (entries.size === 0) {
		return noStylesToRelease;
	}
	const { style } = node;
	// A shorthand containing var() can have longhands that serialize as "".
	// They cannot be restored individually. Ask the browser which properties
	// a write would touch before allowing it to replace such a declaration.
	const existing = new Map<string, ReturnType<typeof readDeclaration>>();
	let expand: ReturnType<typeof makePropertyExpander> | undefined;
	for (const name of style) {
		const entry = readDeclaration(style, name);
		existing.set(name, entry);
		if (entry.value === "") {
			expand ??= makePropertyExpander(node);
		}
	}
	for (const [name, raw] of entries) {
		if (existing.has(name)) {
			continue;
		}
		if (expand?.(name).some((key) => existing.get(key)?.value === "")) {
			continue;
		}
		if (!raw) {
			style.removeProperty(name);
			continue;
		}
		const important = /\s*!important\s*$/i.exec(raw);
		if (important === null) {
			style.setProperty(name, raw);
		} else {
			style.setProperty(
				name,
				raw.slice(0, important.index),
				EFFECT_UI_CONTRACT.css.importantPriority,
			);
		}
	}
	for (const entry of existing.values()) {
		if (!matchesDeclaration(style, entry)) {
			style.setProperty(entry.name, entry.value, entry.priority);
		}
	}
	const applied = new Map<string, ReturnType<typeof readDeclaration>>();
	// Replacing one var() shorthand with another changes its serialized
	// source, but each longhand still reads as "". Check the original names
	// before removing any longhand, which itself changes the shorthand.
	let sources: ReadonlyArray<ReturnType<typeof readDeclaration>> | undefined;
	for (const name of style) {
		if (existing.has(name)) {
			continue;
		}
		const entry = readDeclaration(style, name);
		applied.set(name, entry);
		if (entry.value === "") {
			sources ??= Array.from(entries.keys(), (property) =>
				readDeclaration(style, property),
			);
		}
	}
	return () => {
		if (sources !== undefined) {
			for (const source of sources) {
				const current = style.getPropertyValue(source.name);
				if (current !== "" && current !== source.value) {
					expand ??= makePropertyExpander(node);
					for (const name of expand(source.name)) {
						if (applied.get(name)?.value === "") {
							applied.delete(name);
						}
					}
				}
			}
		}
		for (const entry of applied.values()) {
			if (matchesDeclaration(style, entry)) {
				style.removeProperty(entry.name);
			}
		}
	};
}

export function ownCssom(node: Target) {
	return Effect.gen(function* () {
		let release: (() => void) | undefined;
		yield* Effect.addFinalizer(() => {
			return Effect.sync(() => {
				release?.();
			});
		});
		return (layers: StyleLayers) => {
			release?.();
			release = paintCssom(node, layers);
		};
	});
}

const CssomStyleMount = Mount.make(
	EFFECT_UI_CONTRACT.mountNames.cssomStyle,
	{
		args: { style: CssomDeclarations },
		beforeCommit: true,
		paint: (node: Target, args) => {
			paintCssom(node, args);
		},
	},
	(node: Target, _initial, changes) => {
		return Effect.scoped(
			Effect.gen(function* () {
				const update = yield* ownCssom(node);
				yield* Stream.runForEach(changes, (args) => {
					return Effect.sync(() => {
						update(args);
					});
				});
				return Component.noop;
			}),
		);
	},
);

/**
 * Apply dynamic styles under strict style-src with
 * `h.div.onMount(cssomStyle({ color: model.color }))`. The mount sets CSSOM
 * properties, respects existing declarations, and releases its own on update
 * and unmount. Effect UI's `.style()` writes a blocked inline attribute.
 * Use the `style` prop on a Vorma Link, which already owns its anchor mount.
 */
export function cssomStyle(style: Html.Style) {
	return CssomStyleMount({ style });
}
