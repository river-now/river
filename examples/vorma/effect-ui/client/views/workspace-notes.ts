import * as Schema from "effect/Schema";
import * as Html from "effect/ui/html/Html";
import * as UiSchema from "effect/ui/UiSchema";
import { createView, viewPropsSchema } from "../vorma.gen.app.ts";

const NotesMsg = UiSchema.TaggedEnum({
	UpdateNote: { text: Schema.String },
});

const WorkspaceNotesView = Html.component({
	name: "WorkspaceNotesView",
	props: viewPropsSchema("/workspace/notes"),
	model: Schema.Struct({ note: Schema.String }),
	message: NotesMsg,
}).make({
	init: () => {
		return { note: "" };
	},
	update: ($, message) => {
		return NotesMsg.match(message, {
			UpdateNote: ({ text }) => {
				return { note: text };
			},
		});
	},
	view: (h, model) => {
		return h.article.attr("data-workspace-notes", "").children(
			h.h3("Local Workspace Notes"),
			h.p(
				"Once the workspace pack is ready, you can open this page locally. Notes last until you leave the page.",
			),
			h.input
				.attr("type", "text")
				.attr("aria-label", "Local note")
				.attr("placeholder", "Write a local note...")
				.value(model.note)
				.on("input", (event) =>
					NotesMsg.UpdateNote({ text: event.value }),
				),
			h.p.attr("data-note-preview", "").children(model.note),
		);
	},
});

export default createView({
	pattern: "/workspace/notes",
	component: WorkspaceNotesView,
});
