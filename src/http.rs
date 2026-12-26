use std::{net::SocketAddr, ops::Range, sync::Arc};

use axum::{
	Json, Router,
	body::Body,
	extract::{ConnectInfo, Path, State},
	http::{HeaderMap, HeaderValue, StatusCode, header},
	middleware,
	response::{IntoResponse, Response},
	routing::{get, post},
};
use serde_json::json;
use tokio::time::timeout;

use crate::storage::{Error, Store};

pub fn router(store: Arc<Store>) -> Router {
	Router::new()
		.route("/", get(root))
		.route("/v1/revision", get(async || Json(json!({ "revision": 1 }))))
		.route("/v1/register", get(register))
		.route("/v1/write/{token}", post(write))
		.route("/v1/size/{token}/{id}", get(size))
		.route("/v1/read/{token}/{id}", get(read))
		.route("/v1/stats", get(stats))
		.fallback(get(async || {
			(
				StatusCode::NOT_ACCEPTABLE,
				"Not Found - you may need to update the gm_express addon!",
			)
		}))
		.layer(middleware::map_response(async |mut response: Response| {
			response
				.headers_mut()
				.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
			response
		}))
		.with_state(store)
}

async fn root() -> impl IntoResponse {
	(
		StatusCode::FOUND,
		[(
			header::LOCATION,
			"https://github.com/CFC-Servers/gm_express",
		)],
	)
}

async fn register(
	State(store): State<Arc<Store>>,
	ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
	if !store.config.allowed_ips.contains(&peer.ip().to_canonical()) {
		return (StatusCode::FORBIDDEN, "Forbidden").into_response();
	}
	let (server, client) = store.register();
	Json(json!({
		"server": server,
		"client": client,
		"expiration": store.config.expiration.as_secs(),
	}))
	.into_response()
}

async fn stats(
	State(store): State<Arc<Store>>,
	ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
	if !store.config.allowed_ips.contains(&peer.ip().to_canonical()) {
		return (StatusCode::FORBIDDEN, "Forbidden").into_response();
	}
	Json(store.stats().await).into_response()
}

async fn write(
	State(store): State<Arc<Store>>,
	Path(token): Path<String>,
	headers: HeaderMap,
	body: Body,
) -> Response {
	if !store.authorized(&token) {
		return (StatusCode::UNAUTHORIZED, "Invalid Request Parameters").into_response();
	}
	let length = match headers.get(header::CONTENT_LENGTH) {
		Some(value) => match value.to_str().ok().and_then(|s| s.parse().ok()) {
			Some(length) => Some(length),
			None => return StatusCode::BAD_REQUEST.into_response(),
		},
		None => None,
	};
	match timeout(store.config.upload_timeout, store.save(body, length)).await {
		Ok(Ok(id)) => Json(json!({ "id": id })).into_response(),
		Ok(Err(err)) => err.into_response(),
		Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
	}
}

impl IntoResponse for Error {
	fn into_response(self) -> Response {
		match self {
			Self::TooLarge(max) => (
				StatusCode::PAYLOAD_TOO_LARGE,
				format!("Data exceeds maximum size of {max}"),
			)
				.into_response(),
			Self::BadBody => StatusCode::BAD_REQUEST.into_response(),
			Self::Full => {
				(StatusCode::INSUFFICIENT_STORAGE, "Storage limit reached").into_response()
			}
			Self::Busy => (StatusCode::SERVICE_UNAVAILABLE, "Too many transfers").into_response(),
			Self::Io(err) => {
				eprintln!("Storage error: {err}");
				(StatusCode::INTERNAL_SERVER_ERROR, "Failed to store data").into_response()
			}
		}
	}
}

async fn size(
	State(store): State<Arc<Store>>,
	Path((token, id)): Path<(String, String)>,
) -> Response {
	if !store.authorized(&token) {
		return StatusCode::UNAUTHORIZED.into_response();
	}
	match store.get(&id) {
		Some(transfer) => Json(json!({ "size": transfer.size.to_string() })).into_response(),
		None => (StatusCode::NOT_FOUND, "Size not found").into_response(),
	}
}

async fn read(
	State(store): State<Arc<Store>>,
	Path((token, id)): Path<(String, String)>,
	headers: HeaderMap,
) -> Response {
	if !store.authorized(&token) {
		return (StatusCode::UNAUTHORIZED, "Invalid Request Parameters").into_response();
	}
	let Some(transfer) = store.get(&id) else {
		return StatusCode::NOT_FOUND.into_response();
	};
	let size = transfer.size;
	let mut response = Response::builder()
		.header(header::CONTENT_TYPE, "application/octet-stream")
		.header(header::ACCEPT_RANGES, "bytes");
	let range = if let Some(value) = headers.get(header::RANGE) {
		let Some(range) = value.to_str().ok().and_then(|s| parse_range(s, size)) else {
			return (
				StatusCode::RANGE_NOT_SATISFIABLE,
				[(header::CONTENT_RANGE, format!("bytes */{size}"))],
			)
				.into_response();
		};
		response = response.status(StatusCode::PARTIAL_CONTENT).header(
			header::CONTENT_RANGE,
			format!("bytes {}-{}/{size}", range.start, range.end - 1),
		);
		range
	} else {
		0..size
	};
	let length = range.len();
	match store.download(transfer, range) {
		Ok(body) => response
			.header(header::CONTENT_LENGTH, length)
			.body(body)
			.unwrap(),
		Err(err) => err.into_response(),
	}
}

// HTTP range ends are inclusive. Like the v1 service, serve only the first requested range.
fn parse_range(header: &str, size: usize) -> Option<Range<usize>> {
	let (unit, ranges) = header.split_once('=')?;
	if !unit.eq_ignore_ascii_case("bytes") || size == 0 {
		return None;
	}
	let (start, end) = ranges.split(',').next()?.trim().split_once('-')?;
	let number = |s: &str| {
		s.bytes()
			.all(|b| b.is_ascii_digit())
			.then(|| s.parse::<usize>().ok())
			.flatten()
	};
	if start.is_empty() {
		let len = number(end)?;
		return (len > 0).then(|| size.saturating_sub(len)..size);
	}
	let start = number(start)?;
	let end = if end.is_empty() {
		size
	} else {
		number(end)?.saturating_add(1).min(size)
	};
	(start < end).then_some(start..end)
}
