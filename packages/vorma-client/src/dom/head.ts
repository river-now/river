import * as Result from "effect/Result";
import { getErrorMsg } from "primitives-ts/error-msgs";
import { THEME_ENABLED } from "../engine/theme.ts";
import {
	DOCUMENT_PROTOCOL,
	HEAD_MARKER_SELECTOR,
	THEME_META_SELECTOR,
} from "../protocol/contract.ts";
import type { HeadElement, HeadItem, HeadRawHtml } from "../protocol/wire.ts";
import { checkHexKey32 } from "../protocol/wire.ts";
import { applyThemeMeta } from "./theme-meta.ts";

/*
Reconciles the managed head items region. The server bounds the managed head
items with `<meta name="vorma-head" content="items">` and the framework assets
with `<meta name="vorma-head" content="assets">`: the managed region is the
nodes between those two markers. The region belongs to Vorma: reconciliation
removes every node in the region that the destination's head does not contain,
including a node that other code inserted there. The client never removes a
marker and never writes the `assets` region.

An element item keeps its DOM node while the destination has an element with
the same tag, attributes, and inner HTML (its fingerprint); among the
destination's elements, a later element with a fingerprint replaces an earlier
one and takes the later position.

A raw HTML item has a key of 32 lowercase hexadecimal characters, which the
server computes and the client never computes. In a document, the item is the
comment `<!--vorma-raw:KEY-->`, the item's nodes, and the comment
`<!--/vorma-raw:KEY-->`: the server writes the comments into the document that
it renders, and the client writes them around the nodes of an item that it
inserts. The two comments and every node between them are one unit with that
key, including nodes that the item's own scripts insert there. Deduplication
does not apply to raw HTML items, and items with the same key are matched in
order. A unit with a key that the region and the destination both have keeps
its nodes, so its scripts do not run again; a raw HTML item that the
destination adds is parsed as a fragment and inserted, and its scripts run; a
unit that the destination does not have is removed with its comments.

The managed region ends in server order. Reconciliation creates every new node
before it changes the document, so an item that cannot be created changes
nothing.
*/

export type HeadReconciliationError = {
	readonly kind: "head-reconciliation-error";
	readonly msg: string;
};

const REGIONS = DOCUMENT_PROTOCOL.headMarkers.regions;

type Region = {
	readonly start: string;
	readonly end: string;
};

const ITEMS_REGION: Region = {
	start: REGIONS.items,
	end: REGIONS.assets,
};

function failHead(msg: string): Result.Result<never, HeadReconciliationError> {
	return Result.fail({ kind: "head-reconciliation-error", msg });
}

type Boundary = { readonly start: Element; readonly end: Element };

function findBoundary(region: Region): Boundary | null {
	let start: Element | undefined;
	let end: Element | undefined;
	for (const marker of document.head.querySelectorAll(HEAD_MARKER_SELECTOR)) {
		const content = marker.getAttribute(DOCUMENT_PROTOCOL.attrs.content);
		if (content === region.start && start === undefined) {
			start = marker;
		} else if (content === region.end && end === undefined) {
			end = marker;
		}
	}
	if (start === undefined || end === undefined) {
		return null;
	}
	return start.parentNode === end.parentNode &&
		(start.compareDocumentPosition(end) &
			Node.DOCUMENT_POSITION_FOLLOWING) !==
			0
		? { start, end }
		: null;
}

function readRegionNodes(boundary: Boundary): Array<Node> {
	const nodes: Array<Node> = [];
	for (
		let node = boundary.start.nextSibling;
		node !== null && node !== boundary.end;
		node = node.nextSibling
	) {
		nodes.push(node);
	}
	return nodes;
}

/** Pre-validated head reconciliation plan that has not yet mutated the DOM. */
export type HeadPlan = {
	readonly plan: RegionPlan | undefined;
};

/**
 * Validates managed head markers and creates all new head nodes in memory
 * without mutating the document.
 */
export function planHead(
	items: ReadonlyArray<HeadItem>,
): Result.Result<HeadPlan, HeadReconciliationError> {
	const boundary = findBoundary(ITEMS_REGION);
	if (boundary === null) {
		if (items.length === 0) {
			return Result.succeed({ plan: undefined });
		}
		return failHead(`Missing head marker ${ITEMS_REGION.start}`);
	}
	const planned = Result.try(() => planRegion({ items, boundary }));
	if (Result.isFailure(planned)) {
		return failHead(
			getErrorMsg(planned.failure) ??
				"The document head could not be updated.",
		);
	}
	return Result.succeed({ plan: planned.success });
}

/** Applies a previously planned head update to the document. */
export function applyHeadPlan(
	headPlan: HeadPlan,
): Result.Result<void, HeadReconciliationError> {
	const regionPlan = headPlan.plan;
	if (regionPlan === undefined) {
		return Result.succeed(undefined);
	}
	// A raw HTML script runs as it is inserted and can change the head.
	const applied = Result.try(() => applyRegionPlan(regionPlan));
	if (Result.isFailure(applied)) {
		return failHead(
			getErrorMsg(applied.failure) ??
				"The document head could not be updated.",
		);
	}
	return Result.succeed(undefined);
}

/**
 * Applies the head items to the managed head region. A missing marker, or an
 * element item that cannot be created, fails before the document changes.
 */
export function applyHead(
	items: ReadonlyArray<HeadItem>,
): Result.Result<void, HeadReconciliationError> {
	const planned = planHead(items);
	if (Result.isFailure(planned)) {
		return Result.fail(planned.failure);
	}
	return applyHeadPlan(planned.success);
}

/**
 * Reads the server-rendered head items in order from the managed head region.
 */
export function readDocumentHead(): Result.Result<
	ReadonlyArray<HeadItem>,
	HeadReconciliationError
> {
	const boundary = findBoundary(ITEMS_REGION);
	if (boundary === null) {
		return failHead(`Missing head marker ${ITEMS_REGION.start}`);
	}
	return Result.succeed(
		readRegionParts(boundary).flatMap((part): Array<HeadItem> => {
			return part.kind === "raw-html"
				? [readRawHtmlItem(part.unit)]
				: part.node.nodeType === Node.ELEMENT_NODE
					? [readHeadElement(part.node as Element)]
					: [];
		}),
	);
}

// CSSOM edits do not change a style element's text. Keep its source for
// reconciliation and reapply the rules if moving it creates another sheet.
const managedRules = new WeakMap<Element, ReadonlyArray<string>>();

function populateSheet(element: Node): void {
	if (!(element instanceof HTMLStyleElement)) {
		return;
	}
	const rules = managedRules.get(element);
	const sheet = element.sheet;
	if (rules === undefined || sheet === null || sheet.cssRules.length !== 0) {
		return;
	}
	for (const rule of rules) {
		// Ignore unsupported or malformed rules individually as the browser
		// does when it parses a stylesheet.
		const inserted = Result.try(() =>
			sheet.insertRule(rule, sheet.cssRules.length),
		);
		if (
			Result.isFailure(inserted) &&
			!(inserted.failure instanceof DOMException)
		) {
			throw inserted.failure;
		}
	}
}

/** The element of one element item. */
function createHeadElement(wire: HeadElement): Element {
	const element = document.createElement(wire.tag);
	if (wire.attrs !== undefined) {
		for (const [name, value] of Object.entries(wire.attrs)) {
			element.setAttribute(name, value);
		}
	}
	if (wire.cssRules !== undefined && element instanceof HTMLStyleElement) {
		managedRules.set(element, wire.cssRules);
	} else if (wire.html !== undefined) {
		element.innerHTML = wire.html;
	}
	return element;
}

function checkThemeMeta(node: Node): node is HTMLMetaElement {
	return (
		THEME_ENABLED &&
		node instanceof HTMLMetaElement &&
		node.matches(THEME_META_SELECTOR)
	);
}

function declaredAttributes(element: Element) {
	const attrs: Array<readonly [string, string]> = [];
	// The declared values identify the element across preference changes.
	const themed = checkThemeMeta(element);
	for (const attr of element.attributes) {
		if (themed && attr.name === "content") {
			continue;
		}
		attrs.push([attr.name, attr.value]);
	}
	return attrs;
}

function readHeadElement(element: Element): HeadElement {
	const cssRules = managedRules.get(element);
	const attrs = declaredAttributes(element);
	return {
		tag: element.localName,
		...(attrs.length === 0 ? {} : { attrs: Object.fromEntries(attrs) }),
		...(cssRules === undefined ? {} : { cssRules }),
		...(element.innerHTML === "" ? {} : { html: element.innerHTML }),
	};
}

function computeFingerprint(element: Element): string {
	const attrs = declaredAttributes(element);
	attrs.sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0));
	return JSON.stringify([
		element.tagName.toUpperCase(),
		attrs,
		managedRules.get(element)?.join("") ?? element.innerHTML,
	]);
}

const RAW_HTML_MARKERS = DOCUMENT_PROTOCOL.rawHtmlMarkers;

/** The nodes of one raw HTML item in a region: its opening comment, its own nodes, and its closing comment. */
type RawHtmlUnit = {
	readonly key: string;
	readonly nodes: ReadonlyArray<Node>;
};

/** A part of a region's content: a raw HTML unit, or any other node. */
type RegionPart =
	| { readonly kind: "raw-html"; readonly unit: RawHtmlUnit }
	| { readonly kind: "node"; readonly node: Node };

/** The key of a raw HTML marker comment with the prefix, or undefined for any other node. */
function readMarkerKey(input: {
	readonly node: Node;
	readonly prefix: string;
}): string | undefined {
	const { node, prefix } = input;
	if (node.nodeType !== Node.COMMENT_NODE) {
		return undefined;
	}
	const data = (node as Comment).data;
	if (!data.startsWith(prefix)) {
		return undefined;
	}
	const key = data.slice(prefix.length);
	return checkHexKey32(key) ? key : undefined;
}

/**
 * Splits a region's nodes into raw HTML units and other nodes, in document
 * order. A unit runs from an opening comment to the next closing comment with
 * the same key; an opening comment without one is an ordinary node.
 */
function readRegionParts(boundary: Boundary): Array<RegionPart> {
	const nodes = readRegionNodes(boundary);
	// Index the nearest matching end even for malformed or overlapping
	// markers. Repeatedly searching the region would rescan earlier units.
	const nextEnd = new Map<string, number>();
	const units = new Map<
		number,
		{ readonly key: string; readonly end: number }
	>();
	for (let index = nodes.length - 1; index >= 0; index--) {
		const node = nodes[index]!;
		const closing = readMarkerKey({ node, prefix: RAW_HTML_MARKERS.end });
		if (closing !== undefined) {
			nextEnd.set(closing, index);
			continue;
		}
		const key = readMarkerKey({ node, prefix: RAW_HTML_MARKERS.start });
		if (key !== undefined) {
			const end = nextEnd.get(key);
			if (end !== undefined) {
				units.set(index, { key, end });
			}
		}
	}
	const parts: Array<RegionPart> = [];
	for (let index = 0; index < nodes.length; index++) {
		const unit = units.get(index);
		if (unit === undefined) {
			parts.push({ kind: "node", node: nodes[index]! });
		} else {
			parts.push({
				kind: "raw-html",
				unit: {
					key: unit.key,
					nodes: nodes.slice(index, unit.end + 1),
				},
			});
			index = unit.end;
		}
	}
	return parts;
}

/** The raw HTML item of a unit in the document, with the markup of the nodes between its comments. */
function readRawHtmlItem(unit: RawHtmlUnit): HeadRawHtml {
	const template = document.createElement(
		DOCUMENT_PROTOCOL.elements.template,
	);
	for (let index = 1; index < unit.nodes.length - 1; index++) {
		template.content.appendChild(unit.nodes[index]!.cloneNode(true));
	}
	return { rawHtml: template.innerHTML, key: unit.key };
}

/**
 * Creates the unit of a raw HTML item that the region does not hold: the
 * item's nodes, parsed as a fragment, between its two comments. The scripts of
 * a fragment run when the client inserts the fragment's nodes into the
 * document.
 */
function createRawHtmlUnit(item: HeadRawHtml): RawHtmlUnit {
	const range = document.createRange();
	range.selectNodeContents(document.head);
	return {
		key: item.key,
		nodes: [
			document.createComment(`${RAW_HTML_MARKERS.start}${item.key}`),
			...range.createContextualFragment(item.rawHtml).childNodes,
			document.createComment(`${RAW_HTML_MARKERS.end}${item.key}`),
		],
	};
}

/** The nodes that a region holds after reconciliation, in order. */
type RegionPlan = {
	readonly boundary: Boundary;
	readonly nodes: ReadonlyArray<Node>;
};

/** Decides a region's nodes without changing the document. */
function planRegion(input: {
	readonly items: ReadonlyArray<HeadItem>;
	readonly boundary: Boundary;
}): RegionPlan {
	const unitsByKey = new Map<string, Array<RawHtmlUnit>>();
	const elementsByFingerprint = new Map<string, Element>();
	// Pop equal raw units in document order. A structured element can
	// occur only once in the destination, so keep its first match.
	for (const part of readRegionParts(input.boundary).reverse()) {
		if (part.kind === "raw-html") {
			const units = unitsByKey.get(part.unit.key);
			if (units === undefined) {
				unitsByKey.set(part.unit.key, [part.unit]);
			} else {
				units.push(part.unit);
			}
		} else if (part.node.nodeType === Node.ELEMENT_NODE) {
			const element = part.node as Element;
			elementsByFingerprint.set(computeFingerprint(element), element);
		}
	}
	const created = input.items.map((item) => {
		if ("rawHtml" in item) {
			return item;
		}
		const element = createHeadElement(item);
		return { element, fingerprint: computeFingerprint(element) };
	});
	const lastPositionByFingerprint = new Map<string, number>();
	for (const [position, item] of created.entries()) {
		if (!("rawHtml" in item)) {
			lastPositionByFingerprint.set(item.fingerprint, position);
		}
	}
	const nodes: Array<Node> = [];
	for (const [position, item] of created.entries()) {
		if ("rawHtml" in item) {
			const unit =
				unitsByKey.get(item.key)?.pop() ?? createRawHtmlUnit(item);
			for (const node of unit.nodes) {
				nodes.push(node);
			}
		} else if (
			lastPositionByFingerprint.get(item.fingerprint) === position
		) {
			nodes.push(
				elementsByFingerprint.get(item.fingerprint) ?? item.element,
			);
		}
	}
	return { boundary: input.boundary, nodes };
}

/** Changes a region to hold the plan's nodes in order, moving a node only when it is out of place. */
function applyRegionPlan(plan: RegionPlan): void {
	const { boundary } = plan;
	const parent = boundary.end.parentNode;
	if (parent === null) {
		throw new Error("Detached head marker");
	}
	const kept = new Set(plan.nodes);
	for (const node of readRegionNodes(boundary)) {
		if (!kept.has(node)) {
			parent.removeChild(node);
		}
	}
	let cursor: Node = boundary.start;
	for (const node of plan.nodes) {
		if (checkThemeMeta(node)) {
			applyThemeMeta(node);
		}
		if (cursor.nextSibling !== node) {
			parent.insertBefore(node, cursor.nextSibling);
			populateSheet(node);
		}
		cursor = node;
	}
}
