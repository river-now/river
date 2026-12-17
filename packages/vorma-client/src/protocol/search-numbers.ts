import { SEARCH_PROTOCOL } from "./contract.ts";

export type IntegerRange = {
	readonly minimum: number;
	readonly maximum: number;
	readonly excludeZero: boolean;
};

export type IntegerStringDomain = {
	readonly bits: (typeof SEARCH_PROTOCOL.integerWidths)[number];
	readonly signed: boolean;
	readonly nonzero: boolean;
};

export function checkIntegerRange(
	range: Readonly<Record<string, unknown>>,
): range is Readonly<Record<string, unknown>> & IntegerRange {
	const { minimum, maximum, excludeZero } = range;
	return (
		typeof minimum === "number" &&
		Number.isSafeInteger(minimum) &&
		typeof maximum === "number" &&
		Number.isSafeInteger(maximum) &&
		minimum <= maximum &&
		typeof excludeZero === "boolean" &&
		(!excludeZero || (minimum < 0 && maximum > 0))
	);
}

export function checkIntegerStringDomain(
	domain: Readonly<Record<string, unknown>>,
): domain is Readonly<Record<string, unknown>> & IntegerStringDomain {
	return (
		SEARCH_PROTOCOL.integerWidths.some(
			(width) => width === domain["bits"],
		) &&
		typeof domain["signed"] === "boolean" &&
		typeof domain["nonzero"] === "boolean"
	);
}

export function checkArrayLength(value: unknown): value is number {
	return (
		typeof value === "number" &&
		Number.isInteger(value) &&
		value >= 0 &&
		value <= SEARCH_PROTOCOL.maxArrayLength
	);
}

export function matchesIntegerRange(
	range: IntegerRange,
	value: unknown,
): boolean {
	return (
		typeof value === "number" &&
		Number.isSafeInteger(value) &&
		value >= range.minimum &&
		value <= range.maximum &&
		(!range.excludeZero || value !== 0)
	);
}

/** After validating the decimal grammar, test the original significand.
 * Number can round fractions to integers and underflow to zero. */
export function checkIntegralDecimalValue(raw: string): boolean {
	const exponentIndex = raw.search(/[eE]/);
	const end = exponentIndex < 0 ? raw.length : exponentIndex;
	const exponent = exponentIndex < 0 ? 0 : Number(raw.slice(end + 1));
	const point = raw.indexOf(".");
	let fractionalDigits = (point < 0 ? 0 : end - point - 1) - exponent;
	for (let index = end - 1; index >= 0 && fractionalDigits > 0; index--) {
		switch (raw[index]) {
			case ".":
			case "+":
			case "-":
				break;
			case "0":
				fractionalDigits--;
				break;
			default:
				return false;
		}
	}
	return true;
}

/** Rust integer parsing accepts an explicit plus sign and leading zeros.
 * Bound the bigint conversion to the significant digits of a u128. */
export function matchesIntegerString(
	domain: IntegerStringDomain,
	value: unknown,
): boolean {
	if (typeof value !== "string" || !/^[+-]?[0-9]+$/.test(value)) {
		return false;
	}
	const negative = value[0] === "-";
	if (negative && !domain.signed) {
		return false;
	}
	const digits = value.replace(/^[+-]?0*/, "");
	if (digits.length === 0) {
		return !domain.nonzero;
	}
	if (digits.length > 39) {
		return false;
	}
	const integer = negative ? -BigInt(digits) : BigInt(digits);
	return (
		integer ===
		(domain.signed
			? BigInt.asIntN(domain.bits, integer)
			: BigInt.asUintN(domain.bits, integer))
	);
}
