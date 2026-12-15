import * as Result from "effect/Result";

/** A scalar form value. Null and undefined omit a submitted part. */
export type FormFieldValue =
	| string
	| number
	| bigint
	| boolean
	| Blob
	| null
	| undefined;

/** Form fields by name; an array repeats its name once for each value. */
export type FormFields = Readonly<
	Record<string, FormFieldValue | ReadonlyArray<FormFieldValue>>
>;

/** Why an object could not be converted to native FormData. */
export type FormDataError =
	/** The input must be a record of fields. */
	| { readonly kind: "invalid-fields" }
	/** A property value was not a supported `FormFieldValue` or array of `FormFieldValue`. */
	| {
			readonly kind: "invalid-field";
			/** Name of the field with an unsupported value. */
			readonly fieldName: string;
	  }
	/** An accessor or platform `FormData` operation threw while building the payload. */
	| {
			readonly kind: "failed";
			/** Underlying exception thrown during conversion. */
			readonly cause: unknown;
	  };

/**
 * Converts a record's own enumerable string keys to native FormData. Scalars become
 * text, Blob and File values remain files, arrays repeat a name in order, and
 * null or undefined values are omitted. Empty strings remain present. A File
 * retains its filename; a Blob uses the platform's default filename.
 *
 * Values must be FormFieldValue or a readonly array of FormFieldValue. Nested
 * arrays, other objects, and numbers that are not finite return an
 * invalid-field error instead of undergoing string conversion. Accessor and
 * platform exceptions return a failed result. The function requires native
 * FormData and Blob APIs, including in workers.
 */
export function createFormData(
	fields: FormFields,
): Result.Result<FormData, FormDataError> {
	const converted = Result.try({
		try: (): Result.Result<FormData, FormDataError> => {
			if (
				typeof fields !== "object" ||
				fields === null ||
				Array.isArray(fields) ||
				Object.prototype.toString.call(fields) !== "[object Object]"
			) {
				return Result.fail({ kind: "invalid-fields" });
			}
			const form = new FormData();
			for (const [name, value] of Object.entries(fields)) {
				for (const part of Array.isArray(value) ? value : [value]) {
					if (part === undefined || part === null) {
						continue;
					}
					if (typeof part === "number" && !Number.isFinite(part)) {
						return Result.fail({
							kind: "invalid-field",
							fieldName: name,
						});
					}
					if (
						typeof part === "string" ||
						typeof part === "number" ||
						typeof part === "bigint" ||
						typeof part === "boolean"
					) {
						form.append(name, String(part));
						continue;
					}
					// The native brand check accepts Blob and File values from another
					// window without trusting a submitted toStringTag or constructor.
					const blob = Result.try(() =>
						Blob.prototype.slice.call(part, 0, 0),
					);
					if (Result.isFailure(blob)) {
						return Result.fail({
							kind: "invalid-field",
							fieldName: name,
						});
					}
					form.append(name, part as Blob);
				}
			}
			return Result.succeed(form);
		},
		catch: (cause): FormDataError => {
			return { kind: "failed", cause };
		},
	});
	return Result.isFailure(converted)
		? Result.fail(converted.failure)
		: converted.success;
}
