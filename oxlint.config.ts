import { baseOxlintConfig } from "@sjcx/repo-tooling/oxlint";
import { defineConfig } from "oxlint";

export default defineConfig({
	...baseOxlintConfig,
	ignorePatterns: [
		...(baseOxlintConfig.ignorePatterns ?? []),
		"examples/**",
		"**/dist-*/**",
		"**/target/**",
		"**/vorma.gen.ts",
		"**/vorma.gen.assets.ts",
	],
});
