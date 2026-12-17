import * as AsyncResult from "effect/reactivity/AsyncResult";
import * as Schema from "effect/Schema";
import * as Command from "effect/ui/Command";
import * as Html from "effect/ui/html/Html";
import * as UiAtom from "effect/ui/UiAtom";
import * as UiSchema from "effect/ui/UiSchema";
import { unconfirmedNoteMessage } from "../../../contract.ts";
import {
	createQueryAtom,
	callApiEndpointCommand,
	createView,
	viewPropsSchema,
} from "../vorma.gen.app.ts";

const PingQuery = UiAtom.share(
	createQueryAtom({
		kind: "query",
		method: "GET",
		pattern: "/api/ping",
	}),
	{ name: "ExamplePingQuery" },
);

const HomeMessage = UiSchema.TaggedEnum({
	ClickedSendNote: {},
	NoteReceived: { received: Schema.String },
	NoteUnconfirmed: {},
});

const NoteState = UiSchema.TaggedEnum({
	Idle: {},
	Sending: {},
	Unconfirmed: {},
	Received: { text: Schema.String },
});

const HomeView = Html.component({
	name: "HomeView",
	props: viewPropsSchema("/_index"),
	model: NoteState,
	message: HomeMessage,
	reads: {
		ping: PingQuery,
	},
}).make({
	init: () => {
		return NoteState.Idle();
	},
	update: ($, message) => {
		return HomeMessage.match(message, {
			ClickedSendNote: () => {
				if ($.model._tag === "Sending") {
					return $.model;
				}
				return $.set(NoteState.Sending()).run(
					callApiEndpointCommand({
						kind: "mutation",
						method: "POST",
						pattern: "/api/note",
						input: { text: "hello" },
					}).pipe(
						Command.match({
							onSuccess: (result) => {
								return result.kind === "success"
									? HomeMessage.NoteReceived({
											received: result.output.received,
										})
									: HomeMessage.NoteUnconfirmed();
							},
							onFailure: () => HomeMessage.NoteUnconfirmed(),
						}),
					),
				);
			},
			NoteReceived: ({ received }) => {
				return NoteState.Received({ text: received });
			},
			NoteUnconfirmed: () => NoteState.Unconfirmed(),
		});
	},
	view: (h, model) => {
		const pingText = AsyncResult.isSuccess(h.reads.ping)
			? h.reads.ping.value.output.status
			: AsyncResult.isFailure(h.reads.ping)
				? "failed"
				: "loading";
		const button = h.button
			.attr("type", "button")
			.on("click", HomeMessage.ClickedSendNote());
		return h.section(
			h.p(h.props.serverOutput),
			h.p(`Ping: ${pingText}`),
			model._tag === "Sending"
				? button.attr("disabled", "").children("Sending...")
				: button.children("Send note"),
			model._tag === "Received" ? h.p(`Received: ${model.text}`) : null,
			model._tag === "Unconfirmed"
				? h.p.attr("role", "alert").children(unconfirmedNoteMessage)
				: null,
		);
	},
});

export default createView({
	pattern: "/_index",
	component: HomeView,
});
