use std::ffi::OsStr;
use std::io;

use cap_fs_ext::MetadataExt;
use cap_std::fs::{Dir as CapDir, File};
use rustix::fs::{RenameFlags, renameat_with};

use super::{
	Dir, Durability, FileSync, Permissions, RelativePath, RenameParents, WriteError, file_sync,
	native_rename_error, open_regular_file, path_matches_open_file,
};
use crate::fs::invalid_entry;

struct ExchangeFile<'a> {
	parent: CapDir,
	name: &'a OsStr,
	file: File,
}

impl<'a> ExchangeFile<'a> {
	fn open(dir: &Dir, path: &'a RelativePath, durability: Durability) -> io::Result<Self> {
		let (parent, name) = dir.open_parent_dir(path)?;
		let file = open_regular_file(&parent, name, file_sync(durability))?;
		Ok(Self { parent, name, file })
	}

	fn matches(&self, file: &File) -> io::Result<bool> {
		path_matches_open_file(&self.parent, self.name, file, Permissions::PlatformDefault)
	}

	fn sync_replacement(&self, expected: &File) -> io::Result<()> {
		// The kernel exchanges names, not handles. A competing atomic save can
		// win between the final identity check and the exchange syscall.
		if !self.matches(expected)? {
			let current = open_regular_file(&self.parent, self.name, FileSync::Required)?;
			if current.metadata()?.nlink() != 1 {
				return Err(invalid_entry());
			}
			current.sync_all()?;
		}
		Ok(())
	}
}

pub(super) struct FileExchange<'a> {
	files: [ExchangeFile<'a>; 2],
	durability: Durability,
}

impl<'a> FileExchange<'a> {
	pub(super) fn prepare(
		dir: &Dir,
		[first, second]: [&'a RelativePath; 2],
		durability: Durability,
	) -> io::Result<Self> {
		let first = ExchangeFile::open(dir, first, durability)?;
		let second = ExchangeFile::open(dir, second, durability)?;
		let first_metadata = first.file.metadata()?;
		let second_metadata = second.file.metadata()?;
		if first_metadata.nlink() != 1 || second_metadata.nlink() != 1 {
			return Err(invalid_entry());
		}
		if first_metadata.dev() == second_metadata.dev()
			&& first_metadata.ino() == second_metadata.ino()
		{
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"exchange paths refer to the same file",
			));
		}
		let files = [first, second];
		if durability != Durability::None {
			for entry in &files {
				entry.file.sync_all()?;
			}
		}
		for entry in &files {
			if !entry.matches(&entry.file)? {
				return Err(io::Error::other("file changed before atomic exchange"));
			}
		}
		Ok(Self { files, durability })
	}

	pub(super) fn publish(self) -> Result<(), WriteError> {
		let [first, second] = &self.files;
		let parents = RenameParents::new([&first.parent, &second.parent])?;
		renameat_with(
			&first.parent,
			first.name,
			&second.parent,
			second.name,
			RenameFlags::EXCHANGE,
		)
		.map_err(native_rename_error)?;

		let mut result = Ok(());
		if self.durability != Durability::None {
			result = first
				.sync_replacement(&second.file)
				.and(second.sync_replacement(&first.file));
		}
		if self.durability == Durability::FileAndDir {
			result = result.and(parents.sync());
		}
		result.map_err(WriteError::PublishedButNotDurable)
	}
}
