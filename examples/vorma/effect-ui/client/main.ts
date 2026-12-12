import { createVormaClient } from "@vorma/client/effect-ui";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

const client = createVormaClient({
	defaultErrorComponent: (h) =>
		h.p.attr("role", "alert").children(h.props.error.kind),
});

export default client;

Effect.runFork(Layer.launch(client.layer));
