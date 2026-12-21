import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Scope from "effect/Scope";

export type JoinableScope = {
	readonly scope: Scope.Scope;
	readonly close: (exit: Exit.Exit<unknown, unknown>) => Effect.Effect<void>;
	/** Wait for cleanup without initiating it. Interrupting a waiter does not interrupt cleanup. */
	readonly closed: Effect.Effect<void>;
};

/** The first close supplies the exit. Every closer waits for the same cleanup
 * result, including a parent that closes while finalizers are still running. */
export function createJoinableScope(owner?: Scope.Scope): JoinableScope {
	const scope = Scope.makeUnsafe("sequential");
	const closed = Deferred.makeUnsafe<void>();
	// Scope.close detaches a fork as soon as cleanup begins. Keep a separate
	// registration attached until the finalizer result is available.
	let registration: Scope.Closeable | undefined;

	function close(exit: Exit.Exit<unknown, unknown>): Effect.Effect<void> {
		return Effect.uninterruptible(
			Effect.suspend(() => {
				if (scope.state._tag === "Closed") {
					return Deferred.await(closed);
				}
				// Claim closure before a finalizer can reenter another closer.
				const cleanup = Scope.closeUnsafe(scope, exit) ?? Effect.void;
				return Effect.onExit(cleanup, (result) => {
					Deferred.doneUnsafe(closed, result);
					const attached = registration;
					// A parent that has started cleanup may still be running other
					// finalizers. Keep the registration so that parent cleanup
					// reports any failure from this scope.
					if (
						attached !== undefined &&
						attached.parent?.state._tag !== "Closed"
					) {
						registration = undefined;
						return (
							Scope.closeUnsafe(attached, Exit.void) ??
							Effect.void
						);
					}
					return Effect.void;
				});
			}),
		);
	}

	if (owner !== undefined) {
		registration = Scope.forkUnsafe(owner, "sequential");
		Effect.runSync(
			Scope.addFinalizerExit(registration, (exit) => {
				if (registration === undefined) {
					return Effect.void;
				}
				registration = undefined;
				return close(exit);
			}),
		);
	}
	return { scope, close, closed: Deferred.await(closed) };
}

/** Roll back partial installation immediately, even if the caller keeps its scope open. */
export function installInChildScope<A, E>(
	installFn: (
		scope: Scope.Scope,
		close: Effect.Effect<void>,
	) => Effect.Effect<A, E, Scope.Scope>,
): Effect.Effect<A, E, Scope.Scope> {
	return Effect.uninterruptibleMask((restore) => {
		return Effect.flatMap(Effect.scope, (owner) => {
			const { scope, close } = createJoinableScope(owner);
			const installation = Effect.suspend(() => {
				return scope.state._tag === "Closed"
					? Effect.interrupt
					: installFn(scope, close(Exit.void));
			});
			return restore(Scope.provide(installation, scope)).pipe(
				Effect.onError((cause) => close(Exit.failCause(cause))),
			);
		});
	});
}
