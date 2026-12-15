/** HTTP optional whitespace consists exclusively of SP and HTAB. */
export function trimHttpWhitespace(text: string): string {
	let start = 0;
	let end = text.length;
	while (text[start] === " " || text[start] === "\t") {
		start++;
	}
	while (end > start && (text[end - 1] === " " || text[end - 1] === "\t")) {
		end--;
	}
	return text.slice(start, end);
}
