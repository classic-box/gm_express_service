mod config;
mod http;
mod storage;

#[cfg(test)]
mod tests;

use std::net::SocketAddr;

use tokio::net::TcpListener;

use config::Config;
use storage::Store;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	let config = Config::from_env()?;
	let listener = TcpListener::bind(config.listen).await?;
	let store = Store::new(config)?;
	store.start_cleanup();
	eprintln!(
		"gm_express listening on {}, storage: {:?} ({})",
		listener.local_addr()?,
		store.config.mode,
		store.config.data_dir.display()
	);
	axum::serve(
		listener,
		http::router(store).into_make_service_with_connect_info::<SocketAddr>(),
	)
	.await?;
	Ok(())
}
