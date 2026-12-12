import { createView, Link } from "@vorma/client/effect-ui";
import { RenderCounter } from "../counter.ts";

export default createView({
	pattern: "/",
	// The root layout remains mounted while its `outlet` slot changes between child pages.
	component: (h) => {
		return h.main(
			h.h1(h.props.serverOutput.title),
			h.nav(
				Link(h, {
					key: "home",
					props: { pattern: "/" },
					view: (link) => link.anchor(h.a).children("Home"),
				}),
				" ",
				Link(h, {
					key: "about",
					props: { pattern: "/about" },
					view: (link) => link.anchor(h.a).children("About"),
				}),
				" ",
				Link(h, {
					key: "workspace",
					props: { pattern: "/workspace" },
					view: (link) => link.anchor(h.a).children("Workspace"),
				}),
			),
			RenderCounter(h, { key: "counter" }),
			h.slots.outlet,
		);
	},
});
