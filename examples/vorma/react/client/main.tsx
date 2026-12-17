import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { createVormaClient } from "./vorma.gen.app.ts";

const client = createVormaClient({
	// The application mounts its renderer and returns its synchronous unmount function.
	renderFn: ({ RootOutlet, rootElement }) => {
		const root = createRoot(rootElement);
		root.render(
			<StrictMode>
				<RootOutlet />
			</StrictMode>,
		);
		return () => root.unmount();
	},
	defaultErrorComponent: (props) => <p role="alert">{props.error.kind}</p>,
});

export default client;

Effect.runFork(Layer.launch(client.layer));
