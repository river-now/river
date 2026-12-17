import { createView, Link } from "../vorma.gen.app.ts";

export default createView({
	pattern: "/workspace",
	// The server supplies the workspace pack when this layout loads.
	component: (props) => {
		return (
			<section data-workspace-shell="">
				<h2>{props.serverOutput.workspace_name}</h2>
				<nav>
					<Link
						to={{
							pattern: "/workspace/:section",
							params: { section: "inbox" },
						}}
					>
						Inbox
					</Link>{" "}
					<Link
						to={{
							pattern: "/workspace/:section",
							params: { section: "tasks" },
						}}
					>
						Tasks
					</Link>{" "}
					<Link to={{ pattern: "/workspace/notes" }}>Notes</Link>
				</nav>
				<props.Outlet />
			</section>
		);
	},
});
