import { createView } from "../vorma.gen.app.ts";

export default createView({
	pattern: "/workspace/:section",
	staleTimeMillis: 5_000,
	retainTimeMillis: 60_000,
	component: (props) => {
		const state = props.serverOutput;
		return (
			<article data-workspace-section={props.params.section}>
				<h3>Section: {props.params.section}</h3>
				{state.kind === "pending" ? (
					<p data-section-status="pending">Loading section data...</p>
				) : state.kind === "error" || state.kind === "idle" ? (
					<div data-section-status={state.kind}>
						<p>
							{state.kind === "idle"
								? "Section data needs a refresh."
								: "Unable to load section data."}
						</p>
						<button type="button" onClick={state.retryFn}>
							Retry
						</button>
					</div>
				) : (
					<div
						data-section-status={
							state.revalidating ? "revalidating" : "ready"
						}
					>
						<p>{state.data.summary}</p>
						{state.revalidating ? (
							<small>Refreshing...</small>
						) : null}
					</div>
				)}
			</article>
		);
	},
});
