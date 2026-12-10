use anyhow::Result;
use colored::Colorize;
use crossbeam_channel::{select, Sender};
use log::{debug, error, info, trace, warn};
use serde::Deserialize;
use std::{
	collections::HashMap,
	path::PathBuf,
	sync::{Arc, Mutex},
	thread::Builder,
};

use super::{changes::Changes, queue::Queue, tree::Tree};
use crate::{
	argon_error,
	config::Config,
	constants::BLACKLISTED_PATHS,
	lock, logger,
	project::{Project, ProjectDetails},
	server, stats,
	vfs::{Vfs, VfsEvent},
};

pub mod read;
pub mod write;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteRequest {
	pub changes: Changes,
	pub client_id: u32,
}

pub struct Processor {
	writer: Sender<WriteRequest>,
}

impl Processor {
	pub fn new(queue: Arc<Queue>, tree: Arc<Mutex<Tree>>, vfs: Arc<Vfs>, project: Arc<Mutex<Project>>) -> Self {
		let handler = Arc::new(Handler {
			queue,
			tree,
			vfs: vfs.clone(),
			project,
		});

		let handler = handler.clone();
		let (sender, receiver) = crossbeam_channel::unbounded();

		Builder::new()
			.name("processor".into())
			.spawn(move || -> Result<()> {
				let vfs_receiver = vfs.receiver();
				let client_receiver = receiver;

				loop {
					select! {
						recv(vfs_receiver) -> event => {
							// Drain all pending VFS events and process them as a batch,
							// deduping by path so each unique path is resynced once.
							let mut events = vec![event?];
							while let Ok(event) = vfs_receiver.try_recv() {
								events.push(event);
							}

							handler.on_vfs_batch(events)?;
						}
						recv(client_receiver) -> request => {
							vfs.pause();
							handler.on_client_event(request?);
							vfs.resume();
						}
					}
				}
			})
			.unwrap();

		Self { writer: sender }
	}

	pub fn write(&self, request: WriteRequest) {
		self.writer.send(request).unwrap();
	}
}

struct Handler {
	queue: Arc<Queue>,
	tree: Arc<Mutex<Tree>>,
	vfs: Arc<Vfs>,
	project: Arc<Mutex<Project>>,
}

impl Handler {
	#[profiling::function]
	fn on_vfs_batch(&self, events: Vec<VfsEvent>) -> Result<()> {
		profiling::start_frame!();

		trace!("Received VFS batch: {} events", events.len());

		// Dedupe by path, keeping the last event per path so each unique
		// path is resynced exactly once regardless of how many fs events
		// it produced.
		let mut by_path: HashMap<PathBuf, VfsEvent> = HashMap::with_capacity(events.len());
		for event in events {
			let path = event.path().to_owned();
			by_path.insert(path, event);
		}

		let project_path = {
			let project = lock!(self.project);
			project.path.clone()
		};

		let mut tree = lock!(self.tree);
		let mut all_changes = Changes::new();

		for (path, _event) in &by_path {
			if BLACKLISTED_PATHS.iter().any(|blacklisted| path.ends_with(blacklisted)) {
				trace!("Processing of {path:?} aborted: blacklisted");
				continue;
			}

			let ids = {
				let mut current_path = path.to_owned();

				loop {
					if let Some(ids) = tree.get_ids(&current_path) {
						break ids.to_owned();
					}

					match current_path.parent() {
						Some(parent) => current_path = parent.to_owned(),
						None => {
							trace!("No ID found for path {path:?}");
							continue;
						}
					}
				}
			};

			for id in ids {
				if let Some(processed) = read::process_changes(id, &mut tree, &self.vfs) {
					all_changes.extend(processed);
				}
			}
		}

		if !all_changes.is_empty() {
			stats::files_synced(all_changes.total() as u32);

			drop(tree);

			let total = all_changes.total();
			let result = self.queue.push(server::SyncChanges(all_changes), None);

			match result {
				Ok(()) => trace!("Added {} changes to the queue", total),
				Err(err) => {
					error!("Failed to add changes to the queue: {err}");
				}
			}
		} else {
			drop(tree);
			trace!("No changes detected when processing VFS batch");
		}

		// Project file handling (rare path)
		if let Some(event) = by_path.get(&project_path) {
			let mut project = lock!(self.project);
			let tree = lock!(self.tree);

			match event {
				VfsEvent::Write(_) => {
					debug!("Project file was modified. Reloading project..");

					let old_details = ProjectDetails::from_project(&project, &tree);

					match project.reload() {
						Ok(project) => {
							info!("Project reloaded");

							let details = ProjectDetails::from_project(project, &tree);

							if details != old_details {
								match self.queue.push(server::SyncDetails(details), None) {
									Ok(()) => trace!("Project details synced"),
									Err(err) => warn!("Failed to sync project details: {err}"),
								}
							}
						}
						Err(err) => error!("Failed to reload project: {err}"),
					}
				}
				VfsEvent::Delete(_) => {
					argon_error!("Warning! Top level project file was deleted. This might cause unexpected behavior. Skipping processing of changes!");
				}
				_ => {}
			}
		}

		Ok(())
	}

	#[profiling::function]
	fn on_client_event(&self, request: WriteRequest) {
		profiling::start_frame!();

		let changes = request.changes;
		let client_id = request.client_id;

		trace!("Received client event: {:?} changes", changes.total());

		if changes.total() > Config::new().changes_threshold {
			let accept = logger::prompt(
				&format!(
					"You are about to apply {}, {} and {}. Do you want to continue?",
					format!("{} additions", changes.additions.len()).bold().green(),
					format!("{} updates", changes.updates.len()).bold().blue(),
					format!("{} removals", changes.removals.len()).bold().red(),
				),
				true,
			);

			if !accept {
				trace!(
					"Aborted applying client event! {} changes were not applied",
					changes.total()
				);

				match self.queue.disconnect("Client and server got out of sync!", client_id) {
					Ok(()) => trace!("Client {client_id} disconnected"),
					Err(err) => warn!("Failed to disconnect client: {err}"),
				}

				return;
			}
		}

		let mut tree = lock!(self.tree);

		let result = || -> Result<()> {
			for snapshot in changes.additions {
				write::apply_addition(snapshot, &mut tree, &self.vfs)?;
			}

			for snapshot in changes.updates {
				write::apply_update(snapshot, &mut tree, &self.vfs)?;
			}

			for id in changes.removals {
				write::apply_removal(id, &mut tree, &self.vfs)?;
			}

			Ok(())
		}();

		match result {
			Ok(()) => trace!("Changes applied successfully"),
			Err(err) => error!("Failed to apply changes: {err}"),
		}

		self.queue.push(server::SyncbackChanges(), Some(0)).ok();
	}
}
