# Vorma Renderer Examples

This directory contains minimal React and Effect UI applications that share one
Rust HTTP server in [`./server/`](./server/) and one Rust build entry point in
[`./build/`](./build/). Each renderer directory is a standalone Node package so
that each example installs only its own renderer peer dependencies.

In production repositories, keep your `vorma-build` binary crate in its own
standalone Cargo workspace (outside your runtime server workspace) so that
`rolldown`'s transitive Cargo features on `serde_json` (`arbitrary_precision`
and `preserve_order`) and `tracing-subscriber` (`ansi`) do not unify into your
runtime server crates.

## Install dependencies

Install dependencies inside the renderer directory that you want to run
(`react/` or `effect-ui/`):

```sh
cd react
pnpm install
```

Run `pnpm run tsgen` before type-checking a fresh checkout. Vorma generates
`client/vorma.gen.ts` for the selected renderer and `client/vorma.gen.assets.ts`
for named public asset imports. Both `dev` and `build` generate these files.

## Run in development

Run the `dev` script from the chosen renderer directory:

```sh
cd react
pnpm run dev
```

After you install dependencies in a renderer directory, you can also run
`pnpm run dev:react` or `pnpm run dev:effect-ui` from `examples/vorma/`.

## Build and serve a production bundle

Build the client bundle from the chosen renderer directory, and then start the
shared Rust server from that same directory so that the server serves `./dist`:

```sh
cd react
pnpm run build
PORT=8080 cargo run --manifest-path ../server/Cargo.toml
```
