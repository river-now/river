import { useAtomValue } from "@effect/atom-react/Hooks";
import { navStateAtom } from "@vorma/client";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import { navigationFailureMessage } from "../../../contract.ts";
import { RenderCounter } from "../counter.tsx";
import { createView, Link } from "../vorma.gen.ts";

export default createView({
	pattern: "/",
	// The root remains mounted while its Outlet changes between child pages.
	component: (props) => {
		const navigation = useAtomValue(navStateAtom);
		const failed =
			Option.isNone(navigation.pending) &&
			Option.exists(navigation.lastResult, Exit.isFailure);
		return (
			<main>
				<h1>{props.serverOutput.title}</h1>
				<nav>
					<Link pattern="/">Home</Link>{" "}
					<Link pattern="/about">About</Link>{" "}
					<Link pattern="/workspace">Workspace</Link>
				</nav>
				{failed ? <p role="alert">{navigationFailureMessage}</p> : null}
				<RenderCounter />
				<props.Outlet />
			</main>
		);
	},
});
