import { createView, Link } from "../vorma.gen.app.ts";

export default createView({
	pattern: "/workspace",
	// The server supplies the workspace pack when this layout loads.
	component: (h) => {
		return h.section.attr("data-workspace-shell", "").children(
			h.h2(h.props.serverOutput.workspace_name),
			h.nav(
				Link(h, {
					key: "inbox",
					props: {
						to: {
							pattern: "/workspace/:section",
							params: { section: "inbox" },
						},
					},
					view: (link) => link.anchor(h.a).children("Inbox"),
				}),
				" ",
				Link(h, {
					key: "tasks",
					props: {
						to: {
							pattern: "/workspace/:section",
							params: { section: "tasks" },
						},
					},
					view: (link) => link.anchor(h.a).children("Tasks"),
				}),
				" ",
				Link(h, {
					key: "notes",
					props: { to: { pattern: "/workspace/notes" } },
					view: (link) => link.anchor(h.a).children("Notes"),
				}),
			),
			h.slots.outlet,
		);
	},
});
