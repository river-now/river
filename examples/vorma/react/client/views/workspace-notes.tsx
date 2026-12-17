import { useState } from "react";
import { createView } from "../vorma.gen.app.ts";

export default createView({
	pattern: "/workspace/notes",
	component: () => {
		const [note, setNote] = useState("");
		return (
			<article data-workspace-notes="">
				<h3>Local Workspace Notes</h3>
				<p>
					Once the workspace pack is ready, you can open this page
					locally. Notes last until you leave the page.
				</p>
				<input
					type="text"
					value={note}
					aria-label="Local note"
					placeholder="Write a local note..."
					onChange={(event) => setNote(event.target.value)}
				/>
				<p data-note-preview="">{note}</p>
			</article>
		);
	},
});
