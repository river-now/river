import { useAtomValue } from "@effect/atom-react/Hooks";
import * as Effect from "effect/Effect";
import * as AsyncResult from "effect/reactivity/AsyncResult";
import { useState } from "react";
import { unconfirmedNoteMessage } from "../../../contract.ts";
import {
	createQueryAtom,
	createView,
	useVormaClient,
} from "../vorma.gen.app.ts";

type NoteState =
	| { kind: "idle" | "sending" | "unconfirmed" }
	| { kind: "received"; text: string };

const pingQueryAtom = createQueryAtom({
	kind: "query",
	method: "GET",
	pattern: "/api/ping",
});

export default createView({
	pattern: "/_index",
	component: (props) => {
		const client = useVormaClient();
		const ping = useAtomValue(pingQueryAtom);
		const [note, setNote] = useState<NoteState>({ kind: "idle" });
		const pingText = AsyncResult.isSuccess(ping)
			? ping.value.output.status
			: AsyncResult.isFailure(ping)
				? "failed"
				: "loading";

		function handleSendNote(): void {
			setNote({ kind: "sending" });
			Effect.runFork(
				client
					.callApiEndpoint({
						kind: "mutation",
						method: "POST",
						pattern: "/api/note",
						input: { text: "hello" },
					})
					.pipe(
						Effect.match({
							onSuccess: (result) => {
								setNote(
									result.kind === "success"
										? {
												kind: "received",
												text: result.output.received,
											}
										: { kind: "unconfirmed" },
								);
							},
							onFailure: () => setNote({ kind: "unconfirmed" }),
						}),
					),
			);
		}

		return (
			<section>
				<p>{props.serverOutput}</p>
				<p>Ping: {pingText}</p>
				<button
					type="button"
					onClick={handleSendNote}
					disabled={note.kind === "sending"}
				>
					{note.kind === "sending" ? "Sending..." : "Send note"}
				</button>
				{note.kind === "received" ? <p>Received: {note.text}</p> : null}
				{note.kind === "unconfirmed" ? (
					<p role="alert">{unconfirmedNoteMessage}</p>
				) : null}
			</section>
		);
	},
});
