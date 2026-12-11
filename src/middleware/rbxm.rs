use anyhow::Result;
use std::path::Path;

use rbx_dom_weak::{types::Ref, WeakDom};

use super::helpers;
use crate::{core::snapshot::Snapshot, vfs::Vfs};

#[profiling::function]
pub fn read_rbxm(path: &Path, vfs: &Vfs) -> Result<Snapshot> {
	let dom = rbx_binary::from_reader(vfs.read(path)?.as_slice())?;

	let snapshot = if dom.root().children().len() == 1 {
		let id = dom.root().children()[0];
		helpers::snapshot_from_dom(dom, id)
	} else {
		let id = dom.root_ref();
		helpers::snapshot_from_dom(dom, id).with_class("Folder")
	};

	Ok(snapshot)
}

/// Serialize the subtree rooted at `root_ref` back into its `.rbxm` file.
///
/// This is the inverse of [`read_rbxm`]: instead of hydrating a single instance
/// tree from disk, it writes the current in-memory state of an entire subtree
/// back to the `.rbxm` file so edits made in Studio are persisted without a
/// manual re-export.
#[profiling::function]
pub fn write_rbxm(dom: &WeakDom, root_ref: Ref, path: &Path, vfs: &Vfs) -> Result<()> {
	let mut buffer = Vec::new();
	rbx_binary::to_writer(&mut buffer, dom, &[root_ref])?;
	vfs.write(path, &buffer)?;
	Ok(())
}

/// Serialize the subtree rooted at `root_ref` back into its `.rbxmx` file.
///
/// Same as [`write_rbxm`] but for the XML model format.
#[profiling::function]
pub fn write_rbxmx(dom: &WeakDom, root_ref: Ref, path: &Path, vfs: &Vfs) -> Result<()> {
	let mut buffer = Vec::new();
	rbx_xml::to_writer_default(&mut buffer, dom, &[root_ref])?;
	vfs.write(path, &buffer)?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::path::Path;

	use rbx_dom_weak::{types::Variant, HashMapExt, InstanceBuilder, UstrMap, ustr, WeakDom};

	use crate::vfs::Vfs;

	#[test]
	fn write_rbxm_round_trips() {
		let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
		let root_ref = dom.root_ref();

		let model_ref = dom.insert(
			root_ref,
			InstanceBuilder::new("Model").with_name("TestModel"),
		);

		let mut part_props = UstrMap::new();
		part_props.insert(ustr("Anchored"), Variant::Bool(true));
		dom.insert(
			model_ref,
			InstanceBuilder::new("Part")
				.with_name("Part")
				.with_properties(part_props),
		);

		let vfs = Vfs::new_virtual();
		let path = Path::new("TestModel.rbxm");
		write_rbxm(&dom, model_ref, path, &vfs).unwrap();

		let dom2 = rbx_binary::from_reader(vfs.read(path).unwrap().as_slice()).unwrap();

		let model_ref2 = dom2.root().children()[0];
		let model2 = dom2.get_by_ref(model_ref2).unwrap();
		assert_eq!(model2.name, "TestModel");

		let part_ref2 = model2.children()[0];
		let part2 = dom2.get_by_ref(part_ref2).unwrap();
		assert_eq!(part2.name, "Part");
		assert_eq!(
			part2.properties.get(&ustr("Anchored")),
			Some(&Variant::Bool(true))
		);
	}

	#[test]
	fn write_rbxmx_round_trips() {
		let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
		let root_ref = dom.root_ref();

		let model_ref = dom.insert(
			root_ref,
			InstanceBuilder::new("Model").with_name("TestModel"),
		);

		let mut part_props = UstrMap::new();
		part_props.insert(ustr("Anchored"), Variant::Bool(true));
		dom.insert(
			model_ref,
			InstanceBuilder::new("Part")
				.with_name("Part")
				.with_properties(part_props),
		);

		let vfs = Vfs::new_virtual();
		let path = Path::new("TestModel.rbxmx");
		write_rbxmx(&dom, model_ref, path, &vfs).unwrap();

		let dom2 = rbx_xml::from_reader_default(vfs.read(path).unwrap().as_slice()).unwrap();

		let model_ref2 = dom2.root().children()[0];
		let model2 = dom2.get_by_ref(model_ref2).unwrap();
		assert_eq!(model2.name, "TestModel");

		let part_ref2 = model2.children()[0];
		let part2 = dom2.get_by_ref(part_ref2).unwrap();
		assert_eq!(part2.name, "Part");
		assert_eq!(
			part2.properties.get(&ustr("Anchored")),
			Some(&Variant::Bool(true))
		);
	}
}
