import {
	DOCUMENT_PROTOCOL,
	THEME_META_LIGHT_ATTR,
	THEME_META_DARK_ATTR,
	THEME_PREFERENCE_DARK,
} from "../protocol/contract.ts";

/** Resolve at insertion time because the theme can change after planning. */
export function applyThemeMeta(meta: HTMLMetaElement): void {
	const dark = meta.ownerDocument.documentElement.classList.contains(
		THEME_PREFERENCE_DARK,
	);
	const content = meta.getAttribute(
		dark ? THEME_META_DARK_ATTR : THEME_META_LIGHT_ATTR,
	);
	if (
		content !== null &&
		meta.getAttribute(DOCUMENT_PROTOCOL.attrs.content) !== content
	) {
		meta.content = content;
	}
}
