//! Application-owned server binary shared by the React and Effect UI examples.

use axum::handler::HandlerWithoutStateExt;
use axum::middleware;
use axum::response::Response;
use axum::routing::get;
use http::{HeaderValue, StatusCode, header};
use vorma::App;
use vorma::memoized_tasks::TaskRuntime;
use vorma_renderer_example::declare_app;

async fn add_security_headers(mut response: Response) -> Response {
	let headers = response.headers_mut();
	headers
		.entry(header::X_CONTENT_TYPE_OPTIONS)
		.or_insert_with(|| HeaderValue::from_static("nosniff"));
	headers
		.entry(header::REFERRER_POLICY)
		.or_insert_with(|| HeaderValue::from_static("no-referrer"));
	headers
		.entry(header::CONTENT_SECURITY_POLICY)
		.or_insert_with(|| {
			HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; sandbox")
		});
	response
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
	let app = declare_app();
	if app.export_contract_if_requested(std::env::args_os().skip(1))? {
		return Ok(());
	}
	tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()?
		.block_on(serve(app))
}

async fn serve(app: App<()>) -> Result<(), Box<dyn std::error::Error>> {
	let app = app.load().await?;
	let service = app.service(TaskRuntime::new(()));
	let router = axum::Router::new()
		.route("/healthz", get(|| async { "ok" }))
		.fallback_service(
			service
				.set_fallback((|| async { (StatusCode::NOT_FOUND, "Not found") }).into_service()),
		)
		.layer(app.static_public_assets_layer())
		.layer(middleware::map_response(add_security_headers));
	let port = vorma::server_port_from_env()?.ok_or_else(|| {
		format!(
			"set {} before starting the server",
			vorma::DEV_SERVER_PORT_ENV_VAR
		)
	})?;
	let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
	eprintln!("Listening on http://{}", listener.local_addr()?);
	axum::serve(listener, router).await?;
	Ok(())
}
