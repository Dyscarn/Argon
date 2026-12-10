use std::{
	fs,
	io::{Error, Result},
	path::{Path, PathBuf},
};

use super::{VfsBackend, VfsEvent};
use crate::config::Config;

use crossbeam_channel::Receiver;

pub struct StdBackend;

impl StdBackend {
	pub fn new() -> Self {
		Self
	}
}

impl VfsBackend for StdBackend {
	fn read(&self, path: &Path) -> Result<Vec<u8>> {
		fs::read(path)
	}

	fn read_to_string(&self, path: &Path) -> Result<String> {
		let contents = fs::read_to_string(path)?;

		if Config::new().ignore_line_endings && contents.contains('\r') {
			return Ok(contents.replace("\r\n", "\n").replace("\r", "\n"));
		}

		Ok(contents)
	}

	fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
		let mut paths = Vec::new();

		for entry in fs::read_dir(path)? {
			paths.push(entry?.path());
		}

		Ok(paths)
	}

	fn write(&mut self, path: &Path, contents: &[u8]) -> Result<()> {
		fs::write(path, contents)
	}

	fn create_dir(&mut self, path: &Path) -> Result<()> {
		fs::create_dir_all(path)
	}

	fn rename(&mut self, from: &Path, to: &Path) -> Result<()> {
		fs::rename(from, to)
	}

	fn remove(&mut self, path: &Path) -> Result<()> {
		if Config::new().move_to_bin {
			trash::delete(path).map_err(Error::other)
		} else if path.is_dir() {
			fs::remove_dir_all(path)
		} else {
			fs::remove_file(path)
		}
	}

	fn exists(&self, path: &Path) -> bool {
		path.exists()
	}

	fn is_dir(&self, path: &Path) -> bool {
		path.is_dir()
	}

	fn is_file(&self, path: &Path) -> bool {
		path.is_file()
	}

	fn watch(&mut self, _path: &Path, _recursive: bool) -> Result<()> {
		Ok(())
	}

	fn unwatch(&mut self, _path: &Path) -> Result<()> {
		Ok(())
	}

	fn pause(&mut self) {}

	fn resume(&mut self) {}

	fn receiver(&self) -> Receiver<VfsEvent> {
		// Never called: Vfs::receiver() locks the watch mutex, not io.
		let (tx, rx) = crossbeam_channel::unbounded();
		drop(tx);
		rx
	}
}
