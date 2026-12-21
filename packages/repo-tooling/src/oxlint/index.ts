import { fileURLToPath } from "node:url";
import type { OxlintConfig } from "oxlint";
import { BASE_IGNORE_PATTERNS, PLUGIN_NAME, RULE_NAMES } from "../contract.ts";

/** Shared lint rules and type-aware checking. Consumers must install `oxlint` and `oxlint-tsgolint` as development dependencies. */
export const baseOxlintConfig: OxlintConfig = {
	ignorePatterns: BASE_IGNORE_PATTERNS,
	plugins: ["unicorn", "typescript", "oxc", "import"],
	categories: {
		correctness: "error",
	},
	// The built plugin entry beside this module; a package name would resolve
	// only under the name that a consumer installs the package as.
	jsPlugins: [fileURLToPath(new URL("./plugin/index.js", import.meta.url))],
	rules: {
		...Object.fromEntries(
			Object.values(RULE_NAMES).map((name): [string, "error"] => {
				return [`${PLUGIN_NAME}/${name}`, "error"];
			}),
		),
		curly: "error",
		"func-style": ["error", "declaration"],
		"import/consistent-type-specifier-style": ["error", "prefer-top-level"],
		"typescript/array-type": ["error", { default: "generic" }],
		"typescript/consistent-type-definitions": ["error", "type"],
		"typescript/consistent-type-exports": "error",
		"typescript/no-import-type-side-effects": "error",
		"typescript/switch-exhaustiveness-check": [
			"error",
			{ considerDefaultExhaustiveForUnions: true },
		],
	},
	options: { typeAware: true },
};
