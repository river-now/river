import { MAX_TIMER_MILLIS } from "primitives-ts/__internal";

export { MAX_TIMER_MILLIS };

export const RESIZER_DOM = {
	separatorRole: "separator",
	intersectionRole: "application",
	intersectionRoleDescription: "2D resize handle",
	orientations: {
		vertical: "vertical",
		horizontal: "horizontal",
	},
	cursors: {
		horizontal: "ew-resize",
		vertical: "ns-resize",
		intersection: "move",
	},
	keys: {
		arrowLeft: "ArrowLeft",
		arrowRight: "ArrowRight",
		arrowUp: "ArrowUp",
		arrowDown: "ArrowDown",
		home: "Home",
		end: "End",
		enter: "Enter",
	},
} as const;

export const KEYBOARD_STEPS = {
	fineFraction: 0.02,
	coarseFraction: 0.1,
	unboundedFinePixels: 10,
	unboundedCoarsePixels: 50,
} as const;
