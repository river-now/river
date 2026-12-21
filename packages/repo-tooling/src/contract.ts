const DIST_DIR_NAME = "dist";

export const BASE_IGNORE_PATTERNS = [
	"**/node_modules/**",
	`**/${DIST_DIR_NAME}/**`,
];

/** Name under which `@sjcx/repo-tooling` registers its Oxlint plugin. */
export const PLUGIN_NAME = "repo-tooling";

export const RULE_NAMES = {
	convertibleNamingConvention: "convertible-naming-convention",
	noCommonBooleanFunctionPrefixes: "no-common-boolean-function-prefixes",
	noComplexImplicitReturn: "no-complex-implicit-return",
} as const;

export const MESSAGE_IDS = {
	convertibleNamingConvention: {
		valueName: "value_name",
		typeName: "type_name",
		typeParameterName: "type_parameter_name",
	},
	noCommonBooleanFunctionPrefixes: {
		reservedBooleanPrefix: "reserved_boolean_prefix",
	},
	noComplexImplicitReturn: {
		useBraces: "use_braces",
	},
} as const;
