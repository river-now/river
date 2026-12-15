//! Tower middleware layer and service for encrypted double-submit CSRF protection.

use std::fmt;
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use http::{Request, Response};
use tower_layer::Layer;
use tower_service::Service;

use super::header_helpers::renewal_headers;
use super::{CsrfProtector, Error, append_set_cookie_headers, is_csrf_safe_method};

type CsrfFailureResponseFn<ResponseBody> =
	dyn Fn(Error) -> Response<ResponseBody> + Send + Sync + 'static;

type CsrfServiceFuture<ResponseBody, ServiceError> =
	Pin<Box<dyn Future<Output = Result<Response<ResponseBody>, ServiceError>> + Send>>;

/// Tower layer that applies CSRF verification and token refresh behavior.
///
/// The resulting service delegates readiness to the inner service. When an
/// application response already sets the CSRF cookie name, that response owns
/// the value and this layer does not append a competing cookie.
pub struct CsrfLayer<ResponseBody> {
	protector: Arc<CsrfProtector>,
	failure_response_fn: Arc<CsrfFailureResponseFn<ResponseBody>>,
}

impl<ResponseBody> Clone for CsrfLayer<ResponseBody> {
	fn clone(&self) -> Self {
		Self {
			protector: self.protector.clone(),
			failure_response_fn: self.failure_response_fn.clone(),
		}
	}
}

impl<ResponseBody> CsrfLayer<ResponseBody> {
	/// Creates a Tower layer from a CSRF protector and rejection response callback.
	pub fn new(
		protector: impl Into<Arc<CsrfProtector>>,
		failure_response_fn: impl Fn(Error) -> Response<ResponseBody> + Send + Sync + 'static,
	) -> Self {
		Self {
			protector: protector.into(),
			failure_response_fn: Arc::new(failure_response_fn),
		}
	}
}

impl<S, ResponseBody> Layer<S> for CsrfLayer<ResponseBody> {
	type Service = CsrfService<S, ResponseBody>;

	fn layer(&self, inner: S) -> Self::Service {
		CsrfService {
			inner,
			protector: self.protector.clone(),
			failure_response_fn: self.failure_response_fn.clone(),
		}
	}
}

impl<ResponseBody> fmt::Debug for CsrfLayer<ResponseBody> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("CsrfLayer")
			.field("protector", &self.protector)
			.field("failure_response_fn", &"[callback]")
			.finish()
	}
}

/// Tower service produced by [`CsrfLayer`].
///
/// `poll_ready` delegates directly to the inner service, including for calls
/// that CSRF validation may reject before invoking it.
pub struct CsrfService<S, ResponseBody> {
	inner: S,
	protector: Arc<CsrfProtector>,
	failure_response_fn: Arc<CsrfFailureResponseFn<ResponseBody>>,
}

impl<S: Clone, ResponseBody> Clone for CsrfService<S, ResponseBody> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			protector: self.protector.clone(),
			failure_response_fn: self.failure_response_fn.clone(),
		}
	}
}

impl<S, RequestBody, ResponseBody> Service<Request<RequestBody>> for CsrfService<S, ResponseBody>
where
	S: Service<Request<RequestBody>, Response = Response<ResponseBody>>,
	S::Future: Send + 'static,
	S::Error: Send + 'static,
	RequestBody: 'static,
	ResponseBody: Send + 'static,
{
	type Response = Response<ResponseBody>;
	type Error = S::Error;
	type Future = CsrfServiceFuture<ResponseBody, S::Error>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, request: Request<RequestBody>) -> Self::Future {
		if is_csrf_safe_method(request.method()) {
			return self.call_safe_request(request);
		}
		match self.protector.verify_request_with_renewal(&request) {
			Ok(()) => Box::pin(self.inner.call(request)),
			Err(rejection) => {
				let (error, values) = match renewal_headers(&rejection.renewal_cookies) {
					Ok(values) => (rejection.error, values),
					Err(error) => (error, Vec::new()),
				};
				let mut response = (self.failure_response_fn)(error);
				append_set_cookie_headers(
					response.headers_mut(),
					self.protector.cookie_name(),
					values,
				);
				Box::pin(ready(Ok(response)))
			}
		}
	}
}

impl<S, ResponseBody> CsrfService<S, ResponseBody> {
	fn call_safe_request<RequestBody>(
		&mut self,
		request: Request<RequestBody>,
	) -> CsrfServiceFuture<ResponseBody, S::Error>
	where
		S: Service<Request<RequestBody>, Response = Response<ResponseBody>>,
		S::Future: Send + 'static,
		S::Error: Send + 'static,
		RequestBody: 'static,
		ResponseBody: Send + 'static,
	{
		let values = match self
			.protector
			.token_renewal_for_safe_request(&request)
			.and_then(|renewal| self.protector.token_cookies(renewal))
			.and_then(|cookies| renewal_headers(&cookies))
		{
			Ok(values) => values,
			Err(error) => {
				let response = (self.failure_response_fn)(error);
				return Box::pin(ready(Ok(response)));
			}
		};
		let future = self.inner.call(request);
		let protector = self.protector.clone();
		Box::pin(async move {
			let mut response = future.await?;
			append_set_cookie_headers(response.headers_mut(), protector.cookie_name(), values);
			Ok(response)
		})
	}
}

impl<S, ResponseBody> fmt::Debug for CsrfService<S, ResponseBody>
where
	S: fmt::Debug,
{
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("CsrfService")
			.field("inner", &self.inner)
			.field("protector", &self.protector)
			.field("failure_response_fn", &"[callback]")
			.finish()
	}
}
