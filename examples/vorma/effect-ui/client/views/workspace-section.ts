import * as Schema from "effect/Schema";
import * as Html from "effect/ui/html/Html";
import * as UiSchema from "effect/ui/UiSchema";
import { createView, viewPropsSchema } from "../vorma.gen.app.ts";

const SectionMsg = UiSchema.TaggedEnum({
	Retry: {},
});

const WorkspaceSectionView = Html.component({
	name: "WorkspaceSectionView",
	props: viewPropsSchema("/workspace/:section"),
	model: Schema.Struct({}),
	message: SectionMsg,
}).make({
	init: () => {
		return {};
	},
	update: ($, message) => {
		return SectionMsg.match(message, {
			Retry: () => {
				if (
					$.props.serverOutput.kind === "error" ||
					$.props.serverOutput.kind === "idle"
				) {
					$.props.serverOutput.retryFn();
				}
				return $.model;
			},
		});
	},
	view: (h) => {
		const state = h.props.serverOutput;
		const body =
			state.kind === "pending"
				? h.p
						.attr("data-section-status", "pending")
						.children("Loading section data...")
				: state.kind === "idle" || state.kind === "error"
					? h.div
							.attr("data-section-status", state.kind)
							.children(
								h.p(
									state.kind === "idle"
										? "Section data needs a refresh."
										: "Unable to load section data.",
								),
								h.button
									.attr("type", "button")
									.on("click", SectionMsg.Retry())
									.children("Retry"),
							)
					: h.div
							.attr(
								"data-section-status",
								state.revalidating ? "revalidating" : "ready",
							)
							.children(
								h.p(state.data.summary),
								state.revalidating
									? h.small("Refreshing...")
									: null,
							);
		return h.article
			.attr("data-workspace-section", h.props.params.section)
			.children(h.h3(`Section: ${h.props.params.section}`), body);
	},
});

export default createView({
	pattern: "/workspace/:section",
	staleTimeMillis: 5_000,
	retainTimeMillis: 60_000,
	component: WorkspaceSectionView,
});
