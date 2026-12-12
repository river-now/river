import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Scope from "effect/Scope";

/** Roll back partial installation immediately, even if the caller keeps its scope open. */
export function installInChildScope<A, E>(
	install: Effect.Effect<A, E, Scope.Scope>,
): Effect.Effect<A, E, Scope.Scope> {
	return Effect.gen(function* () {
		const scope = yield* Scope.fork(yield* Effect.scope, "sequential");
		if (scope.state._tag === "Closed") {
			return yield* Effect.interrupt;
		}
		return yield* Scope.provide(install, scope).pipe(
			Effect.onError((cause) =>
				Scope.close(scope, Exit.failCause(cause)),
			),
		);
	});
}
