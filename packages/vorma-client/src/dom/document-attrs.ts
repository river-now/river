import * as Result from "effect/Result";
import { DOCUMENT_PROTOCOL } from "../protocol/contract.ts";
import type { DocumentAttrs } from "../protocol/wire.ts";

/*
Vorma manages the attributes of `html`, `head`, and `body` that the server
resolves for the current page. A commit sets the destination's attributes and
removes those that the previous page set and the destination does not, so
attributes that other code sets stay untouched.

Vorma manages `class` by class name for the same reason: code such as a theme
script commonly adds class names to `html`. A commit adds the destination's
class names and removes the previous page's class names that the destination
does not have, so class names that other code adds stay in place.
*/

const CLASS_ATTR = DOCUMENT_PROTOCOL.attrs.class;

type ElementAttrPlan = {
	readonly element: Element;
	readonly removals: ReadonlyArray<string>;
	readonly updates: ReadonlyArray<readonly [string, string]>;
	readonly classRemovals: ReadonlyArray<string>;
	readonly classAdditions: ReadonlyArray<string>;
};

/** Pre-validated document attribute diff that has not yet mutated the DOM. */
export type DocumentAttrsPlan = {
	readonly operations: ReadonlyArray<ElementAttrPlan>;
};

/** Splits a `class` value into its class names, as `DOMTokenList` does. */
function readClassNames(value: string | undefined): ReadonlyArray<string> {
	return value === undefined
		? []
		: value.split(/[\t\n\f\r ]+/u).filter((name) => name !== "");
}

/**
 * Validates destination attribute names on a detached element and computes the
 * live DOM diff without mutating `html`, `head`, or `body`.
 */
export function planDocumentAttrs(input: {
	readonly previous: DocumentAttrs;
	readonly next: DocumentAttrs;
}): Result.Result<DocumentAttrsPlan, unknown> {
	return Result.try(() => {
		const elements = [
			[document.documentElement, "html"],
			[document.head, "head"],
			[document.body, "body"],
		] as const;
		const validator = document.createElement(
			DOCUMENT_PROTOCOL.elements.div,
		);
		const operations: Array<ElementAttrPlan> = [];
		for (const [element, section] of elements) {
			const previous = input.previous[section];
			const next = input.next[section];
			const removals: Array<string> = [];
			for (const name of Object.keys(previous)) {
				if (name !== CLASS_ATTR && !Object.hasOwn(next, name)) {
					removals.push(name);
				}
			}
			const updates: Array<readonly [string, string]> = [];
			for (const [name, value] of Object.entries(next)) {
				if (
					name !== CLASS_ATTR &&
					element.getAttribute(name) !== value
				) {
					validator.setAttribute(name, "");
					updates.push([name, value]);
				}
			}
			const nextClassNames = readClassNames(next[CLASS_ATTR]);
			const classRemovals = readClassNames(previous[CLASS_ATTR]).filter(
				(name) => !nextClassNames.includes(name),
			);
			const classAdditions = nextClassNames.filter(
				(name) => !element.classList.contains(name),
			);
			operations.push({
				element,
				removals,
				updates,
				classRemovals,
				classAdditions,
			});
		}
		return { operations };
	});
}

/** Applies a previously planned document attribute update to `html`, `head`, and `body`. */
export function applyDocumentAttrsPlan(
	plan: DocumentAttrsPlan,
): Result.Result<void, unknown> {
	return Result.try(() => {
		for (const operation of plan.operations) {
			const { element } = operation;
			for (const name of operation.removals) {
				element.removeAttribute(name);
			}
			for (const [name, value] of operation.updates) {
				element.setAttribute(name, value);
			}
			element.classList.remove(...operation.classRemovals);
			element.classList.add(...operation.classAdditions);
			if (element.getAttribute(CLASS_ATTR) === "") {
				element.removeAttribute(CLASS_ATTR);
			}
		}
	});
}
