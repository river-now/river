import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import { createVormaClient } from "./vorma.gen.app.ts";

const client = createVormaClient({
	defaultErrorComponent: (h) =>
		h.p.attr("role", "alert").children(h.props.error.kind),
});

export default client;

Effect.runFork(Layer.launch(client.layer));
