import * as Result from "effect/Result";
import type * as Scope from "effect/Scope";
import { checkPlainObject } from "../protocol/search.ts";
import { addSyncFinalizer } from "./runtime.ts";

/** Bounded synchronous LRU cache bound to a client `Scope`. */
export type ClientCache<Value> = {
	readonly get: (key: string) => Value | undefined;
	readonly put: (key: string, value: Value) => void;
	readonly remove: (key: string) => void;
	/** Detach matching entries before any cleanup. The caller runs the returned
	 * cleanup after all participating caches have detached their entries. */
	readonly retire: (
		predicate?: (key: string, value: Value) => boolean,
	) => () => void;
	readonly clear: () => void;
	readonly entries: () => Array<[string, Value]>;
};

const DEFAULT_CACHE_CAPACITY = 64;

/** Creates a bounded synchronous LRU cache that evicts all entries when `owner` closes. */
export function createClientCache<Value>(input: {
	readonly owner: Scope.Closeable;
	readonly capacity?: number;
	readonly onEvictFn?: (value: Value) => void;
}): ClientCache<Value> {
	const capacity = input.capacity ?? DEFAULT_CACHE_CAPACITY;
	const entries = new Map<string, Value>();
	let closed = false;

	function retire(
		predicate?: (key: string, value: Value) => boolean,
	): () => void {
		let removed: Array<Value> = [];
		for (const [key, value] of entries) {
			if (predicate === undefined || predicate(key, value)) {
				entries.delete(key);
				removed.push(value);
			}
		}
		return () => {
			const releasing = removed;
			removed = [];
			for (const value of releasing) {
				input.onEvictFn?.(value);
			}
		};
	}

	function clear(): void {
		const release = retire();
		release();
	}

	addSyncFinalizer(input.owner, () => {
		closed = true;
		clear();
	});

	return {
		get: (key) => {
			if (closed || !entries.has(key)) {
				return undefined;
			}
			const value = entries.get(key)!;
			entries.delete(key);
			entries.set(key, value);
			return value;
		},
		put: (key, value) => {
			if (closed) {
				input.onEvictFn?.(value);
				return;
			}
			const hasPrevious = entries.has(key);
			const previous = hasPrevious ? entries.get(key) : undefined;
			if (hasPrevious) {
				entries.delete(key);
			}
			entries.set(key, value);
			if (hasPrevious) {
				input.onEvictFn?.(previous as Value);
			}
			while (entries.size > capacity) {
				const oldest = entries.entries().next();
				if (oldest.done) {
					break;
				}
				entries.delete(oldest.value[0]);
				input.onEvictFn?.(oldest.value[1]);
			}
		},
		remove: (key) => {
			if (!entries.has(key)) {
				return;
			}
			const value = entries.get(key)!;
			entries.delete(key);
			input.onEvictFn?.(value);
		},
		clear,
		retire,
		entries: () => {
			return closed ? [] : Array.from(entries.entries());
		},
	};
}

const uncacheable = Symbol();

/**
 * Query options and route inputs use plain data. Ignore absent optional
 * fields and object key order. Skip caching when JSON would conflate a
 * value with a different input or invoke an application serializer.
 */
export function buildCacheKey(
	fields: Readonly<Record<string, unknown>>,
): string | undefined {
	const visiting = new WeakSet<object>();
	function normalize(value: unknown): unknown {
		if (
			value === null ||
			typeof value === "string" ||
			typeof value === "boolean"
		) {
			return value;
		}
		if (typeof value === "number") {
			return Number.isFinite(value) && !Object.is(value, -0)
				? value
				: uncacheable;
		}
		if (typeof value !== "object" || visiting.has(value)) {
			return uncacheable;
		}
		visiting.add(value);
		if (Array.isArray(value)) {
			const items: Array<unknown> = [];
			for (const item of value) {
				const normalized = normalize(item);
				if (normalized === uncacheable) {
					return uncacheable;
				}
				items.push(normalized);
			}
			visiting.delete(value);
			return items;
		}
		if (!checkPlainObject(value)) {
			return uncacheable;
		}
		const sorted = Object.create(null) as Record<string, unknown>;
		for (const key of Object.keys(value).sort()) {
			const entry = value[key];
			if (entry === undefined) {
				continue;
			}
			const normalized = normalize(entry);
			if (normalized === uncacheable) {
				return uncacheable;
			}
			sorted[key] = normalized;
		}
		visiting.delete(value);
		return sorted;
	}
	const encoded = Result.try(() => {
		const normalized = normalize(fields);
		return normalized === uncacheable
			? undefined
			: JSON.stringify(normalized);
	});
	return Result.isSuccess(encoded) ? encoded.success : undefined;
}
