import { useState } from "react";
import { createView, useUrlSync } from "../vorma.gen.app.ts";

export default createView({
	pattern: "/about",
	component: () => {
		const [showDetails, setShowDetails] = useState(
			() => window.location.hash === "#details",
		);
		useUrlSync({
			pattern: "/about",
			hash: showDetails ? "details" : "",
			replace: true,
		});
		return (
			<section>
				<p>The root counter retains its value during navigation.</p>
				<button
					type="button"
					onClick={() => setShowDetails(!showDetails)}
				>
					{showDetails ? "Hide details" : "Show details"}
				</button>
				{showDetails ? (
					<p id="details">
						The counter belongs to the root layout, so switching
						pages leaves it mounted.
					</p>
				) : null}
			</section>
		);
	},
});
