export function startDevClient(
	configId,
	reloadFn = () => window.location.reload(),
) {
	const configEl = document.getElementById(configId);
	if (!configEl || !configEl.textContent) {
		return;
	}
	let CFG;
	try {
		CFG = JSON.parse(configEl.textContent);
	} catch {
		return;
	}
	const events = new EventSource(CFG.eventsUrl);
	let reloading = false;
	function reloadOnce() {
		if (!reloading) {
			reloading = true;
			events.close();
			reloadFn();
		}
	}
	const hostKey = Symbol.for(CFG.hostHooksKey);
	function readHostHooks() {
		// A module loader can change while development clients still have
		// live stylesheet handles and caches in this document.
		return document[hostKey] ?? globalThis[hostKey];
	}
	let overlay;
	let pendingCritical;
	let criticalSwapSeq = 0;
	function show(message, error) {
		if (!overlay) {
			overlay = document.createElement(CFG.overlayElement);
			overlay.id = CFG.overlayId;
			document.body.append(overlay);
		}
		overlay.textContent = message;
		overlay.role = error ? CFG.alertRole : CFG.statusRole;
	}
	function clear() {
		overlay?.remove();
		overlay = undefined;
	}
	function swapCritical() {
		pendingCritical?.remove();
		const current = document.getElementById(CFG.criticalCssId);
		const next = document.createElement(CFG.linkElement);
		pendingCritical = next;
		next.rel = CFG.stylesheetRel;
		next.href =
			CFG.criticalCssQueryPrefix + Date.now() + "-" + ++criticalSwapSeq;
		next.onload = () => {
			if (pendingCritical !== next) {
				return;
			}
			current?.remove();
			next.id = CFG.criticalCssId;
			pendingCritical = undefined;
			clear();
		};
		next.onerror = () => {
			if (pendingCritical !== next) {
				return;
			}
			next.remove();
			pendingCritical = undefined;
			reportFailure();
		};
		if (current) {
			current.after(next);
		} else {
			document.head.prepend(next);
		}
	}
	function reportFailure() {
		show(CFG.stylesheetError, true);
	}

	// Plain links outside the managed stylesheet set can keep loading after
	// the browser host attaches. Each edit supersedes the preceding clone.
	const latestByLink = new WeakMap();
	const pendingLinks = new WeakSet();
	function swapPlainLink(link, replacements) {
		const previous = latestByLink.get(link);
		const newHref = replacements.get(
			(previous ?? link).getAttribute(CFG.hrefAttr),
		);
		if (!newHref) {
			return;
		}
		previous?.remove();
		if (link.getAttribute(CFG.hrefAttr) === newHref) {
			latestByLink.delete(link);
			return;
		}
		const next = link.cloneNode();
		next.setAttribute(CFG.hrefAttr, newHref);
		latestByLink.set(link, next);
		pendingLinks.add(next);
		next.onload = () => {
			if (latestByLink.get(link) !== next || !link.isConnected) {
				next.remove();
				return;
			}
			latestByLink.delete(link);
			pendingLinks.delete(next);
			next.onload = null;
			next.onerror = null;
			link.remove();
		};
		next.onerror = () => {
			next.remove();
			if (latestByLink.get(link) === next && link.isConnected) {
				reportFailure();
			}
		};
		link.after(next);
	}

	// Dynamic imports name the original URLs for the document's lifetime.
	// Only the current owner (bootstrap or host) keeps the actual links.
	// Keep applied and requested URLs distinct during a load or after failure.
	const lazyKey = Symbol.for(CFG.lazyPropKey);
	const requestedKey = Symbol.for(CFG.requestedStylesheetKey);
	function readBundleUrl(link) {
		return link.getAttribute(CFG.cssBundleAttr);
	}
	const handoffKey = Symbol.for(CFG.cssHandoffKey);
	let targetsByOriginalBundle = new Map();
	let importedBundles = new Set();
	const originalBundlesByLink = new WeakMap();
	const loads = new Map();
	const observedLazyImports = new WeakSet();

	// Original bundles can converge on a target while their last successful
	// stylesheets remain distinct. Each link keeps its own bundle identities
	// until a successful swap transfers them or a navigation retires them.
	function releaseLink({ previous, next }) {
		if (previous === next) {
			return;
		}
		const bundles = originalBundlesByLink.get(previous);
		originalBundlesByLink.delete(previous);
		if (next && bundles) {
			const merged = originalBundlesByLink.get(next) ?? new Set();
			for (const path of bundles) {
				merged.add(path);
			}
			originalBundlesByLink.set(next, merged);
		}
	}

	function indexAppliedBundles(links) {
		const applied = new Map();
		for (const link of links) {
			if (readBundleUrl(link) !== null) {
				for (const path of originalBundlesByLink.get(link) ?? []) {
					applied.set(path, link);
				}
			}
		}
		return applied;
	}

	// Resolve bundle identities against the last accepted build. Publish
	// them only after all clients are ready and every link passes validation.
	function planCssBindings(
		links,
		{ bootstrapBundles, pairs, replacements } = {},
	) {
		const targets = new Map(targetsByOriginalBundle);
		const imports = new Set(importedBundles);
		if (pairs && !cssHandoff.takeFn) {
			// Imports can start before the development script. Capture each
			// original URL once, before accepting the first edit.
			const boundTargets = new Set(targets.values());
			for (const link of links) {
				const path = link.getAttribute(CFG.cssPreloadAttr);
				if (
					link[lazyKey] &&
					path !== null &&
					!targets.has(path) &&
					!boundTargets.has(path)
				) {
					imports.add(path);
					targets.set(path, path);
				}
			}
			for (const path of bootstrapBundles ?? []) {
				if (!targets.has(path)) {
					targets.set(path, path);
				}
			}
		}

		const applied = indexAppliedBundles(links);
		const bundlesByTarget = new Map();
		for (const [path, target] of targets) {
			const bundles = bundlesByTarget.get(target) ?? [];
			bundles.push(path);
			bundlesByTarget.set(target, bundles);
		}
		const bindings = new Map();
		for (const link of links) {
			const path = readBundleUrl(link);
			if (path === null) {
				continue;
			}
			const requested = link[requestedKey];
			let target = requested ?? path;
			let owner = link;
			const known = originalBundlesByLink.get(link);
			const bundles = new Set(known);
			const candidates = bundlesByTarget.get(target);
			// A newly applied link may repeat an original URL after an edit.
			if (!known && !candidates) {
				target = targets.get(path) ?? path;
				targets.set(path, target);
				// A late copy of an original URL may have an edited owner.
				const active = applied.get(path);
				if (active && readBundleUrl(active) !== path) {
					owner = active;
				} else {
					bundles.add(path);
					applied.set(path, link);
				}
			} else if (candidates) {
				// After convergence a view's current URL can match several
				// original bundles. Module imports identify their original
				// bundles explicitly, even while another link still lags.
				const unique = !known && candidates.length === 1;
				const persistent =
					requested === undefined &&
					link.hasAttribute(CFG.cssPersistentAttr);
				for (const original of candidates) {
					const active = applied.get(original);
					if (
						(!active || readBundleUrl(active) === path) &&
						(unique || (persistent && imports.has(original)))
					) {
						bundles.add(original);
						applied.set(original, link);
					}
				}
			}
			bindings.set(link, { owner, target, bundles });
		}

		// Resolve old links before introducing sources from the new build.
		// An unseen source may belong to a resident pack. A source that is
		// already a target continues the same original bundle across edits.
		if (pairs) {
			const currentTargets = new Set(targets.values());
			for (const [path] of pairs) {
				if (!currentTargets.has(path) && !targets.has(path)) {
					targets.set(path, path);
				}
			}
			for (const [original, target] of targets) {
				targets.set(original, replacements.get(target) ?? target);
			}
		}
		function commit() {
			targetsByOriginalBundle = targets;
			importedBundles = imports;
			for (const [link, { owner, bundles }] of bindings) {
				if (owner === link) {
					originalBundlesByLink.set(link, bundles);
				}
			}
		}
		return { bindings, commitFn: commit };
	}

	// Resolve only the URLs embedded in a module. A replacement URL can
	// match the original URL of another bundle.
	const cssHandoff = {
		get targetsByOriginalBundle() {
			return targetsByOriginalBundle;
		},
		get importedBundles() {
			return importedBundles;
		},
		originalBundlesByLink,
		releaseLinkFn: releaseLink,
		resolveFn: (paths) => {
			return paths.map((path) => {
				const target = targetsByOriginalBundle.get(path) ?? path;
				targetsByOriginalBundle.set(path, target);
				importedBundles.add(path);
				return target;
			});
		},
		onImportFn: () => {
			const hooks = readHostHooks();
			if (typeof hooks?.onDevCssImport === "function") {
				hooks.onDevCssImport();
			} else if (cssHandoff.takeFn && !hooks?.onDevCssLinks) {
				refreshBootstrapCss();
			}
		},
	};
	document[handoffKey] ??= cssHandoff;

	function readStylesheetLinks() {
		return Array.from(
			document.querySelectorAll(
				`${CFG.linkElement}[${CFG.relAttr}="${CFG.stylesheetRel}"]`,
			),
		);
	}

	function collectBootstrapBundles() {
		const paths = [];
		const data = document.getElementById(CFG.dataElementId)?.textContent;
		if (data) {
			const page = JSON.parse(data);
			for (const pack of page.immediatePacks ?? []) {
				paths.push(...(pack.cssBundleUrls ?? []));
			}
			for (const route of page.routes ?? []) {
				paths.push(...(route.cssBundles ?? []));
				paths.push(...(route.errorView?.cssBundles ?? []));
			}
			paths.push(...(page.failure?.errorView?.cssBundles ?? []));
		}
		return paths;
	}

	function refreshBootstrapCss() {
		const links = readStylesheetLinks();
		const plan = planCssBindings(links);
		plan.commitFn();
		reconcileBootstrapCss(links, plan.bindings, new Map());
	}

	function takeBootstrapCss({ hasLiveHost }) {
		if (hasLiveHost) {
			// Only the host can replace links with live preparation handles.
			planCssBindings(readStylesheetLinks()).commitFn();
		} else {
			// A lazy module can have installed its persistent link since the
			// last update, including while its replacement was in flight.
			refreshBootstrapCss();
		}
		const loading = [];
		for (const load of loads.values()) {
			if (load.kind === "loading") {
				load.link.onload = null;
				load.link.onerror = null;
				loading.push(load.link);
			}
		}
		loads.clear();
		return { loading, onFailureFn: reportFailure };
	}

	function activate({ owners, path, next, previous = owners }) {
		const first = owners[0];
		if (next !== first) {
			document.head.moveBefore(next, first);
		}
		next.removeAttribute(CFG.cssPreloadAttr);
		next.setAttribute(CFG.cssBundleAttr, path);
		delete next[requestedKey];
		next.removeAttribute(CFG.mediaAttr);
		for (const link of previous) {
			releaseLink({ previous: link, next });
		}
		for (const owner of owners) {
			if (owner.hasAttribute(CFG.cssPersistentAttr)) {
				next.setAttribute(CFG.cssPersistentAttr, "");
			}
			if (owner !== next) {
				owner.remove();
			}
		}
	}

	function loadBootstrapCss(path, owners) {
		const first = owners[0];
		const link = first.cloneNode();
		link.removeAttribute(CFG.cssBundleAttr);
		link.removeAttribute(CFG.cssPersistentAttr);
		link.setAttribute(CFG.cssPreloadAttr, path);
		link.media = CFG.cssUnappliedMedia;
		link.href = path;
		const load = { kind: "loading", link, owners };
		loads.set(path, load);
		link.onload = () => {
			if (loads.get(path) !== load) {
				return;
			}
			loads.delete(path);
			link.onload = null;
			link.onerror = null;
			const active = load.owners.filter(
				(owner) => owner.isConnected && readBundleUrl(owner) !== null,
			);
			if (active.length > 0) {
				activate({ owners: active, path, next: link });
			} else {
				link.remove();
			}
		};
		link.onerror = () => {
			if (loads.get(path) !== load) {
				return;
			}
			loads.set(path, { kind: "failed" });
			link.remove();
			reportFailure();
		};
		first.after(link);
	}

	function shareLazyImport(path, owners, link) {
		const { ready } = link[lazyKey];
		loads.set(path, { kind: "lazy", ready, owners, link });
		if (observedLazyImports.has(ready)) {
			return;
		}
		// A pending import keeps the same promise as its URL changes.
		// Observe it once, and look up the live owners at settlement.
		observedLazyImports.add(ready);
		void ready.then((loaded) => {
			for (const [target, load] of loads) {
				if (load.kind !== "lazy" || load.ready !== ready) {
					continue;
				}
				if (!loaded || !load.link.isConnected) {
					loads.set(target, { kind: "failed" });
					return;
				}
				loads.delete(target);
				const active = readStylesheetLinks().filter(
					(owner) =>
						owner === load.link || load.owners.includes(owner),
				);
				// A disposed host may already have removed its old links
				// while following the same import. Transfer their original bundles.
				activate({
					owners: active,
					path: target,
					next: load.link,
					previous: load.owners,
				});
				return;
			}
		});
	}

	function reconcileBootstrapCss(links, bindings, replacements) {
		const destinations = new Set(replacements.values());
		const copiesByOwner = new Map();
		for (const [link, { owner, target: current }] of bindings) {
			const target = replacements.get(current) ?? current;
			const requested = link[requestedKey];
			// A disposed host relinquishes loading. Retry only when the
			// next edit changes this target, unless a live import owns it.
			if (requested !== undefined && !loads.has(requested)) {
				loads.set(requested, { kind: "failed" });
			}
			const copies = copiesByOwner.get(owner);
			if (copies) {
				copies.links.push(link);
			} else {
				copiesByOwner.set(owner, { target, links: [link] });
			}
		}
		// A pending link names the current URL. Redirect only after
		// validating the entire batch, without resolving that URL twice.
		const lazyByPath = new Map();
		for (const link of links) {
			const pending = link[lazyKey];
			const path = link.getAttribute(CFG.cssPreloadAttr);
			if (!pending || path === null) {
				continue;
			}
			const target = replacements.get(path) ?? path;
			const next =
				target === path
					? link
					: pending.replaceFn(target, reportFailure);
			if (readBundleUrl(next) === null) {
				lazyByPath.set(target, next);
			}
		}
		// A lazy import can reintroduce an original URL after its first
		// replacement has loaded. Fold its persistence and position into
		// the current owner before transferring or starting a newer load.
		const groups = new Map();
		for (const [owner, { target, links: copies }] of copiesByOwner) {
			const current =
				copies.find((link) => readBundleUrl(link) === target) ?? owner;
			if (copies.length > 1) {
				activate({
					owners: copies,
					path: readBundleUrl(current),
					next: current,
				});
			}
			if (target === readBundleUrl(current)) {
				delete current[requestedKey];
			} else {
				current[requestedKey] = target;
			}
			if (!groups.has(target)) {
				groups.set(target, []);
			}
			groups.get(target).push(current);
		}
		for (const [path, load] of loads) {
			const owners = groups.get(path);
			if (
				owners &&
				!lazyByPath.has(path) &&
				load.kind !== "lazy" &&
				!owners.some((owner) => readBundleUrl(owner) === path)
			) {
				continue;
			}
			loads.delete(path);
			if (load.kind === "loading") {
				load.link.onload = null;
				load.link.onerror = null;
				load.link.remove();
			}
		}
		for (const [target, owners] of groups) {
			const existing = owners.find(
				(owner) => readBundleUrl(owner) === target,
			);
			if (existing) {
				// An unrelated edit must preserve the cascade of existing copies.
				if (owners.some((owner) => readBundleUrl(owner) !== target)) {
					activate({ owners, path: target, next: existing });
				}
				continue;
			}
			const lazy = lazyByPath.get(target);
			if (lazy) {
				shareLazyImport(target, owners, lazy);
				continue;
			}
			const pending = loads.get(target);
			if (pending?.kind === "loading") {
				pending.owners = owners;
			} else if (!pending || destinations.has(target)) {
				loadBootstrapCss(target, owners);
			}
		}
	}

	function swapLinks(pairs) {
		if (!Array.isArray(pairs) || pairs.length === 0) {
			reloadOnce();
			return;
		}
		const changes = pairs.filter(([before, after]) => before !== after);
		if (changes.length === 0) {
			return;
		}
		const replacements = new Map(changes);
		const links = readStylesheetLinks();
		const hooks = document[hostKey];
		const attached = typeof hooks?.onDevCssLinks === "function";
		if (
			document[handoffKey] !== cssHandoff ||
			(!attached && readHostHooks() !== undefined) ||
			(attached && typeof hooks.onDevCssImport !== "function")
		) {
			reloadOnce();
			return;
		}
		let bootstrapBundles;
		if (!cssHandoff.takeFn && !attached) {
			try {
				bootstrapBundles = collectBootstrapBundles();
			} catch {
				// A malformed payload cannot be remapped safely.
				reloadOnce();
				return;
			}
		}
		const plan = planCssBindings(links, {
			bootstrapBundles,
			pairs,
			replacements,
		});
		function acceptEdit() {
			clear();
			plan.commitFn();
			cssHandoff.takeFn = takeBootstrapCss;
		}
		if (attached) {
			// A synchronous swap must inherit the accepted bundle identities.
			if (
				!hooks.onDevCssLinks(changes, {
					handoff: cssHandoff,
					onFailureFn: reportFailure,
					onAcceptedFn: acceptEdit,
				})
			) {
				reloadOnce();
				return;
			}
		} else {
			const destinations = new Set(replacements.values());
			for (const [link, { target }] of plan.bindings) {
				const path = readBundleUrl(link);
				if (
					destinations.has(path) &&
					(replacements.get(target) ?? target) !== path
				) {
					reloadOnce();
					return;
				}
			}
			acceptEdit();
			reconcileBootstrapCss(links, plan.bindings, replacements);
		}
		for (const link of links) {
			if (
				readBundleUrl(link) === null &&
				!link.hasAttribute(CFG.cssPreloadAttr) &&
				!pendingLinks.has(link)
			) {
				swapPlainLink(link, replacements);
			}
		}
		if (!attached) {
			window.dispatchEvent(new Event(CFG.cssLinksEvent));
		}
	}
	let revision = CFG.revision;
	function applyUpdate(event, snapshot) {
		if (reloading) {
			return;
		}
		let msg;
		try {
			msg = JSON.parse(event.data);
		} catch {
			return;
		}
		const next = Number(event.lastEventId);
		if (msg.kind === CFG.kinds.error) {
			console.error(CFG.buildErrorLabel, msg.msg);
			show(msg.msg, true);
			return;
		}
		if (msg.kind === CFG.kinds.rebuilding) {
			show(CFG.rebuildingLabel, false);
			return;
		}
		// The server can serve a document before the runner announces its revision.
		if (next === revision && event.lastEventId !== "") {
			clear();
			return;
		}
		// A stylesheet replacement or revalidation is relative to the
		// previous build. A larger gap requires a fresh document.
		if (next !== revision + 1) {
			reloadOnce();
			return;
		}
		revision = next;
		switch (msg.kind) {
			case CFG.kinds.ready:
				clear();
				break;
			case CFG.kinds.css:
				swapCritical();
				break;
			case CFG.kinds.cssLinks:
				swapLinks(msg.replacements);
				break;
			case CFG.kinds.revalidate:
				clear();
				{
					const hooks = readHostHooks();
					if (hooks && typeof hooks.onDevRevalidate === "function") {
						hooks.onDevRevalidate();
					} else if (snapshot) {
						reloadOnce();
					} else {
						window.dispatchEvent(new Event(CFG.revalidateEvent));
					}
				}
				break;
			case CFG.kinds.reload:
				reloadOnce();
				break;
		}
	}
	// A restarted runner can choose a new loopback port. Only a new
	// document can authorize that port under the development CSP.
	events.onerror = async () => {
		try {
			const response = await fetch(CFG.readinessPath, {
				cache: CFG.readinessCache,
				redirect: CFG.readinessRedirect,
				method: CFG.readinessMethod,
			});
			const origin = response.headers.get(CFG.eventsOriginHeader);
			if (
				response.ok &&
				origin &&
				origin !== new URL(CFG.eventsUrl).origin
			) {
				reloadOnce();
			}
		} catch {
			// EventSource will retry while the application is unavailable.
		}
	};
	events.addEventListener(CFG.snapshotEvent, (event) =>
		applyUpdate(event, true),
	);
	events.onmessage = (event) => applyUpdate(event, false);
}
