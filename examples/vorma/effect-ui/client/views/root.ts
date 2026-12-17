import { VormaNavState } from "@vorma/client/effect-ui";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";
import * as Html from "effect/ui/html/Html";
import { navigationFailureMessage } from "../../../contract.ts";
import { RenderCounter } from "../counter.ts";
import { createView, Link } from "../vorma.gen.app.ts";

const NavigationFeedback = Html.component({
	name: "NavigationFeedback",
	model: Schema.Void,
	message: Schema.Never,
	reads: { navigation: VormaNavState },
}).make({
	init: () => undefined,
	update: ($) => $.model,
	view: (h) => {
		const navigation = h.reads.navigation;
		return h.p
			.attr("role", "alert")
			.children(
				Option.isNone(navigation.pending) &&
					Option.exists(navigation.lastResult, Exit.isFailure)
					? navigationFailureMessage
					: "",
			);
	},
});

export default createView({
	pattern: "/",
	// The root layout remains mounted while its `outlet` slot changes between child pages.
	component: (h) => {
		return h.main(
			h.h1(h.props.serverOutput.title),
			h.nav(
				Link(h, {
					key: "home",
					props: { to: { pattern: "/" } },
					view: (link) => link.anchor(h.a).children("Home"),
				}),
				" ",
				Link(h, {
					key: "about",
					props: { to: { pattern: "/about" } },
					view: (link) => link.anchor(h.a).children("About"),
				}),
				" ",
				Link(h, {
					key: "workspace",
					props: { to: { pattern: "/workspace" } },
					view: (link) => link.anchor(h.a).children("Workspace"),
				}),
			),
			NavigationFeedback(h, { key: "navigation-feedback" }),
			RenderCounter(h, { key: "counter" }),
			h.slots.outlet,
		);
	},
});
