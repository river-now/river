# Vorma Renderer Examples

This directory contains minimal React and Effect UI applications that share one
Rust server in [`./server/`](./server/). Each renderer installs only its own UI
dependencies. The standalone `vorma` command compiles the server declared in
`vorma.toml`, asks it for route and endpoint declarations, and verifies a
production build with the same executable before publishing it to `dist/`. The
Rust server depends only on the runtime framework and its own application
dependencies.

## Install dependencies

Set `VORMA_VERSION` to the version of the `vorma` dependency in
`server/Cargo.toml`. Install the command once, then install the dependencies for
either `react/` or `effect-ui/`.

```sh
cargo install vorma-build --version "$VORMA_VERSION"
cd react
pnpm install
```

Run `pnpm run tsgen` before type-checking a fresh checkout. Vorma generates
`client/vorma.gen.app.ts` for the selected renderer and
`client/vorma.gen.assets.ts` for named public asset imports. Include
`client/vorma.gen.check.ts` in the TypeScript project to check the entry and
view exports and infer loader results. Both `dev` and `build` generate these
files.

## Run in development

Run the `dev` script from the chosen renderer directory:

```sh
cd react
pnpm run dev
```

After you install dependencies in a renderer directory, you can also run
`pnpm run dev:react` or `pnpm run dev:effect-ui` from `examples/vorma/`.

Both examples opt into `[dev] live_view_updates = true`. Editing a view or a
dependency evaluates the affected modules again. Enable this only when that
cannot repeat persistent effects. React uses the `react-refresh` development
dependency. Effect UI uses its built-in swap hook. Compatible components keep
their state, incompatible ones remount, and changes to the application entry or
boot contract reload the document.

## Build and serve a production bundle

Build the client bundle from the chosen renderer directory, and then start the
shared Rust server from that same directory so that the server serves `./dist`:

```sh
cd react
pnpm run build
PORT=8080 cargo run --manifest-path ../server/Cargo.toml
```

## Use the same endpoints outside the browser

Run `vorma tsgen --api` in either renderer to write `api/vorma.gen.api.ts`. An
API-only project needs just the `[server]` target and `[api]` output directory
in `vorma.toml`. Applications with custom tooling can also use the Rust library
in a separate build process.

A server can export just its endpoints with `ApiApp::export_contract()`. The
build below also accepts the complete example application's contract. It
generates only the reachable API types and client, without a UI entry or assets.

```rust
use vorma_build::{ApiTypescriptConfig, ContractSource, generate_api_typescript};

let contract = vorma_renderer_example::declare_app().export_contract()?;
generate_api_typescript(&ApiTypescriptConfig {
    root_dir: ".".into(),
    contract: ContractSource::Inline(contract),
    tsgen_out_dir: "api".into(),
}).await?;
```

Use the generated module from a Fetch host with `@vorma/client` and `effect`.

```ts
import * as Effect from "effect/Effect";
import * as Result from "effect/Result";
import { createApiClient } from "./api/vorma.gen.api.ts";

const api = Result.getOrThrow(
	createApiClient({ origin: "http://localhost:8080" }),
);
const reply = await Effect.runPromise(
	api.callApiEndpoint({
		kind: "query",
		method: "GET",
		pattern: "/api/ping",
	}),
);
if (reply.kind === "success") console.log(reply.output.status);
```

A navigation redirect returns its destination for the caller to handle. The
server rejects incompatible typed calls before middleware runs. A transport
failure after dispatch can still mean a mutation committed.
