import * as Schema from "effect/Schema";
import * as Html from "effect/ui/html/Html";
import * as UiSchema from "effect/ui/UiSchema";
import { createView, urlSyncSubscription } from "../vorma.gen.app.ts";

const AboutMessage = UiSchema.TaggedEnum({
	ToggleDetails: {},
});

const AboutView = Html.component({
	name: "AboutView",
	model: Schema.Struct({
		showDetails: Schema.Boolean,
	}),
	message: AboutMessage,
}).make({
	init: () => {
		return { showDetails: window.location.hash === "#details" };
	},
	subscriptions: ({ model }) => {
		return [
			urlSyncSubscription({
				pattern: "/about",
				hash: model.showDetails ? "details" : "",
				replace: true,
			}),
		];
	},
	update: ($, message) => {
		return AboutMessage.match(message, {
			ToggleDetails: () => {
				return { showDetails: !$.model.showDetails };
			},
		});
	},
	view: (h, model) => {
		return h.section(
			h.p("The root counter retains its value during navigation."),
			h.button
				.attr("type", "button")
				.on("click", AboutMessage.ToggleDetails())
				.children(model.showDetails ? "Hide details" : "Show details"),
			model.showDetails
				? h.p
						.id("details")
						.children(
							"The counter belongs to the root layout, so switching pages leaves it mounted.",
						)
				: null,
		);
	},
});

export default createView({
	pattern: "/about",
	component: AboutView,
});
