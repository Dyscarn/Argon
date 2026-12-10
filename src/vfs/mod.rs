use crossbeam_channel::Receiver;
use std::{
	io::Result,
	path::{Path, PathBuf},
	sync::Mutex,
};

use self::{debouncer::VfsDebouncer, mem_backend::MemBackend, std_backend::StdBackend};
use crate::lock;

pub mod debouncer;
pub mod mem_backend;
pub mod std_backend;

/// Watch-related state, guarded separately from file I/O so that
/// `pause`/`resume`/`watch`/`unwatch` don't serialize behind `read`/`write`/etc.
pub struct WatchState {
	watching: bool,
	debouncer: VfsDebouncer,
	watched_paths: Vec<PathBuf>,
}

impl WatchState {
	pub fn new(watch: bool) -> Self {
		Self {
			watching: watch,
			debouncer: VfsDebouncer::new(),
			watched_paths: Vec::new(),
		}
	}

	pub fn watch(&mut self, path: &Path, recursive: bool) -> Result<()> {
		let path = path.to_owned();

		if !self.watching || self.watched_paths.iter().any(|p| path.starts_with(p)) {
			return Ok(());
		}

		self.debouncer.watch(&path, recursive)?;
		self.watched_paths.push(path);

		Ok(())
	}

	pub fn unwatch(&mut self, path: &Path) -> Result<()> {
		if !self.watching {
			return Ok(());
		}

		let path = path.to_owned();

		self.watched_paths.retain(|p| {
			let unwatch = p.starts_with(&path);

			if unwatch {
				self.debouncer.unwatch(p).ok();
			}

			!unwatch
		});

		Ok(())
	}

	pub fn pause(&mut self) {
		self.debouncer.pause()
	}

	pub fn resume(&mut self) {
		self.debouncer.resume()
	}

	pub fn receiver(&self) -> Receiver<VfsEvent> {
		self.debouncer.receiver()
	}
}

#[derive(Debug, Clone)]
pub enum VfsEvent {
	Create(PathBuf),
	Delete(PathBuf),
	Write(PathBuf),
}

pub trait VfsBackend: Send {
	fn read(&self, path: &Path) -> Result<Vec<u8>>;
	fn read_to_string(&self, path: &Path) -> Result<String>;
	fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>>;

	fn write(&mut self, path: &Path, contents: &[u8]) -> Result<()>;
	fn create_dir(&mut self, path: &Path) -> Result<()>;
	fn rename(&mut self, from: &Path, to: &Path) -> Result<()>;
	fn remove(&mut self, path: &Path) -> Result<()>;

	fn exists(&self, path: &Path) -> bool;
	fn is_dir(&self, path: &Path) -> bool;
	fn is_file(&self, path: &Path) -> bool;

	fn watch(&mut self, path: &Path, recursive: bool) -> Result<()>;
	fn unwatch(&mut self, path: &Path) -> Result<()>;
	fn pause(&mut self);
	fn resume(&mut self);

	fn receiver(&self) -> Receiver<VfsEvent>;
}

impl VfsEvent {
	pub fn path(&self) -> &Path {
		match self {
			VfsEvent::Create(path) | VfsEvent::Delete(path) | VfsEvent::Write(path) => path.as_ref(),
		}
	}
}

pub struct Vfs {
	io: Mutex<Box<dyn VfsBackend>>,
	watch: Mutex<WatchState>,
}

impl Vfs {
	pub fn new(watch: bool) -> Self {
		Self {
			io: Mutex::new(Box::new(StdBackend::new())),
			watch: Mutex::new(WatchState::new(watch)),
		}
	}

	pub fn new_virtual() -> Self {
		Self {
			io: Mutex::new(Box::new(MemBackend::new())),
			watch: Mutex::new(WatchState::new(false)),
		}
	}

	pub fn read(&self, path: &Path) -> Result<Vec<u8>> {
		lock!(self.io).read(path)
	}

	pub fn read_to_string(&self, path: &Path) -> Result<String> {
		lock!(self.io).read_to_string(path)
	}

	pub fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
		lock!(self.io).read_dir(path)
	}

	pub fn write(&self, path: &Path, contents: &[u8]) -> Result<()> {
		lock!(self.io).write(path, contents)
	}

	pub fn create_dir(&self, path: &Path) -> Result<()> {
		lock!(self.io).create_dir(path)
	}

	pub fn rename(&self, from: &Path, to: &Path) -> Result<()> {
		lock!(self.io).rename(from, to)
	}

	pub fn remove(&self, path: &Path) -> Result<()> {
		lock!(self.io).remove(path)?;

		// Unwatch under the watch lock so file removal doesn't block
		// on watch state and vice versa.
		lock!(self.watch).unwatch(path)?;

		Ok(())
	}

	pub fn exists(&self, path: &Path) -> bool {
		lock!(self.io).exists(path)
	}

	pub fn is_dir(&self, path: &Path) -> bool {
		lock!(self.io).is_dir(path)
	}

	pub fn is_file(&self, path: &Path) -> bool {
		lock!(self.io).is_file(path)
	}

	pub fn watch(&self, path: &Path, recursive: bool) -> Result<()> {
		lock!(self.watch).watch(path, recursive)
	}

	pub fn unwatch(&self, path: &Path) -> Result<()> {
		lock!(self.watch).unwatch(path)
	}

	pub fn pause(&self) {
		lock!(self.watch).pause()
	}

	pub fn resume(&self) {
		lock!(self.watch).resume()
	}

	pub fn receiver(&self) -> Receiver<VfsEvent> {
		lock!(self.watch).receiver()
	}
}
