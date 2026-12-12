//! Route and endpoint declarations shared by the React and Effect UI
//! Vorma examples and linked directly into `vorma-renderer-example-build`.

use serde::{Deserialize, Serialize};
use vorma::{
	ApiEndpoint, ApiEndpointCtx, ApiEndpointResult, App, HeadEl, NoDeclaredError, Render, Respond,
	TerminalOutcome, TsGen, ViewLoader, ViewLoaderCtx,
};

vorma::view_pattern!(pub struct RootParams = "/");
vorma::view_pattern!(pub struct HomeParams = "/_index");
vorma::view_pattern!(pub struct AboutParams = "/about");
vorma::view_pattern!(pub struct WorkspaceParams = "/workspace");
vorma::view_pattern!(pub struct WorkspaceSectionParams = "/workspace/:section");
vorma::view_pattern!(pub struct WorkspaceNotesParams = "/workspace/notes");
vorma::api_pattern!(pub struct PingParams = "/api/ping");
vorma::api_pattern!(pub struct NoteParams = "/api/note");

/// Server output for the root layout route (`/`).
#[derive(Serialize, TsGen)]
pub struct RootOutput {
	pub title: String,
}

/// Server output for the blocking workspace shell layout (`/workspace`).
#[derive(Serialize, TsGen)]
pub struct WorkspaceShellOutput {
	pub workspace_name: String,
}

/// Server output for an immediate workspace section route (`/workspace/:section`).
#[derive(Serialize, TsGen)]
pub struct WorkspaceSectionOutput {
	pub section: String,
	pub summary: String,
}

/// Server output for `GET /api/ping`.
#[derive(Serialize, TsGen)]
pub struct PingOutput {
	pub status: String,
}

/// Request input for `POST /api/note`.
#[derive(Deserialize, TsGen)]
pub struct NoteInput {
	pub text: String,
}

/// Server output for `POST /api/note`.
#[derive(Serialize, TsGen)]
pub struct NoteOutput {
	pub saved: String,
}

async fn load_root(
	ctx: ViewLoaderCtx<(), RootParams, ()>,
) -> Result<Render<RootOutput>, TerminalOutcome<NoDeclaredError>> {
	let mut render = Render::new(RootOutput {
		title: "Vorma renderer example".to_owned(),
	})
	.set_html_attr("lang", "en")
	.add_head_el(HeadEl::title("Vorma renderer example"));
	if let Some(favicon_url) = ctx.static_public_assets.get("favicon.svg") {
		render = render.add_head_el(
			HeadEl::new("link")
				.set_attr("rel", "icon")
				.set_attr("type", "image/svg+xml")
				.set_attr("href", favicon_url),
		);
	}
	Ok(render)
}

async fn load_home(
	_ctx: ViewLoaderCtx<(), HomeParams, ()>,
) -> Result<Render<String>, TerminalOutcome<NoDeclaredError>> {
	Ok(Render::new(
		"The Rust loader supplied this message.".to_owned(),
	))
}

async fn load_workspace(
	_ctx: ViewLoaderCtx<(), WorkspaceParams, ()>,
) -> Result<Render<WorkspaceShellOutput>, TerminalOutcome<NoDeclaredError>> {
	Ok(Render::new(WorkspaceShellOutput {
		workspace_name: "Workspace".to_owned(),
	})
	.add_head_el(HeadEl::title("Workspace — Vorma renderer example")))
}

async fn load_workspace_section(
	ctx: ViewLoaderCtx<(), WorkspaceSectionParams, ()>,
) -> Result<Render<WorkspaceSectionOutput>, TerminalOutcome<NoDeclaredError>> {
	let section = ctx.params.section;
	let summary = format!("Live server summary for section {section}.");
	Ok(Render::new(WorkspaceSectionOutput {
		section: section.clone(),
		summary,
	})
	.add_head_el(HeadEl::title(format!(
		"{section} — Workspace — Vorma renderer example"
	))))
}

async fn handle_ping(
	_ctx: ApiEndpointCtx<(), PingParams, ()>,
) -> Result<ApiEndpointResult<PingOutput>, TerminalOutcome<NoDeclaredError>> {
	Ok(Respond::new(PingOutput {
		status: "ok".to_owned(),
	})
	.into())
}

async fn handle_note(
	ctx: ApiEndpointCtx<(), NoteParams, NoteInput>,
) -> Result<ApiEndpointResult<NoteOutput>, TerminalOutcome<NoDeclaredError>> {
	Ok(Respond::new(NoteOutput {
		saved: ctx.input.text,
	})
	.into())
}

/// Declares the example Vorma application without starting any I/O.
pub fn declare_app() -> App<()> {
	App::builder("dist")
		.max_request_body_size(64 * 1024)
		.endpoint(ApiEndpoint::get_query(handle_ping))
		.endpoint(ApiEndpoint::post_mutation(handle_note))
		.views([
			ViewLoader::new(load_root).set_client_view("client/views/root.tsx"),
			ViewLoader::new(load_home).set_client_view("client/views/home.tsx"),
			ViewLoader::client_only::<AboutParams>("client/views/about.tsx"),
			ViewLoader::new(load_workspace).set_client_view("client/views/workspace.tsx"),
			ViewLoader::new(load_workspace_section)
				.immediate()
				.set_client_view("client/views/workspace-section.tsx"),
			ViewLoader::client_only::<WorkspaceNotesParams>("client/views/workspace-notes.tsx")
				.immediate(),
		])
		.immediate_pack(vorma::ImmediatePackDeclaration::new(
			"workspace",
			"/workspace",
			["/workspace/:section", "/workspace/notes"],
		))
		.build()
}
