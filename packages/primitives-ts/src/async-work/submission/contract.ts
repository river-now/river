import * as Result from "effect/Result";
import { findUnpairedSurrogate } from "../../encoding/utf8/index.ts";
import type {
	SubmissionBinding,
	SubmissionReply,
	SubmissionSlotValue,
} from "./index.ts";

// Read the platform state even if a signal shadows its own aborted property.
export function ownerDetached(signal: AbortSignal | undefined): boolean {
	return (
		signal !== undefined &&
		Reflect.get(AbortSignal.prototype, "aborted", signal)
	);
}

/** Read each field once. An explicit undefined can be the result of a void operation. */
export function captureReply<A>(
	reply: SubmissionReply<A>,
): SubmissionReply<A> | undefined {
	const captured = Result.try(() => {
		const kind = reply?.kind;
		if (
			(kind !== "not-dispatched" &&
				kind !== "unresolved" &&
				kind !== "settled") ||
			!("value" in reply)
		) {
			return undefined;
		}
		return { kind, value: reply.value };
	});
	return Result.isSuccess(captured) ? captured.success : undefined;
}

export function checkText(value: unknown): value is string {
	return (
		typeof value === "string" && findUnpairedSurrogate(value) === undefined
	);
}

export function checkIdentifier(value: unknown): value is string {
	return checkText(value) && value.length > 0;
}

export function captureBinding(
	input: SubmissionBinding,
): SubmissionBinding | undefined {
	if (typeof input !== "object" || input === null) {
		return undefined;
	}
	const { operation, destination, scope, format } = input;
	if (
		!checkIdentifier(operation) ||
		!checkIdentifier(destination) ||
		!checkIdentifier(scope) ||
		!checkIdentifier(format)
	) {
		return undefined;
	}
	return Object.freeze({ operation, destination, scope, format });
}

const bindingFields = [
	"operation",
	"destination",
	"scope",
	"format",
	"reference",
] as const;
const vacancyFields = ["kind", "revision"] as const;
const referenceFields = [...vacancyFields, ...bindingFields];
const commandFields = [...referenceFields, "command"];

/** Copy only plain data fields. A malformed record must never appear vacant. */
export function decodeSlot(raw: unknown): SubmissionSlotValue | undefined {
	if (typeof raw !== "object" || raw === null) {
		return undefined;
	}
	const decoded = Result.try((): SubmissionSlotValue | undefined => {
		const fields = Object.getOwnPropertyDescriptors(raw);
		const fieldCount = Reflect.ownKeys(fields).length;
		function read(key: (typeof commandFields)[number]): unknown {
			const field = Object.hasOwn(fields, key) ? fields[key] : undefined;
			return field?.enumerable && "value" in field
				? field.value
				: undefined;
		}
		const kind = read("kind");
		const revision = read("revision");
		if (!checkIdentifier(revision)) {
			return undefined;
		}
		if (kind === "vacant") {
			return fieldCount === vacancyFields.length
				? Object.freeze({ kind, revision })
				: undefined;
		}
		const operation = read("operation");
		const destination = read("destination");
		const scope = read("scope");
		const format = read("format");
		const reference = read("reference");
		if (
			!checkIdentifier(operation) ||
			!checkIdentifier(destination) ||
			!checkIdentifier(scope) ||
			!checkIdentifier(format) ||
			!checkIdentifier(reference)
		) {
			return undefined;
		}
		const identity = {
			operation,
			destination,
			scope,
			format,
			reference,
			revision,
		};
		if (kind === "reference" && fieldCount === referenceFields.length) {
			return Object.freeze({ ...identity, kind });
		}
		const command = read("command");
		if (
			kind === "command" &&
			fieldCount === commandFields.length &&
			checkText(command)
		) {
			return Object.freeze({ ...identity, kind, command });
		}
		return undefined;
	});
	return Result.isSuccess(decoded) ? decoded.success : undefined;
}
