import { baseOxfmtConfig } from "@sjcx/repo-tooling/oxfmt";
import { defineConfig } from "oxfmt";

export default defineConfig({
	...baseOxfmtConfig,
	ignorePatterns: [
		...(baseOxfmtConfig.ignorePatterns ?? []),
		"**/dist-*/**",
		"**/target/**",
		"**/vorma.gen.ts",
		"**/vorma.gen.assets.ts",
	],
});
