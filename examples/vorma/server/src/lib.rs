//! Route and endpoint declarations shared by the React and Effect UI
//! Vorma examples.

pub mod contract;

use serde::{Deserialize, Serialize};
use vorma::{
	ApiEndpoint, ApiEndpointCtx, ApiEndpointResult, App, HeadElement, NoDeclaredError, Render,
	Respond, ServerViewLoaderCtx, TerminalOutcome, TsGen, View,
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
	pub received: String,
}

async fn load_root(
	ctx: ServerViewLoaderCtx<(), RootParams, ()>,
) -> Result<Render<RootOutput>, TerminalOutcome<NoDeclaredError>> {
	let mut render = Render::new(RootOutput {
		title: contract::SITE_TITLE.to_owned(),
	})
	.set_html_attr(contract::LANG, contract::ENGLISH)
	.add_head_element(HeadElement::title(contract::SITE_TITLE));
	let favicon_url = ctx
		.static_public_assets
		.url(contract::Assets::FAVICON)
		.map_err(TerminalOutcome::internal)?;
	render = render.add_head_element(
		HeadElement::new(contract::LINK)
			.set_attr(contract::REL, contract::ICON)
			.set_attr(contract::TYPE, contract::SVG)
			.set_attr(contract::HREF, favicon_url),
	);
	Ok(render)
}

async fn load_home(
	_ctx: ServerViewLoaderCtx<(), HomeParams, ()>,
) -> Result<Render<String>, TerminalOutcome<NoDeclaredError>> {
	Ok(Render::new(
		"The Rust loader supplied this message.".to_owned(),
	))
}

async fn load_workspace(
	_ctx: ServerViewLoaderCtx<(), WorkspaceParams, ()>,
) -> Result<Render<WorkspaceShellOutput>, TerminalOutcome<NoDeclaredError>> {
	Ok(Render::new(WorkspaceShellOutput {
		workspace_name: contract::WORKSPACE_NAME.to_owned(),
	})
	.add_head_element(HeadElement::title(format!(
		"{} — {}",
		contract::WORKSPACE_NAME,
		contract::SITE_TITLE
	))))
}

async fn load_workspace_section(
	ctx: ServerViewLoaderCtx<(), WorkspaceSectionParams, ()>,
) -> Result<Render<WorkspaceSectionOutput>, TerminalOutcome<NoDeclaredError>> {
	let section = ctx.params.section;
	let summary = format!("Live server summary for section {section}.");
	Ok(Render::new(WorkspaceSectionOutput {
		section: section.clone(),
		summary,
	})
	.add_head_element(HeadElement::title(format!(
		"{section} — {} — {}",
		contract::WORKSPACE_NAME,
		contract::SITE_TITLE
	))))
}

async fn handle_ping(
	_ctx: ApiEndpointCtx<(), PingParams, ()>,
) -> Result<ApiEndpointResult<PingOutput>, TerminalOutcome<NoDeclaredError>> {
	Ok(Respond::new(PingOutput {
		status: contract::OK_STATUS.to_owned(),
	})
	.into())
}

async fn handle_note(
	ctx: ApiEndpointCtx<(), NoteParams, NoteInput>,
) -> Result<ApiEndpointResult<NoteOutput>, TerminalOutcome<NoDeclaredError>> {
	Ok(Respond::new(NoteOutput {
		received: ctx.input.text,
	})
	.into())
}

/// Declares the example Vorma application without starting any I/O.
pub fn declare_app() -> App<()> {
	App::builder(vorma::DEFAULT_DIST_DIR)
		.public_assets(contract::Assets)
		.max_request_body_size(64 * 1024)
		.middleware(
			vorma::TaskMiddleware::new(|_: vorma::TaskMiddlewareCtx<()>| async {
				Ok(vorma::Continue::new().add_head_element(
					HeadElement::new(contract::META)
						.set_attr(contract::NAME, contract::VIEWPORT)
						.set_attr(contract::CONTENT, contract::DEVICE_VIEWPORT),
				))
			})
			.allow_response_reuse(),
		)
		.endpoint(ApiEndpoint::get_query(
			vorma::PublicWithResponseReuse,
			handle_ping,
		))
		.endpoint(ApiEndpoint::post_mutation(vorma::Public, handle_note))
		.views([
			View::new(vorma::PublicWithResponseReuse, load_root)
				.set_client_view(contract::ROOT_VIEW),
			View::new(vorma::PublicWithResponseReuse, load_home)
				.set_client_view(contract::HOME_VIEW),
			View::client_only::<AboutParams>(vorma::Public, contract::ABOUT_VIEW),
			View::new(vorma::PublicWithResponseReuse, load_workspace)
				.set_client_view(contract::WORKSPACE_VIEW),
			View::new(vorma::PublicWithResponseReuse, load_workspace_section)
				.immediate()
				.set_client_view(contract::WORKSPACE_SECTION_VIEW),
			View::client_only::<WorkspaceNotesParams>(
				vorma::Public,
				contract::WORKSPACE_NOTES_VIEW,
			)
			.immediate(),
		])
		.immediate_pack(
			vorma::ImmediatePackDeclaration::new::<WorkspaceParams>(vorma::ImmediatePackId(
				contract::WORKSPACE_PACK_ID,
			))
			.member::<WorkspaceSectionParams>()
			.member::<WorkspaceNotesParams>(),
		)
		.build()
}
