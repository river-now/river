export default function loadLazyStylesheetModule(
	CFG,
	specifier,
	baseUrl,
	paths,
	importModuleFn,
) {
	const { URL, Symbol, Set, Promise, Boolean, Node, document } = globalThis;
	const moduleUrl = new URL(specifier, baseUrl);
	const hooks = globalThis[Symbol.for(CFG.hostHooksKey)];
	if (hooks && typeof hooks.loadStyledModule === "function") {
		return hooks.loadStyledModule(moduleUrl.href, paths, importModuleFn);
	}
	// A dynamic import can start before the browser host attaches.
	const LAZY_PROP = Symbol.for(CFG.lazyPropKey);
	const APPLY_PROP = Symbol.for(CFG.applyPropKey);
	const preload = document.createElement(CFG.linkElement);
	preload.rel = CFG.modulePreloadRel;
	preload.href = moduleUrl.href;
	document.head.append(preload);

	function stylesheets() {
		return [...document.head.querySelectorAll(CFG.stylesheetSelector)];
	}
	function find(links, path) {
		const href = new URL(path, document.baseURI).href;
		return links.find((link) => {
			return (
				link.href === href &&
				!link.disabled &&
				(link[LAZY_PROP] ||
					link[APPLY_PROP] ||
					(!link.media && link.sheet))
			);
		});
	}
	function share(link) {
		link.setAttribute(CFG.persistentAttr, "");
		return link[LAZY_PROP]?.ready ?? link[APPLY_PROP]?.() ?? link;
	}
	function request(path, pending, reportFailureFn) {
		const link = document.createElement(CFG.linkElement);
		link.rel = CFG.stylesheetRel;
		link.crossOrigin = CFG.crossOrigin;
		link.href = path;
		link.setAttribute(CFG.preloadAttr, path);
		link.setAttribute(CFG.persistentAttr, "");
		function detach() {
			link.onload = null;
			link.onerror = null;
			delete link[LAZY_PROP];
		}
		link.onload = () => {
			detach();
			link.removeAttribute(CFG.preloadAttr);
			link.setAttribute(CFG.bundleAttr, path);
			pending.resolve(link);
		};
		link.onerror = () => {
			detach();
			link.remove();
			pending.resolve();
			reportFailureFn?.();
		};
		link[LAZY_PROP] = {
			ready: pending.promise,
			replaceFn: (target, notifyFn) => {
				detach();
				const current = find(stylesheets(), target);
				if (current) {
					if (
						link.compareDocumentPosition(current) &
						Node.DOCUMENT_POSITION_FOLLOWING
					) {
						document.head.moveBefore(current, link);
					}
					pending.resolve(share(current));
					link.remove();
					return current;
				}
				const next = request(target, pending, notifyFn);
				link.replaceWith(next);
				return next;
			},
		};
		return link;
	}
	const cssHandoff = document[Symbol.for(CFG.cssHandoffKey)];
	const order = [...new Set(cssHandoff?.resolveFn(paths) ?? paths)];
	const links = stylesheets();
	const targets = order.map((path) => find(links, path));
	let previous;
	const ready = order.map((path, index) => {
		let link = targets[index];
		let loaded;
		if (link) {
			loaded = share(link);
		} else {
			const pending = Promise.withResolvers();
			link = request(path, pending);
			loaded = pending.promise;
			document.head.insertBefore(
				link,
				previous ? previous.nextSibling : targets.find(Boolean) || null,
			);
		}
		previous = link;
		return loaded;
	});
	cssHandoff?.onImportFn();
	return Promise.allSettled(ready)
		.then(() => importModuleFn())
		.finally(() => preload.remove());
}
