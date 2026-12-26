use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
	Router,
	body::{Body, Bytes, to_bytes},
	extract::ConnectInfo,
	http::{Request, header, request::Builder},
	response::Response,
};
use futures_util::stream;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{advance, pause};
use tower::ServiceExt;
use uuid::Uuid;

use crate::{
	config::{Config, Mode},
	http,
	storage::Store,
};

const GAME_SERVER: &str = "194.147.90.27:38001";

struct App {
	router: Router,
	store: Arc<Store>,
	_dir: TempDir,
}

impl App {
	fn new(configure: impl FnOnce(&mut Config)) -> Self {
		let dir = tempfile::tempdir().unwrap();
		let mut config = Config::parse(|_| None).unwrap();
		config.data_dir = dir.path().to_path_buf();
		configure(&mut config);
		let store = Store::new(config).unwrap();
		Self {
			router: http::router(store.clone()),
			store,
			_dir: dir,
		}
	}

	async fn send(&self, request: Builder, body: impl Into<Body>) -> Response {
		self.router
			.clone()
			.oneshot(request.body(body.into()).unwrap())
			.await
			.unwrap()
	}

	async fn get(&self, path: &str) -> Response {
		self.send(
			Request::get(path).extension(peer(GAME_SERVER)),
			Body::empty(),
		)
		.await
	}

	async fn put(&self, token: &str, data: &'static [u8]) -> String {
		let request =
			Request::post(format!("/v1/write/{token}")).header(header::CONTENT_LENGTH, data.len());
		let result = json_body(self.send(request, data).await).await;
		result["id"].as_str().unwrap().to_owned()
	}
}

fn peer(address: &str) -> ConnectInfo<SocketAddr> {
	ConnectInfo(address.parse().unwrap())
}

async fn bytes(response: Response) -> Bytes {
	to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
}

async fn json_body(response: Response) -> Value {
	assert_eq!(response.status(), 200);
	serde_json::from_slice(&bytes(response).await).unwrap()
}

#[test]
fn invalid_configuration_is_rejected() {
	for (key, value) in [
		("GM_EXPRESS_STORAGE", "unknown"),
		("GM_EXPRESS_ALLOWED_IPS", ""),
		("GM_EXPRESS_ALLOWED_IPS", "127.0.0.1,any"),
		("GM_EXPRESS_CLEANUP_INTERVAL", "0"),
		("GM_EXPRESS_BUFFER_BYTES", "-1"),
		("GM_EXPRESS_MAX_DATA_BYTES", "4294967296"),
	] {
		assert!(Config::parse(|name| (name == key).then(|| value.to_owned())).is_err());
	}
}

#[tokio::test]
async fn only_the_socket_peer_can_register_or_query_stats() {
	let app = App::new(|_| {});
	for path in ["/v1/register", "/v1/stats"] {
		let request = Request::get(path)
			.extension(peer("192.0.2.1:8000"))
			.header("X-Forwarded-For", "194.147.90.27");
		assert_eq!(app.send(request, Body::empty()).await.status(), 403);
	}
	for path in ["/v1/read/bad/id", "/v1/size/bad/id"] {
		assert_eq!(app.get(path).await.status(), 401);
	}
	assert_eq!(
		app.send(Request::post("/v1/write/bad"), "x").await.status(),
		401
	);
	assert_eq!(app.get("/").await.status(), 302);
	assert_eq!(app.get("/v2/revision").await.status(), 406);
	assert_eq!(
		json_body(app.get("/v1/revision").await).await,
		json!({"revision": 1})
	);
}

#[tokio::test]
async fn server_and_client_can_exchange_binary_messages_in_both_directions() {
	let app = App::new(|_| {});
	let register = app.get("/v1/register").await;
	assert_eq!(register.headers()[header::CACHE_CONTROL], "no-store");
	let pair = json_body(register).await;
	assert_eq!(pair["expiration"], 300);
	let server = pair["server"].as_str().unwrap();
	let client = pair["client"].as_str().unwrap();
	assert_ne!(server, client);
	for (from, to) in [(server, client), (client, server)] {
		let id = app.put(from, b"\x00\xffHello\0").await;
		assert!(Uuid::parse_str(&id).is_ok());
		let size = app.get(&format!("/v1/size/{to}/{id}")).await;
		assert_eq!(json_body(size).await, json!({ "size": "8" }));
		let data = app.get(&format!("/v1/read/{to}/{id}")).await;
		assert_eq!(data.status(), 200);
		assert_eq!(
			data.headers()[header::CONTENT_TYPE],
			"application/octet-stream"
		);
		assert_eq!(data.headers()[header::CONTENT_LENGTH], "8");
		assert_eq!(bytes(data).await, b"\x00\xffHello\0"[..]);
	}
	let stats = json_body(app.get("/v1/stats").await).await;
	assert_eq!(stats["tokens"], 2);
	assert_eq!(stats["disk_bytes"], 16);
	assert_eq!(stats["memory_bytes"], 0);
	assert_eq!(stats["sent_bytes"], 16);
	assert_eq!(stats["received_bytes"], 16);
}

#[tokio::test]
async fn ranges_are_inclusive_and_concurrent_reads_have_independent_offsets() {
	let app = App::new(|c| c.buffer_bytes = 2);
	let (token, _) = app.store.register();
	let id = app.put(&token.to_string(), b"0123456789").await;
	let path = format!("/v1/read/{token}/{id}");
	let read = |range: &'static str| {
		app.send(
			Request::get(&path).header(header::RANGE, range),
			Body::empty(),
		)
	};
	let first = read("bytes=1-7").await;
	let second = read("bytes=4-").await;
	assert_eq!(first.status(), 206);
	assert_eq!(first.headers()[header::CONTENT_RANGE], "bytes 1-7/10");
	assert_eq!(first.headers()[header::CONTENT_LENGTH], "7");
	let (a, b) = tokio::join!(bytes(first), bytes(second));
	assert_eq!(a, "1234567");
	assert_eq!(b, "456789");
	assert_eq!(bytes(read("bytes=-3").await).await, "789");
	assert_eq!(bytes(read("bytes=8-50").await).await, "89");
	assert_eq!(bytes(read("bytes=0-0,4-6").await).await, "0");
	for invalid in ["bytes=10-", "bytes=-0", "bytes=-", "bytes=7-2", "bytes=bad"] {
		let response = read(invalid).await;
		assert_eq!(response.status(), 416);
		assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */10");
	}
}

#[tokio::test]
async fn failed_and_chunked_uploads_cannot_exceed_or_leak_quota() {
	let app = App::new(|c| {
		c.max_data_bytes = 6;
		c.max_disk_bytes = 5;
		c.max_files = 1;
		c.buffer_bytes = 2;
	});
	let (token, _) = app.store.register();
	let post = || Request::post(format!("/v1/write/{token}"));
	let chunks =
		|last: io::Result<&'static str>| Body::from_stream(stream::iter([Ok("abc"), last]));
	let declared = post().header(header::CONTENT_LENGTH, "7");
	assert_eq!(app.send(declared, Body::empty()).await.status(), 413);
	assert_eq!(app.send(post(), chunks(Ok("defg"))).await.status(), 413);
	assert_eq!(app.send(post(), chunks(Ok("def"))).await.status(), 507);
	let broken = chunks(Err(io::ErrorKind::ConnectionReset.into()));
	assert_eq!(app.send(post(), broken).await.status(), 400);
	assert_eq!(app.store.stats().await["disk_bytes"], 0);
	let result = json_body(app.send(post(), chunks(Ok("de"))).await).await;
	let id = result["id"].as_str().unwrap();
	assert_eq!(
		bytes(app.get(&format!("/v1/read/{token}/{id}")).await).await,
		"abcde"
	);
	assert_eq!(app.send(post(), Body::empty()).await.status(), 507);
}

#[tokio::test]
async fn hybrid_mode_falls_back_to_disk_when_memory_is_full() {
	let app = App::new(|c| {
		c.mode = Mode::Hybrid;
		c.memory_threshold = 3;
		c.max_memory_bytes = 4;
	});
	let token = app.store.register().0.to_string();
	let id = app.put(&token, b"abc").await;
	app.put(&token, b"de").await;
	app.put(&token, b"longer").await;
	let stats = app.store.stats().await;
	assert_eq!(stats["memory_bytes"], 3);
	assert_eq!(stats["disk_bytes"], 8);
	assert_eq!(
		bytes(app.get(&format!("/v1/read/{token}/{id}")).await).await,
		"abc"
	);
}

#[tokio::test]
async fn expiry_blocks_new_reads_but_keeps_live_downloads_and_their_quota() {
	let app = App::new(|c| {
		c.max_downloads = 1;
		c.expiration = Duration::from_secs(10);
		c.token_expiration = Duration::from_secs(20);
	});
	let token = app.store.register().0.to_string();
	let id = app.put(&token, b"hello").await;
	let read = format!("/v1/read/{token}/{id}");
	let size = format!("/v1/size/{token}/{id}");
	let download = app.get(&read).await;
	assert_eq!(app.get(&read).await.status(), 503);
	pause();
	advance(Duration::from_secs(10)).await;
	assert_eq!(app.get(&read).await.status(), 404);
	assert_eq!(app.get(&size).await.status(), 404);
	app.store.cleanup();
	assert_eq!(app.store.stats().await["disk_bytes"], 5);
	assert_eq!(bytes(download).await, "hello");
	assert_eq!(app.store.stats().await["disk_bytes"], 0);
	advance(Duration::from_secs(10)).await;
	assert_eq!(app.get(&read).await.status(), 401);
	assert_eq!(app.store.stats().await["tokens"], 0);
}

#[tokio::test]
async fn in_progress_upload_reserves_quota_and_cancellation_releases_it() {
	let app = App::new(|c| c.max_disk_bytes = 5);
	let token = app.store.register().0.to_string();
	let post = || Request::post(format!("/v1/write/{token}")).header(header::CONTENT_LENGTH, "5");
	let (started, ready) = tokio::sync::oneshot::channel();
	let stalled = Body::from_stream(stream::once(async move {
		started.send(()).unwrap();
		std::future::pending::<io::Result<Bytes>>().await
	}));
	let request = post().body(stalled).unwrap();
	let running = tokio::spawn(app.router.clone().oneshot(request));
	ready.await.unwrap();
	assert_eq!(app.send(post(), "hello").await.status(), 507);
	running.abort();
	assert!(running.await.unwrap_err().is_cancelled());
	assert_eq!(app.store.stats().await["active_uploads"], 0);
	assert_eq!(app.send(post(), "hello").await.status(), 200);
}
