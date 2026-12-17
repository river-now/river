//! Application-owned server binary shared by the React and Effect UI examples.

use std::net::Ipv4Addr;

use axum::handler::HandlerWithoutStateExt;
use axum::middleware;
use axum::response::Response;
use axum::routing::{any_service, get};
use http::{HeaderValue, StatusCode, header};
use vorma::App;
use vorma::memoized_tasks::TaskRuntime;
use vorma_renderer_example::contract;
use vorma_renderer_example::declare_app;

async fn add_security_headers(mut response: Response) -> Response {
	let headers = response.headers_mut();
	headers
		.entry(header::X_CONTENT_TYPE_OPTIONS)
		.or_insert_with(|| HeaderValue::from_static(contract::NO_SNIFF));
	headers
		.entry(header::REFERRER_POLICY)
		.or_insert_with(|| HeaderValue::from_static(contract::NO_REFERRER));
	headers
		.entry(header::CONTENT_SECURITY_POLICY)
		.or_insert_with(|| HeaderValue::from_static(contract::FALLBACK_CSP));
	response
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
	let app = declare_app();
	tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()?
		.block_on(serve(app))
}

async fn serve(app: App<()>) -> Result<(), Box<dyn std::error::Error>> {
	let Some(app) = app
		.handle_build_command(std::env::args_os().skip(1))
		.await?
	else {
		return Ok(());
	};
	let app = app.load().await?;
	// Add host routes and authentication inside the mount. Vorma answers
	// development readiness before requests reach this router.
	let service = app.service(TaskRuntime::new(()), |routes| {
		let not_found =
			(|| async { (StatusCode::NOT_FOUND, contract::NOT_FOUND_BODY) }).into_service();
		axum::Router::new()
			.route(contract::HEALTH_PATH, get(|| async { contract::OK_STATUS }))
			.fallback_service(routes.set_fallback(not_found))
			.layer(app.static_public_assets_layer())
	});
	// These headers apply to every response, including readiness.
	let server = any_service(service).layer(middleware::map_response(add_security_headers));
	let port = vorma::server_port_from_env()?.ok_or_else(|| {
		format!(
			"set {} before starting the server",
			vorma::DEV_SERVER_PORT_ENV_VAR
		)
	})?;
	let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
	eprintln!("Listening on http://{}", listener.local_addr()?);
	axum::serve(listener, server).await?;
	Ok(())
}
