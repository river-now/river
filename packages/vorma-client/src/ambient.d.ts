// oxlint-disable-next-line typescript/consistent-type-definitions -- TypeScript merges global declarations through interfaces.
declare interface ImportMetaEnv {
	readonly MODE: string;
	readonly DEV: boolean;
	readonly PROD: boolean;
}

// oxlint-disable-next-line typescript/consistent-type-definitions, eslint/no-unused-vars -- Application modules use this global interface through import.meta.
declare interface ImportMeta {
	readonly env: ImportMetaEnv;
}

declare module "*.module.css" {
	const classes: Readonly<Record<string, string>>;
	export default classes;
}

declare module "*.css" {}

// Only the generated assets module imports these virtual modules.
declare module "vorma:asset/*" {
	const url: string;
	export default url;
}
