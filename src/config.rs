use std::{
	env,
	net::{IpAddr, SocketAddr},
	path::PathBuf,
	time::Duration,
};

use tokio::sync::Semaphore;

#[derive(Debug, PartialEq)]
pub enum Mode {
	Disk,
	Hybrid,
}

pub struct Config {
	pub listen: SocketAddr,
	pub allowed_ips: Vec<IpAddr>,
	pub mode: Mode,
	pub data_dir: PathBuf,
	pub expiration: Duration,
	pub token_expiration: Duration,
	pub cleanup_interval: Duration,
	pub upload_timeout: Duration,
	pub max_data_bytes: usize,
	pub max_disk_bytes: usize,
	pub max_memory_bytes: usize,
	pub memory_threshold: usize,
	pub max_files: usize,
	pub max_uploads: usize,
	pub max_downloads: usize,
	pub buffer_bytes: usize,
}

impl Config {
	pub fn from_env() -> Result<Self, String> {
		Self::parse(|name| env::var(name).ok())
	}

	pub fn parse(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
		let value = |key: &str, default: &str| get(key).unwrap_or_else(|| default.to_owned());
		let positive = |key: &str, default: usize| {
			value(key, &default.to_string())
				.parse::<usize>()
				.ok()
				.filter(|n| (1..=Semaphore::MAX_PERMITS).contains(n))
				.ok_or_else(|| format!("{key} must be a positive integer within platform limits"))
		};
		let seconds = |key, default| {
			let secs = u32::try_from(positive(key, default)?)
				.map_err(|_| format!("{key} is too large"))?;
			Ok::<_, String>(Duration::from_secs(secs.into()))
		};
		let host = value("API_HOST", "0.0.0.0")
			.parse()
			.map_err(|_| "API_HOST must be an IP address")?;
		let port = value("API_PORT", "3000")
			.parse()
			.map_err(|_| "API_PORT must be a port number")?;
		let allowed_ips = value("GM_EXPRESS_ALLOWED_IPS", "194.147.90.27")
			.split(',')
			.map(|s| {
				s.trim()
					.parse::<IpAddr>()
					.map(|ip| ip.to_canonical())
					.map_err(|_| "GM_EXPRESS_ALLOWED_IPS must be a comma-separated list of IPs")
			})
			.collect::<Result<_, _>>()?;
		let mode = match value("GM_EXPRESS_STORAGE", "disk").as_str() {
			"disk" => Mode::Disk,
			"hybrid" => Mode::Hybrid,
			_ => return Err("GM_EXPRESS_STORAGE must be disk or hybrid".into()),
		};
		let max_data_bytes = positive("GM_EXPRESS_MAX_DATA_BYTES", 24 * 1024 * 1024)?;
		if max_data_bytes > u32::MAX as usize {
			return Err("GM_EXPRESS_MAX_DATA_BYTES exceeds 4294967295".into());
		}
		let buffer_bytes = positive("GM_EXPRESS_BUFFER_BYTES", 64 * 1024)?;
		if buffer_bytes > 1024 * 1024 {
			return Err("GM_EXPRESS_BUFFER_BYTES exceeds 1 MiB".into());
		}
		Ok(Self {
			listen: SocketAddr::new(host, port),
			allowed_ips,
			mode,
			data_dir: value("GM_EXPRESS_DATA_DIR", "data").into(),
			expiration: seconds("GM_EXPRESS_EXPIRATION", 300)?,
			token_expiration: seconds("GM_EXPRESS_TOKEN_EXPIRATION", 86400)?,
			cleanup_interval: seconds("GM_EXPRESS_CLEANUP_INTERVAL", 30)?,
			upload_timeout: seconds("GM_EXPRESS_UPLOAD_TIMEOUT", 300)?,
			max_data_bytes,
			max_disk_bytes: positive("GM_EXPRESS_MAX_DISK_BYTES", 5 * 1024 * 1024 * 1024)?,
			max_memory_bytes: positive("GM_EXPRESS_MAX_MEMORY_BYTES", 64 * 1024 * 1024)?,
			memory_threshold: positive("GM_EXPRESS_MEMORY_THRESHOLD", 256 * 1024)?,
			max_files: positive("GM_EXPRESS_MAX_FILES", 4096)?,
			max_uploads: positive("GM_EXPRESS_MAX_UPLOADS", 32)?,
			max_downloads: positive("GM_EXPRESS_MAX_DOWNLOADS", 128)?,
			buffer_bytes,
		})
	}
}
