/**
 * Unstable internal exports for workspace tests and sibling
 * packages. Do not depend on this entrypoint as a stable public API.
 */
export * from "../contract.ts";
export { installInChildScope } from "../async-work/installation.ts";
