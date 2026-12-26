use std::{
	collections::{HashMap, VecDeque},
	fs, io,
	ops::Range,
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering::Relaxed},
	},
};

use axum::body::{Body, Bytes};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::{
	io::{AsyncWriteExt, BufWriter},
	sync::{OwnedSemaphorePermit, Semaphore},
	task::spawn_blocking,
	time::{Instant, sleep},
};
use uuid::Uuid;

use crate::config::{Config, Mode};

const MAX_TOKEN_PAIRS: usize = 2048;

struct Registration {
	server: Uuid,
	client: Uuid,
	expires: Instant,
}

enum Content {
	Disk(Arc<fs::File>),
	Memory(Bytes),
}

pub struct Transfer {
	content: Content,
	pub size: usize,
	expires: Instant,
	// Keep space charged until the last reader releases the payload, even after expiry.
	_space: OwnedSemaphorePermit,
	_slot: OwnedSemaphorePermit,
}

pub enum Error {
	TooLarge(usize),
	BadBody,
	Full,
	Busy,
	Io(io::Error),
}

impl From<io::Error> for Error {
	fn from(err: io::Error) -> Self {
		match err.kind() {
			io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::Full,
			_ => Self::Io(err),
		}
	}
}

pub struct Store {
	pub config: Config,
	registrations: Mutex<VecDeque<Registration>>,
	transfers: Mutex<HashMap<Uuid, Arc<Transfer>>>,
	slots: Arc<Semaphore>,
	disk: Arc<Semaphore>,
	memory: Arc<Semaphore>,
	uploads: Arc<Semaphore>,
	downloads: Arc<Semaphore>,
	received: AtomicU64,
	sent: AtomicU64,
}

impl Store {
	pub fn new(config: Config) -> io::Result<Arc<Self>> {
		fs::create_dir_all(&config.data_dir)?;
		// Check the mount and permissions before accepting traffic.
		tempfile::tempfile_in(&config.data_dir)?;
		Ok(Arc::new(Self {
			registrations: Mutex::default(),
			transfers: Mutex::default(),
			slots: Arc::new(Semaphore::new(config.max_files)),
			disk: Arc::new(Semaphore::new(config.max_disk_bytes)),
			memory: Arc::new(Semaphore::new(config.max_memory_bytes)),
			uploads: Arc::new(Semaphore::new(config.max_uploads)),
			downloads: Arc::new(Semaphore::new(config.max_downloads)),
			received: AtomicU64::default(),
			sent: AtomicU64::default(),
			config,
		}))
	}

	pub fn register(&self) -> (Uuid, Uuid) {
		let server = Uuid::new_v4();
		let client = Uuid::new_v4();
		let mut registrations = self.registrations.lock().unwrap();
		if registrations.len() == MAX_TOKEN_PAIRS {
			registrations.pop_front();
		}
		registrations.push_back(Registration {
			server,
			client,
			expires: Instant::now() + self.config.token_expiration,
		});
		(server, client)
	}

	pub fn authorized(&self, token: &str) -> bool {
		let Ok(token) = Uuid::parse_str(token) else {
			return false;
		};
		let now = Instant::now();
		self.registrations
			.lock()
			.unwrap()
			.iter()
			.rev()
			.any(|r| r.expires > now && (r.server == token || r.client == token))
	}

	pub fn get(&self, id: &str) -> Option<Arc<Transfer>> {
		let id = Uuid::parse_str(id).ok()?;
		self.transfers
			.lock()
			.unwrap()
			.get(&id)
			.filter(|t| t.expires > Instant::now())
			.cloned()
	}

	pub fn start_cleanup(self: &Arc<Self>) {
		let store = Arc::downgrade(self);
		let interval = self.config.cleanup_interval;
		tokio::spawn(async move {
			loop {
				sleep(interval).await;
				let Some(store) = store.upgrade() else { break };
				// Closing many expired files can take time on a busy volume.
				spawn_blocking(move || store.cleanup())
					.await
					.expect("cleanup failed");
			}
		});
	}

	pub fn cleanup(&self) {
		let now = Instant::now();
		self.registrations
			.lock()
			.unwrap()
			.retain(|r| r.expires > now);
		let expired: Vec<_> = self
			.transfers
			.lock()
			.unwrap()
			.extract_if(|_, t| t.expires <= now)
			.collect();
		drop(expired);
	}

	fn reserve_disk(&self, size: usize) -> Result<OwnedSemaphorePermit, Error> {
		// Both the announced and actual size are checked against the u32 upload limit.
		self.disk
			.clone()
			.try_acquire_many_owned(size as u32)
			.map_err(|_| Error::Full)
	}

	pub async fn save(&self, body: Body, length: Option<u64>) -> Result<Uuid, Error> {
		let max = self.config.max_data_bytes;
		if length.is_some_and(|n| n > max as u64) {
			return Err(Error::TooLarge(max));
		}
		let _upload = self
			.uploads
			.clone()
			.try_acquire_owned()
			.map_err(|_| Error::Busy)?;
		let slot = self
			.slots
			.clone()
			.try_acquire_owned()
			.map_err(|_| Error::Full)?;
		let length = length.map(|n| n as usize);
		let memory = length
			.filter(|&n| self.config.mode == Mode::Hybrid && n <= self.config.memory_threshold)
			.and_then(|n| self.memory.clone().try_acquire_many_owned(n as u32).ok());

		// Anonymous files are automatically unlinked, including on disconnect or process exit.
		let mut bytes = Vec::new();
		let (mut space, mut writer) = if let Some(space) = memory {
			bytes.reserve_exact(space.num_permits());
			(space, None)
		} else {
			let space = self.reserve_disk(length.unwrap_or(0))?;
			let dir = self.config.data_dir.clone();
			let file = spawn_blocking(move || tempfile::tempfile_in(dir))
				.await
				.map_err(io::Error::other)??;
			let mut file = tokio::fs::File::from_std(file);
			file.set_max_buf_size(self.config.buffer_bytes);
			(
				space,
				Some(BufWriter::with_capacity(self.config.buffer_bytes, file)),
			)
		};

		let mut chunks = body.into_data_stream();
		let mut size = 0usize;
		while let Some(chunk) = chunks.next().await {
			let chunk = chunk.map_err(|_| Error::BadBody)?;
			self.received.fetch_add(chunk.len() as u64, Relaxed);
			size = size.checked_add(chunk.len()).ok_or(Error::TooLarge(max))?;
			if size > max {
				return Err(Error::TooLarge(max));
			}
			if length.is_some_and(|n| size > n) {
				return Err(Error::BadBody);
			}
			if let Some(file) = &mut writer {
				// For chunked uploads, reserve each chunk before writing it.
				if length.is_none() {
					space.merge(self.reserve_disk(chunk.len())?);
				}
				file.write_all(&chunk).await?;
			} else {
				bytes.extend_from_slice(&chunk);
			}
		}
		if length.is_some_and(|n| size != n) {
			return Err(Error::BadBody);
		}
		let content = if let Some(mut writer) = writer {
			writer.flush().await?;
			Content::Disk(Arc::new(writer.into_inner().into_std().await))
		} else {
			Content::Memory(bytes.into())
		};
		let id = Uuid::new_v4();
		let transfer = Transfer {
			content,
			size,
			expires: Instant::now() + self.config.expiration,
			_space: space,
			_slot: slot,
		};
		self.transfers
			.lock()
			.unwrap()
			.insert(id, Arc::new(transfer));
		Ok(id)
	}

	pub fn download(
		self: &Arc<Self>,
		transfer: Arc<Transfer>,
		range: Range<usize>,
	) -> Result<Body, Error> {
		let permit = self
			.downloads
			.clone()
			.try_acquire_owned()
			.map_err(|_| Error::Busy)?;
		let state = (self.clone(), transfer, range, permit);
		Ok(Body::from_stream(stream::try_unfold(
			state,
			|(store, transfer, mut range, permit)| async move {
				if range.is_empty() {
					return Ok::<_, io::Error>(None);
				}
				let block = range.start..range.end.min(range.start + store.config.buffer_bytes);
				range.start = block.end;
				let bytes = match &transfer.content {
					Content::Memory(bytes) => bytes.slice(block),
					Content::Disk(file) => {
						let file = file.clone();
						spawn_blocking(move || read_block(&file, block)).await??
					}
				};
				store.sent.fetch_add(bytes.len() as u64, Relaxed);
				Ok(Some((bytes, (store, transfer, range, permit))))
			},
		)))
	}

	pub async fn stats(&self) -> Value {
		let status = tokio::fs::read_to_string("/proc/self/status")
			.await
			.unwrap_or_default();
		let memory_bytes = |field: &str| {
			let line = status.lines().find(|line| line.starts_with(field))?;
			let kib = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
			Some(kib * 1024)
		};
		let now = Instant::now();
		let tokens = self
			.registrations
			.lock()
			.unwrap()
			.iter()
			.filter(|r| r.expires > now)
			.count() * 2;
		let transfers = self
			.transfers
			.lock()
			.unwrap()
			.values()
			.filter(|t| t.expires > now)
			.count();
		json!({
			"transfers": transfers,
			"tokens": tokens,
			"disk_bytes": self.config.max_disk_bytes - self.disk.available_permits(),
			"memory_bytes": self.config.max_memory_bytes - self.memory.available_permits(),
			"active_uploads": self.config.max_uploads - self.uploads.available_permits(),
			"active_downloads": self.config.max_downloads - self.downloads.available_permits(),
			"received_bytes": self.received.load(Relaxed),
			"sent_bytes": self.sent.load(Relaxed),
			"rss_bytes": memory_bytes("VmRSS:"),
			"peak_rss_bytes": memory_bytes("VmHWM:"),
		})
	}
}

// Each request has its own offset. Cloning the file handle and seeking would share a cursor.
fn read_block(file: &fs::File, range: Range<usize>) -> io::Result<Bytes> {
	let mut buf = vec![0; range.len()];
	#[cfg(unix)]
	std::os::unix::fs::FileExt::read_exact_at(file, &mut buf, range.start as u64)?;
	#[cfg(windows)]
	{
		use std::os::windows::fs::FileExt;
		let mut offset = 0;
		while offset < buf.len() {
			let n = file.seek_read(&mut buf[offset..], (range.start + offset) as u64)?;
			if n == 0 {
				return Err(io::ErrorKind::UnexpectedEof.into());
			}
			offset += n;
		}
	}
	Ok(buf.into())
}
