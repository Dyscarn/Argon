use anyhow::{anyhow, Context as AnyhowContext, Result};
use log::{error, trace, warn};
use path_clean::PathClean;
use rbx_dom_weak::{types::Ref, HashMapExt, Instance, InstanceBuilder, Ustr, UstrMap, WeakDom};
use std::path::{Path, PathBuf};

use crate::{
	config::Config,
	core::{
		helpers::syncback::{rename_path, serialize_properties, validate_properties, verify_name, verify_path},
		meta::{Meta, NodePath, Source, SourceEntry, SourceKind},
		snapshot::{AddedSnapshot, Snapshot, UpdatedSnapshot},
		tree::Tree,
	},
	ext::PathExt,
	middleware::{
		data::{self, write_original_name},
		dir, rbxm, Middleware,
	},
	project::{Project, ProjectNode},
	vfs::Vfs,
	Properties,
};

macro_rules! filter_warn {
	($id:expr) => {
		warn!("Instance {} does not pass syncback filter! Skipping..", $id);
	};
	($id:expr, $path:expr) => {
		warn!(
			"Path: {} (source of instance: {}) does not pass syncback filter! Skipping..",
			$path.display(),
			$id
		);
	};
}

/// Walk up from `id` (inclusive) to find the nearest ancestor whose source is a
/// `.rbxm` or `.rbxmx` file. Returns the root instance ref and the file path.
/// Returns `None` when the instance is not part of a model-file subtree.
fn find_rbxm_root(id: Ref, tree: &Tree) -> Option<(Ref, PathBuf)> {
	let root_ref = tree.root_ref();
	let mut current = id;

	loop {
		if let Some(meta) = tree.get_meta(current) {
			if let SourceKind::Path(path) = meta.source.get() {
				if matches!(
					path.extension().and_then(|ext| ext.to_str()),
					Some("rbxm" | "rbxmx")
				) {
					return Some((current, path.to_owned()));
				}
				// Hit a source backed by a different file type: stop searching.
				return None;
			}
		}

		if current == root_ref {
			break;
		}

		let parent = tree.get_instance(current)?.parent();
		if parent == Ref::none() || parent == current {
			break;
		}
		current = parent;
	}

	None
}

/// Recursively insert a snapshot tree into the DOM, preserving each snapshot's
/// `id` as the instance referent so client IDs keep matching server IDs.
fn insert_snapshot_dom_with_refs(snapshot: &Snapshot, parent: Ref, tree: &mut Tree) {
	tree.insert_instance_with_ref(snapshot.clone(), parent);

	let id = snapshot.id;
	for child in snapshot.children.iter() {
		insert_snapshot_dom_with_refs(child, id, tree);
	}
}

/// Re-serialize the subtree rooted at `root_ref` back into its model file.
fn write_rbxm_subtree(tree: &Tree, vfs: &Vfs, root_ref: Ref, path: &Path) -> Result<()> {
	match path.extension().and_then(|ext| ext.to_str()) {
		Some("rbxmx") => rbxm::write_rbxmx(tree.inner(), root_ref, path, vfs),
		_ => rbxm::write_rbxm(tree.inner(), root_ref, path, vfs),
	}
}

#[allow(clippy::useless_conversion)]
pub fn apply_addition(snapshot: AddedSnapshot, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
	trace!("Adding {:?} with parent {:?}", snapshot.id, snapshot.parent);

	if !tree.exists(snapshot.parent) {
		warn!(
			"Attempted to add instance: {:?} whose parent doesn't exist: {:?}",
			snapshot.id, snapshot.parent
		);
		return Ok(());
	}

	let parent_id = snapshot.parent;
	let mut snapshot = Snapshot::from(snapshot);
	let mut parent_meta = tree.get_meta(parent_id).unwrap().clone();
	let filter = parent_meta.context.syncback_filter();

	if filter.matches_name(&snapshot.name) || filter.matches_class(&snapshot.class) {
		filter_warn!(snapshot.id);
		return Ok(());
	}

	snapshot.properties = validate_properties(snapshot.properties, filter);

	// If the parent lives inside a `.rbxm` file, insert the new instance into
	// that file's subtree and write the file back instead of creating loose
	// files on disk.
	if let Some((root_ref, rbxm_path)) = find_rbxm_root(parent_id, tree) {
		let node = Snapshot::from(snapshot.clone());
		insert_snapshot_dom_with_refs(&node, parent_id, tree);
		write_rbxm_subtree(tree, vfs, root_ref, &rbxm_path)?;
		return Ok(());
	}

	// Auto-bundle large pasted subtrees into a single `.rbxm` file instead of
	// writing each descendant as a loose file on disk. This avoids the need to
	// manually re-export big maps/models after pasting them into Studio.
	let descendant_count = snapshot_descendant_count(&snapshot);
	let threshold = Config::new().auto_rbxm_threshold;

	if threshold > 0 && descendant_count >= threshold {
		if let SourceKind::Path(parent_path) = parent_meta.source.get() {
			if verify_name(&mut snapshot.name, &mut snapshot.meta) {
				let rbxm_path = parent_path.join(format!("{}.rbxm", snapshot.name));

				// Build a temporary DOM from the snapshot for serialization.
				// Serialize starting from the snapshot's root (not DataModel)
				// so it round-trips correctly through read_rbxm.
				let mut temp_dom = WeakDom::new(InstanceBuilder::new("DataModel"));
				let snapshot_root = {
					let temp_root = temp_dom.root_ref();
					snapshot_into_dom(&snapshot, &mut temp_dom, temp_root)
				};

				rbxm::write_rbxm(&temp_dom, snapshot_root, &rbxm_path, vfs)?;

				// Root meta points at the bundled .rbxm file
				let mut root_meta = snapshot.meta.clone().with_context(&parent_meta.context);
				root_meta.set_source(Source::file(&rbxm_path));

				let mut root_snapshot = snapshot.clone();
				root_snapshot.meta = root_meta.clone();
				tree.insert_instance_with_ref(root_snapshot, parent_id);

				// Descendants live inside the .rbxm: SourceKind::None meta
				insert_snapshot_descendants(&snapshot, snapshot.id, tree);

				return Ok(());
			}
		}
	}

	fn locate_instance_data(is_dir: bool, path: &Path, snapshot: &Snapshot, parent_meta: &Meta) -> Result<PathBuf> {
		parent_meta
			.context
			.sync_rules_of_type(&Middleware::InstanceData, true)
			.iter()
			.find_map(|rule| rule.locate(path, &snapshot.name, is_dir))
			.with_context(|| format!("Failed to locate data path for parent: {}", path.display()))
	}

	fn write_instance(
		has_children: bool,
		path: &mut PathBuf,
		snapshot: &mut Snapshot,
		parent_meta: &Meta,
		vfs: &Vfs,
	) -> Result<Option<Meta>> {
		let mut meta = snapshot.meta.clone().with_context(&parent_meta.context);
		let filter = parent_meta.context.syncback_filter();
		let mut properties = snapshot.properties.clone();

		if let Some(middleware) = Middleware::from_class(
			&snapshot.class,
			if !parent_meta.context.use_legacy_scripts() {
				Some(&mut properties)
			} else {
				None
			},
		) {
			let mut file_path = parent_meta
				.context
				.sync_rules_of_type(&middleware, true)
				.iter()
				.find_map(|rule| rule.locate(path, &snapshot.name, has_children))
				.with_context(|| format!("Failed to locate file path for parent: {}", path.display()))?;

			if has_children {
				if filter.matches_path(path) {
					filter_warn!(snapshot.id, path);
					return Ok(None);
				}

				if !verify_path(path, &mut snapshot.name, &mut meta, vfs) {
					return Ok(None);
				}

				dir::write_dir(path, vfs)?;

				meta.set_source(Source::child_file(path, &file_path));
			} else {
				if !verify_path(&mut file_path, &mut snapshot.name, &mut meta, vfs) {
					return Ok(None);
				}

				meta.set_source(Source::file(&file_path));
			}

			if filter.matches_path(&file_path) {
				filter_warn!(snapshot.id, &file_path);
				return Ok(None);
			}

			let properties = middleware.write(properties, &file_path, vfs)?;
			let data_path = locate_instance_data(has_children, path, snapshot, parent_meta)?;

			if filter.matches_path(&data_path) {
				filter_warn!(snapshot.id, &data_path);
			} else {
				let data_path = data::write_data(true, &snapshot.class, properties, &data_path, &meta, vfs)?;
				meta.source.set_data(data_path);
			}
		} else {
			if filter.matches_path(path) {
				filter_warn!(snapshot.id, path);
				return Ok(None);
			}

			if !verify_path(path, &mut snapshot.name, &mut meta, vfs) {
				return Ok(None);
			}

			dir::write_dir(path, vfs)?;

			meta.set_source(Source::directory(path));

			let data_path = locate_instance_data(true, path, snapshot, parent_meta)?;

			if filter.matches_path(&data_path) {
				filter_warn!(snapshot.id, &data_path);
			} else {
				let data_path = data::write_data(false, &snapshot.class, properties, &data_path, &meta, vfs)?;
				meta.source.set_data(data_path);
			}
		}

		Ok(Some(meta))
	}

	fn add_non_project_instances(
		parent_id: Ref,
		parent_path: &Path,
		mut snapshot: Snapshot,
		parent_meta: &mut Meta,
		tree: &mut Tree,
		vfs: &Vfs,
	) -> Result<Source> {
		let config = Config::new();

		let mut parent_path = parent_path.to_owned();

		// Transform parent instance source from file to folder
		let parent_source = if vfs.is_file(&parent_path) {
			let sync_rule = parent_meta
				.context
				.sync_rules()
				.iter()
				.filter(|rule| {
					if let Some(pattern) = rule.child_pattern.as_ref() {
						!((pattern.as_str().starts_with(".src") || pattern.as_str().ends_with(".data.json"))
							&& config.rojo_mode)
					} else {
						true
					}
				})
				.find(|rule| rule.matches(&parent_path))
				.with_context(|| format!("Failed to find sync rule for path: {}", parent_path.display()))?
				.clone();

			let name = sync_rule.get_name(&parent_path);
			let mut folder_path = parent_path.with_file_name(&name);

			if !verify_path(&mut folder_path, &mut snapshot.name, parent_meta, vfs) {
				return Ok(parent_meta.source.clone());
			}

			let file_path = sync_rule
				.locate(&folder_path, &name, true)
				.with_context(|| format!("Failed to locate file path for parent: {}", folder_path.display()))?;

			let data_paths = if let Some(data) = parent_meta.source.get_data() {
				let new_path = parent_meta
					.context
					.sync_rules_of_type(&Middleware::InstanceData, true)
					.iter()
					.find_map(|rule| rule.locate(&folder_path, &name, true))
					.with_context(|| format!("Failed to locate data path for parent: {}", folder_path.display()))?;

				Some((data.path().to_owned(), new_path))
			} else {
				None
			};

			let mut source = Source::child_file(&folder_path, &file_path);

			dir::write_dir(&folder_path, vfs)?;
			vfs.rename(&parent_path, &file_path)?;

			if let Some(data_paths) = data_paths {
				source.add_data(&data_paths.1);
				vfs.rename(&data_paths.0, &data_paths.1)?;
			}

			parent_path = folder_path;

			source
		} else {
			parent_meta.source.clone()
		};

		if !verify_name(&mut snapshot.name, &mut snapshot.meta) {
			return Ok(parent_source);
		}

		let mut path = parent_path.join(&snapshot.name);

		if snapshot.children.is_empty() {
			if let Some(meta) = write_instance(false, &mut path, &mut snapshot, parent_meta, vfs)? {
				let snapshot = snapshot.with_meta(meta);

				tree.insert_instance_with_ref(snapshot, parent_id);
			}
		} else if let Some(mut meta) = write_instance(true, &mut path, &mut snapshot, parent_meta, vfs)? {
			let snapshot = snapshot.with_meta(meta.clone());

			tree.insert_instance_with_ref(snapshot.clone(), parent_id);

			for mut child in snapshot.children {
				child.properties = validate_properties(child.properties.clone(), meta.context.syncback_filter());
				add_non_project_instances(snapshot.id, &path, child, &mut meta, tree, vfs)?;
			}
		}

		Ok(parent_source)
	}

	fn add_project_instances(
		parent_id: Ref,
		path: &Path,
		node_path: NodePath,
		mut snapshot: Snapshot,
		parent_node: &mut ProjectNode,
		parent_meta: &Meta,
		tree: &mut Tree,
	) {
		let mut node = ProjectNode {
			class_name: Some(snapshot.class),
			properties: serialize_properties(&snapshot.class, snapshot.properties.clone()),
			..ProjectNode::default()
		};

		if snapshot.meta.keep_unknowns {
			node.keep_unknowns = Some(true);
		}

		let node_path = node_path.join(&snapshot.name);
		let source = Source::project(&snapshot.name, path, node.clone(), node_path.clone());
		let meta = snapshot
			.meta
			.clone()
			.with_context(&parent_meta.context)
			.with_source(source);

		snapshot.meta = meta;
		tree.insert_instance_with_ref(snapshot.clone(), parent_id);

		let filter = snapshot.meta.context.syncback_filter();

		for mut child in snapshot.children {
			child.properties = validate_properties(child.properties, filter);
			add_project_instances(parent_id, path, node_path.clone(), child, &mut node, parent_meta, tree);
		}

		parent_node.tree.insert(snapshot.name, node);
	}

	match parent_meta.source.get().clone() {
		SourceKind::Path(path) => {
			let parent_source = add_non_project_instances(parent_id, &path, snapshot, &mut parent_meta, tree, vfs)?;

			parent_meta.set_source(parent_source);
			tree.update_meta(parent_id, parent_meta);
		}
		SourceKind::Project(name, path, node, node_path) => {
			if let Some(custom_path) = &node.path {
				let custom_path = path.with_file_name(custom_path.path()).clean();

				let parent_source =
					add_non_project_instances(parent_id, &custom_path, snapshot, &mut parent_meta, tree, vfs)?;

				let parent_source = Source::project(&name, &path, *node, node_path.clone())
					.with_relevant(parent_source.relevant().to_owned());

				parent_meta.set_source(parent_source);
				tree.update_meta(parent_id, parent_meta);
			} else {
				let mut project = Project::load(&path)?;

				let node = project
					.find_node_by_path(&node_path)
					.context(format!("Failed to find project node with path {node_path:?}"))?;

				add_project_instances(parent_id, &path, node_path.clone(), snapshot, node, &parent_meta, tree);

				project.save(&path)?;
			}
		}
		SourceKind::None => panic!(
			"Attempted to add instance whose parent has no source: {:?}",
			snapshot.id
		),
	}

	Ok(())
}

pub fn apply_update(snapshot: UpdatedSnapshot, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
	trace!("Updating {:?}", snapshot.id);

	if let Some(instance) = tree.get_instance(snapshot.id) {
		let filter = tree.get_meta(snapshot.id).unwrap().context.syncback_filter();

		if filter.matches_name(&instance.name) || filter.matches_class(&instance.class) {
			filter_warn!(snapshot.id);
			return Ok(());
		}

		if snapshot.name.as_ref().is_some_and(|name| filter.matches_name(name)) {
			filter_warn!(snapshot.id);
			return Ok(());
		}

		if snapshot.class.as_ref().is_some_and(|class| filter.matches_class(class)) {
			filter_warn!(snapshot.id);
			return Ok(());
		}
	} else {
		warn!("Attempted to update instance that doesn't exist: {:?}", snapshot.id);
		return Ok(());
	}

	let mut meta = tree.get_meta(snapshot.id).unwrap().clone();

	// If the instance lives inside a `.rbxm` file, apply changes back to that
	// file instead of treating it as a loose file on disk. The plugin only sends
	// non-default properties, so merge them into the existing (fully hydrated)
	// properties before re-serializing so unchanged values are preserved.
	if let Some((root_ref, rbxm_path)) = find_rbxm_root(snapshot.id, tree) {
		let mut dirty = false;

		{
			let instance = tree.get_instance_mut(snapshot.id).unwrap();

			if let Some(mut new_name) = snapshot.name {
				if verify_name(&mut new_name, &mut meta) {
					instance.name = new_name;
					dirty = true;
				}
			}

			if let Some(properties) = snapshot.properties {
				for (key, value) in properties {
					instance.properties.insert(key, value);
				}
				dirty = true;
			}
		}

		if dirty {
			write_rbxm_subtree(tree, vfs, root_ref, &rbxm_path)?;
			tree.update_meta(snapshot.id, meta);
		}

		return Ok(());
	}

	let instance = tree.get_instance_mut(snapshot.id).unwrap();

	fn locate_instance_data(name: &str, path: &Path, meta: &Meta, vfs: &Vfs) -> Option<PathBuf> {
		let data_path = if let Some(data) = meta.source.get_data() {
			Some(data.path().to_owned())
		} else {
			meta.context
				.sync_rules_of_type(&Middleware::InstanceData, true)
				.iter()
				.find_map(|rule| rule.locate(path, name, vfs.is_dir(path)))
		};

		if data_path.is_none() {
			warn!("Failed to locate instance data for {}", path.display())
		}

		data_path
	}

	fn update_non_project_properties(
		path: &Path,
		properties: Properties,
		instance: &mut Instance,
		meta: &mut Meta,
		vfs: &Vfs,
	) -> Result<()> {
		let filter = meta.context.syncback_filter();

		if filter.matches_path(path) {
			filter_warn!(instance.referent(), path);
			return Ok(());
		}

		let mut properties = validate_properties(properties, filter);

		if let Some(middleware) = Middleware::from_class(
			&instance.class,
			if !meta.context.use_legacy_scripts() {
				Some(&mut properties)
			} else {
				None
			},
		) {
			let new_path = {
				let mut paths = meta
					.context
					.sync_rules_of_type(&middleware, true)
					.iter()
					.filter_map(|rule| rule.locate(path, &instance.name, vfs.is_dir(path)))
					.collect::<Vec<PathBuf>>();

				paths.sort_by_key(|path| !path.exists());
				paths.first().map(|path| path.to_owned())
			};

			let file_path = if let Some(SourceEntry::File(path)) = meta.source.get_file_mut() {
				let mut current_path = path.to_owned();

				if let Some(new_path) = new_path {
					if current_path != new_path {
						vfs.rename(&current_path, &new_path)?;

						*path = new_path.clone();
						current_path = new_path;
					}
				}

				Some(current_path)
			} else {
				if let Some(new_path) = &new_path {
					meta.source.add_file(new_path);
				}

				new_path
			};

			if let Some(file_path) = file_path {
				let properties = middleware.write(properties.clone(), &file_path, vfs)?;

				if let Some(data_path) = locate_instance_data(&instance.name, path, meta, vfs) {
					if filter.matches_path(&data_path) {
						filter_warn!(instance.referent(), &data_path);
					} else {
						let data_path = data::write_data(true, &instance.class, properties, &data_path, meta, vfs)?;
						meta.source.set_data(data_path)
					}
				}
			} else {
				error!("Failed to locate file for path {:?}", path.display());
			}
		} else if let Some(data_path) = locate_instance_data(&instance.name, path, meta, vfs) {
			if filter.matches_path(&data_path) {
				filter_warn!(instance.referent(), &data_path);
			} else {
				let data_path = data::write_data(false, &instance.class, properties.clone(), &data_path, meta, vfs)?;
				meta.source.set_data(data_path)
			}
		}

		instance.properties = properties;

		Ok(())
	}

	match meta.source.get().clone() {
		SourceKind::Path(mut path) => {
			if let Some(mut name) = snapshot.name {
				let original_name = meta.original_name.clone();

				if !verify_name(&mut name, &mut meta) {
					return Ok(());
				}

				path = rename_path(&path, &instance.name, &name);

				if !verify_path(&mut path, &mut name, &mut meta, vfs) {
					return Ok(());
				}

				*meta.source.get_mut() = SourceKind::Path(path.clone());

				let filter = meta.context.syncback_filter();

				if let Some(SourceEntry::Folder(path)) = meta.source.get_folder_mut() {
					let new_path = path.with_file_name(&name);

					if filter.matches_path(path) && filter.matches_path(&new_path) {
						filter_warn!(snapshot.id, path);
					} else {
						vfs.rename(path, &new_path)?;
						*path = new_path.clone();

						for mut entry in meta.source.relevant_mut() {
							match &mut entry {
								SourceEntry::File(path) | SourceEntry::Data(path) => {
									*path = new_path.join(path.get_name());
								}
								_ => continue,
							}
						}
					}
				} else {
					for mut entry in meta.source.relevant_mut() {
						match &mut entry {
							SourceEntry::File(path) | SourceEntry::Data(path) => {
								let new_path = rename_path(path, &instance.name, &name);

								if filter.matches_path(path) && filter.matches_path(&new_path) {
									filter_warn!(snapshot.id, path);
									continue;
								}

								vfs.rename(path, &new_path)?;
								*path = new_path;
							}
							_ => continue,
						}
					}
				}

				if original_name != meta.original_name && snapshot.properties.is_none() {
					if let Some(data_path) = locate_instance_data(&name, &path, &meta, vfs) {
						if filter.matches_path(&data_path) {
							filter_warn!(instance.referent(), &data_path);
						} else {
							write_original_name(&data_path, &meta, vfs)?;
						}
					}
				}

				instance.name = meta.original_name.clone().unwrap_or(name);
			}

			if let Some(properties) = snapshot.properties {
				update_non_project_properties(&path, properties, instance, &mut meta, vfs)?;
			}

			tree.update_meta(snapshot.id, meta);

			if let Some(_class) = snapshot.class {
				// You can't change the class of an instance inside Roblox Studio
				unreachable!()
			}

			if let Some(_meta) = snapshot.meta {
				// Currently Argon client does not update meta
				unreachable!()
			}
		}
		SourceKind::Project(name, path, node, node_path) => {
			let mut project = Project::load(&path)?;

			if let Some(properties) = snapshot.properties {
				if let Some(custom_path) = node.path {
					let custom_path = path.with_file_name(custom_path.path()).clean();

					update_non_project_properties(&custom_path, properties, instance, &mut meta, vfs)?;

					let node = project
						.find_node_by_path(&node_path)
						.context(format!("Failed to find project node with path {node_path:?}"))?;

					node.properties = UstrMap::new();
					node.attributes = None;
					node.tags = Vec::new();
					node.keep_unknowns = None;
				} else {
					let node = project
						.find_node_by_path(&node_path)
						.context(format!("Failed to find project node with path {node_path:?}"))?;

					let class = node.class_name.unwrap_or(Ustr::from(&name));
					let properties = validate_properties(properties, meta.context.syncback_filter());

					node.properties = serialize_properties(&class, properties.clone());
					node.tags = Vec::new();
					node.keep_unknowns = None;

					instance.properties = properties;
				}
			}

			// It has to be done after updating properties as it may change the node path
			if let Some(new_name) = snapshot.name {
				let parent_node = project.find_node_by_path(&node_path.parent()).with_context(|| {
					format!("Failed to find parent project node with path {:?}", node_path.parent())
				})?;

				let node = parent_node
					.tree
					.remove(&name)
					.context(format!("Failed to remove project node with path {node_path:?}"))?;

				parent_node.tree.insert(new_name.clone(), node.clone());

				let node_path = node_path.parent().join(&new_name);

				*meta.source.get_mut() = SourceKind::Project(new_name.clone(), path.clone(), Box::new(node), node_path);

				instance.name = new_name;
			}

			tree.update_meta(snapshot.id, meta);
			project.save(&path)?;

			if let Some(_class) = snapshot.class {
				// You can't change the class of an instance inside Roblox Studio
				unreachable!()
			}

			if let Some(_meta) = snapshot.meta {
				// Currently Argon client does not update meta
				unreachable!()
			}
		}
		SourceKind::None => panic!("Attempted to update instance with no source: {:?}", snapshot.id),
	}

	Ok(())
}

pub fn apply_removal(id: Ref, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
	trace!("Removing {id:?}");

	if let Some(instance) = tree.get_instance(id) {
		let filter = tree.get_meta(id).unwrap().context.syncback_filter();

		if filter.matches_name(&instance.name) || filter.matches_class(&instance.class) {
			filter_warn!(id);
			return Ok(());
		}
	} else {
		warn!("Attempted to remove instance that doesn't exist: {id:?}");
		return Ok(());
	}

	let meta = tree.get_meta(id).unwrap().clone();

	// If the instance lives inside a `.rbxm` file, remove it from that file's
	// subtree and write the file back instead of deleting loose files on disk.
	if let Some((root_ref, rbxm_path)) = find_rbxm_root(id, tree) {
		tree.remove_instance(id);

		if root_ref == id {
			// The `.rbxm` root itself was removed, so the file is empty: delete it.
			let _ = vfs.remove(&rbxm_path);
		} else {
			write_rbxm_subtree(tree, vfs, root_ref, &rbxm_path)?;
		}

		return Ok(());
	}

	fn remove_non_project_instances(id: Ref, meta: &Meta, tree: &mut Tree, vfs: &Vfs) -> Result<()> {
		let filter = meta.context.syncback_filter();

		for entry in meta.source.relevant() {
			match entry {
				SourceEntry::Project(_) => continue,
				_ => {
					let path = entry.path();

					if vfs.exists(path) {
						if filter.matches_path(path) {
							filter_warn!(id, path);
						} else {
							vfs.remove(path)?
						}
					}
				}
			}
		}

		// Transform parent instance source from folder to file
		// if it no longer has any children

		let parent = tree
			.get_instance(id)
			.and_then(|instance| tree.get_instance(instance.parent()))
			.expect("Instance has no parent or parent does not have associated meta");

		if parent.children().len() != 1 {
			return Ok(());
		}

		let meta = tree.get_meta_mut(parent.referent()).unwrap();

		if let SourceKind::Path(folder_path) = meta.source.get() {
			let name = folder_path.get_name();

			if let Some(file) = meta.source.get_file() {
				let file_path = meta
					.context
					.sync_rules()
					.iter()
					.find(|rule| rule.matches_child(file.path()))
					.and_then(|rule| rule.locate(folder_path, name, false));

				if let Some(new_path) = file_path {
					vfs.rename(file.path(), &new_path)?;
					let mut source = Source::file(&new_path);

					if let Some(data) = meta.source.get_data() {
						let data_path = meta
							.context
							.sync_rules_of_type(&Middleware::InstanceData, true)
							.iter()
							.find_map(|rule| rule.locate(folder_path, name, false));

						if let Some(new_path) = data_path {
							vfs.rename(data.path(), &new_path)?;
							source.add_data(&new_path);
						}
					}

					vfs.remove(folder_path)?;
					meta.set_source(source);
				}
			}
		}

		Ok(())
	}

	match meta.source.get() {
		SourceKind::Path(_) => remove_non_project_instances(id, &meta, tree, vfs)?,
		SourceKind::Project(name, path, node, node_path) => {
			let mut project = Project::load(path)?;
			let parent_node = project.find_node_by_path(&node_path.parent());

			parent_node.and_then(|node| node.tree.remove(name)).ok_or(anyhow!(
				"Failed to remove instance {:?} from project: {:?}",
				id,
				project
			))?;

			if node.path.is_some() {
				remove_non_project_instances(id, &meta, tree, vfs)?;
			}

			project.save(path)?;
		}
		SourceKind::None => error!("Attempted to remove instance with no source: {id:?}"),
	}

	tree.remove_instance(id);

	Ok(())
}

/// Count the total number of descendants (all nested children) in a snapshot,
/// not counting the snapshot itself.
fn snapshot_descendant_count(snapshot: &Snapshot) -> usize {
	let mut count = 0usize;
	let mut stack: Vec<&Snapshot> = snapshot.children.iter().collect();

	while let Some(child) = stack.pop() {
		count += 1;
		stack.extend(child.children.iter());
	}

	count
}

/// Recursively build a `WeakDom` from a snapshot tree. Client referents are not
/// preserved; the temporary DOM is only used for serializing to a model file.
fn snapshot_into_dom(snapshot: &Snapshot, dom: &mut WeakDom, parent: Ref) -> Ref {
	let builder = InstanceBuilder::new(snapshot.class)
		.with_name(&snapshot.name)
		.with_properties(snapshot.properties.clone());

	let id = dom.insert(parent, builder);

	for child in &snapshot.children {
		snapshot_into_dom(child, dom, id);
	}

	id
}

/// Insert all descendants of `snapshot` into the `Tree`'s DOM, giving each
/// `SourceKind::None` meta (they live inside a bundled `.rbxm` file).
fn insert_snapshot_descendants(snapshot: &Snapshot, parent_id: Ref, tree: &mut Tree) {
	for child in snapshot.children.iter() {
		let meta = Meta::new();
		let mut child_snapshot = child.clone();
		child_snapshot.meta = meta;

		tree.insert_instance_with_ref(child_snapshot.clone(), parent_id);

		let child_id = child.id;
		insert_snapshot_descendants(child, child_id, tree);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::core::snapshot::{AddedSnapshot, UpdatedSnapshot};
	use crate::vfs::Vfs;
	use rbx_dom_weak::{types::Variant, WeakDom};
	use std::path::Path;

	fn build_model_file_tree(ext: &str) -> (Tree, Ref, Ref, Ref) {
		// Root: DataModel
		let root_meta = Meta::new();
		let root_snapshot = Snapshot::new()
			.with_class("DataModel")
			.with_name("DataModel")
			.with_meta(root_meta);
		let mut tree = Tree::new(root_snapshot);
		let root_ref = tree.root_ref();

		// Model child whose source is the model file (this is what hydration sets up)
		let mut model_meta = Meta::new();
		model_meta.set_source(Source::file(Path::new(&format!("Map.{ext}"))));
		let model_snapshot = Snapshot::new()
			.with_class("Model")
			.with_name("Map")
			.with_meta(model_meta);
		let model_id = tree.insert_instance(model_snapshot, root_ref);

		// Part child with no source of its own (descendants get SourceKind::None)
		let part_snapshot = Snapshot::new()
			.with_class("Part")
			.with_name("Part");
		let part_id = tree.insert_instance(part_snapshot, model_id);

		(tree, root_ref, model_id, part_id)
	}

	fn part_properties() -> Properties {
		let mut props = Properties::new();
		props.insert(Ustr::from("Anchored"), Variant::Bool(true));
		props
	}

	fn read_written_dom(vfs: &Vfs, path: &Path) -> WeakDom {
		let contents = vfs.read(path).unwrap();
		if path.extension().and_then(|ext| ext.to_str()) == Some("rbxmx") {
			rbx_xml::from_reader_default(contents.as_slice()).unwrap()
		} else {
			rbx_binary::from_reader(contents.as_slice()).unwrap()
		}
	}

	#[test]
	fn apply_update_under_rbxm_rewrites_file() {
		let vfs = Vfs::new_virtual();
		let (mut tree, _root_ref, _model_id, part_id) = build_model_file_tree("rbxm");

		assert!(!vfs.exists(Path::new("Map.rbxm")));

		let update = UpdatedSnapshot {
			id: part_id,
			meta: None,
			name: None,
			class: None,
			properties: Some(part_properties()),
		};
		apply_update(update, &mut tree, &vfs).unwrap();

		assert!(vfs.exists(Path::new("Map.rbxm")));

		let dom = read_written_dom(&vfs, Path::new("Map.rbxm"));
		let model_ref = dom.root().children()[0];
		let model = dom.get_by_ref(model_ref).unwrap();
		assert_eq!(model.name, "Map");

		let part_ref = model.children()[0];
		let part = dom.get_by_ref(part_ref).unwrap();
		assert_eq!(part.name, "Part");
		assert_eq!(
			part.properties.get(&Ustr::from("Anchored")),
			Some(&Variant::Bool(true))
		);

		// The instance's in-memory properties were merged, not replaced
		let instance = tree.get_instance(part_id).unwrap();
		assert_eq!(
			instance.properties.get(&Ustr::from("Anchored")),
			Some(&Variant::Bool(true))
		);
	}

	#[test]
	fn apply_update_under_rbxmx_rewrites_file() {
		let vfs = Vfs::new_virtual();
		let (mut tree, _root_ref, _model_id, part_id) = build_model_file_tree("rbxmx");

		assert!(!vfs.exists(Path::new("Map.rbxmx")));

		let update = UpdatedSnapshot {
			id: part_id,
			meta: None,
			name: None,
			class: None,
			properties: Some(part_properties()),
		};
		apply_update(update, &mut tree, &vfs).unwrap();

		assert!(vfs.exists(Path::new("Map.rbxmx")));

		let dom = read_written_dom(&vfs, Path::new("Map.rbxmx"));
		let model_ref = dom.root().children()[0];
		let model = dom.get_by_ref(model_ref).unwrap();
		assert_eq!(model.name, "Map");

		let part_ref = model.children()[0];
		let part = dom.get_by_ref(part_ref).unwrap();
		assert_eq!(part.properties.get(&Ustr::from("Anchored")), Some(&Variant::Bool(true)));
	}

	#[test]
	fn apply_addition_under_rbxm_rewrites_file() {
		let vfs = Vfs::new_virtual();
		let (mut tree, _root_ref, model_id, _part_id) = build_model_file_tree("rbxm");

		assert!(!vfs.exists(Path::new("Map.rbxm")));

		let new_part = AddedSnapshot {
			id: Ref::some(42),
			meta: Meta::new(),
			parent: model_id,
			name: "NewPart".to_owned(),
			class: Ustr::from("Part"),
			properties: part_properties(),
			children: vec![],
		};
		apply_addition(new_part, &mut tree, &vfs).unwrap();

		assert!(vfs.exists(Path::new("Map.rbxm")));

		let dom = read_written_dom(&vfs, Path::new("Map.rbxm"));
		let model_ref = dom.root().children()[0];
		let model = dom.get_by_ref(model_ref).unwrap();
		assert_eq!(model.name, "Map");

		let names: Vec<&str> = model.children().iter().map(|&r| dom.get_by_ref(r).unwrap().name.as_str()).collect();
		assert!(names.contains(&"Part"));
		assert!(names.contains(&"NewPart"));
	}

	#[test]
	fn apply_removal_under_rbxm_rewrites_file() {
		let vfs = Vfs::new_virtual();
		let (mut tree, _root_ref, model_id, part_id) = build_model_file_tree("rbxm");

		assert!(!vfs.exists(Path::new("Map.rbxm")));

		// First add something so the file exists, then remove it
		let new_part = AddedSnapshot {
			id: Ref::some(43),
			meta: Meta::new(),
			parent: model_id,
			name: "TempPart".to_owned(),
			class: Ustr::from("Part"),
			properties: Properties::new(),
			children: vec![],
		};
		apply_addition(new_part, &mut tree, &vfs).unwrap();
		assert!(vfs.exists(Path::new("Map.rbxm")));

		apply_removal(part_id, &mut tree, &vfs).unwrap();

		assert!(vfs.exists(Path::new("Map.rbxm")));

		let dom = read_written_dom(&vfs, Path::new("Map.rbxm"));
		let model_ref = dom.root().children()[0];
		let model = dom.get_by_ref(model_ref).unwrap();
		let names: Vec<&str> = model.children().iter().map(|&r| dom.get_by_ref(r).unwrap().name.as_str()).collect();
		assert!(!names.contains(&"Part"));
		assert!(names.contains(&"TempPart"));
	}

	#[test]
	fn apply_removal_of_rbxm_root_deletes_file() {
		let vfs = Vfs::new_virtual();
		let (mut tree, _root_ref, model_id, _part_id) = build_model_file_tree("rbxm");

		// Write the file first by applying an update to a descendant
		let update = UpdatedSnapshot {
			id: _part_id,
			meta: None,
			name: None,
			class: None,
			properties: Some(part_properties()),
		};
		apply_update(update, &mut tree, &vfs).unwrap();
		assert!(vfs.exists(Path::new("Map.rbxm")));

		// Removing the root itself deletes the file
		apply_removal(model_id, &mut tree, &vfs).unwrap();

		assert!(!vfs.exists(Path::new("Map.rbxm")));
	}

	fn build_parent_folder_tree() -> (Tree, Ref) {
		let root_meta = Meta::new();
		let root_snapshot = Snapshot::new()
			.with_class("DataModel")
			.with_name("DataModel")
			.with_meta(root_meta);
		let mut tree = Tree::new(root_snapshot);
		let root_ref = tree.root_ref();

		let mut folder_meta = Meta::new();
		folder_meta.set_source(Source::file(Path::new("workspace")));
		let folder_snapshot = Snapshot::new()
			.with_class("Folder")
			.with_name("workspace")
			.with_meta(folder_meta);
		let folder_id = tree.insert_instance(folder_snapshot, root_ref);

		(tree, folder_id)
	}

	fn build_large_snapshot(num_descendants: usize, parent_id: Ref) -> AddedSnapshot {
		let mut children = Vec::new();
		let mut id = 10u32;

		for i in 0..num_descendants {
			children.push(
				Snapshot::new()
					.with_id(Ref::some(id.into()))
					.with_name(&format!("Part{}", i))
					.with_class("Part"),
			);
			id += 1;
		}

		AddedSnapshot {
			id: Ref::some(1),
			meta: Meta::new(),
			parent: parent_id,
			name: "BigMap".to_owned(),
			class: Ustr::from("Model"),
			properties: Properties::new(),
			children,
		}
	}

	#[test]
	fn apply_addition_auto_bundles_large_subtree_into_rbxm() {
		let vfs = Vfs::new_virtual();
		let (mut tree, parent_id) = build_parent_folder_tree();

		assert!(!vfs.exists(Path::new("workspace/BigMap.rbxm")));

		let snapshot = build_large_snapshot(60, parent_id);
		apply_addition(snapshot, &mut tree, &vfs).unwrap();

		assert!(vfs.exists(Path::new("workspace/BigMap.rbxm")));

		let dom = read_written_dom(&vfs, Path::new("workspace/BigMap.rbxm"));

		let root = dom.root();
		assert_eq!(root.name, "DataModel");
		let bigmap_ref = root
			.children()
			.iter()
			.find(|&r| dom.get_by_ref(*r).unwrap().name == "BigMap")
			.expect("BigMap not found in rbxm file");
		let model = dom.get_by_ref(*bigmap_ref).unwrap();
		assert_eq!(model.name, "BigMap");
		assert_eq!(model.children().len(), 60);

		// Root instance is in the tree with meta pointing at the .rbxm
		let root_in_tree = tree.get_instance(Ref::some(1)).unwrap();
		assert_eq!(root_in_tree.name, "BigMap");
		let root_meta = tree.get_meta(Ref::some(1)).unwrap();
		assert!(matches!(root_meta.source.get(), SourceKind::Path(_)));

		// First descendant is in the tree
		let child_in_tree = tree.get_instance(Ref::some(10)).unwrap();
		assert_eq!(child_in_tree.name, "Part0");
	}

	#[test]
	fn apply_addition_small_subtree_does_not_bundle() {
		let vfs = Vfs::new_virtual();
		let (mut tree, parent_id) = build_parent_folder_tree();

		assert!(!vfs.exists(Path::new("workspace/SmallMap.rbxm")));

		let snapshot = build_large_snapshot(5, parent_id); // below default threshold of 50
		apply_addition(snapshot, &mut tree, &vfs).unwrap();

		assert!(!vfs.exists(Path::new("workspace/SmallMap.rbxm")));
	}
}
