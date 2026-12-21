import { HTTP_PROTOCOL } from "../protocol/contract.ts";

export const TEST_BUILD_ID = "vorma-test";
export const DEFAULT_MEMORY_BUILD_ID = "memory-host";
export const MEMORY_API_VERSION =
	"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/** Simulated protocol and data identities of a default in-memory server. */
export const MEMORY_CLIENT_CONTRACT = {
	liveVersion: "memory-live",
	protocolVersion: HTTP_PROTOCOL.version,
	contractVersion: "memory-pages",
} as const;
export const MEMORY_RUNTIME_VERSION = "memory-runtime";
export const MEMORY_MOUNT_TARGET_KIND = "memory-mount-target";
export const MEMORY_ROOT_PATH = "/";
export const MEMORY_HANDLER_WILDCARD = "*";
