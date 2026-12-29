use crate::clipboard::safe_name;
use core_protocol::transfer::*;
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Component, Path, PathBuf, Prefix};
use windows::{
    core::PCWSTR,
    Win32::{Foundation::HANDLE, Storage::FileSystem::*},
};

fn check(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn directory(path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(3)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let meta = dir.metadata()?;
    check(meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)?;
    Ok(dir)
}

fn lock_chain(path: &Path) -> io::Result<Vec<File>> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    check(
        matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            && parts.next() == Some(Component::RootDir)
            && parts.all(
                |c| matches!(c, Component::Normal(name) if name.to_str().is_some_and(safe_name)),
            ),
    )?;
    let ancestors: Vec<_> = path.ancestors().collect();
    let root = ancestors.last().ok_or(io::ErrorKind::InvalidInput)?;
    // SAFETY: the absolute drive root is NUL-terminated and lives throughout the call.
    let drive = unsafe { GetDriveTypeW(PCWSTR(wide(root).as_ptr())) };
    check(matches!(drive, 2 | 3 | 6))?;
    ancestors.into_iter().rev().map(directory).collect()
}

fn open_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the live handle and info is writable for the call.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }?;
    check(
        info.nNumberOfLinks == 1
            && info.dwFileAttributes
                & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)
                == 0,
    )?;
    Ok(file)
}

fn relative(path: &str) -> io::Result<()> {
    check(
        path.len() <= BLOCK
            && (path.is_empty()
                || (path.split('/').count() < MAX_DEPTH && path.split('/').all(safe_name))),
    )
}

fn entry_hash(hash: &mut blake3::Hasher, path: &str, size: Option<u64>) {
    hash.update(&(path.len() as u32).to_le_bytes());
    hash.update(path.as_bytes());
    hash.update(&size.unwrap_or(u64::MAX).to_le_bytes());
}

struct Entry {
    path: String,
    size: Option<u64>,
}

pub(super) struct Source {
    pub offer: Offer,
    root: PathBuf,
    entries: VecDeque<Entry>,
    current: Option<(BufReader<File>, u64)>,
    hash: blake3::Hasher,
}

impl Source {
    pub fn new(root: PathBuf, live: impl Fn() -> bool) -> io::Result<Self> {
        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| safe_name(n))
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_owned();
        let _parents = lock_chain(root.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let mut source = Self {
            offer: Offer {
                name,
                bytes: 0,
                entries: 0,
                directory: false,
            },
            root,
            entries: VecDeque::new(),
            current: None,
            hash: blake3::Hasher::new(),
        };
        source.scan(String::new(), &live)?;
        source.offer.directory = source.entries[0].size.is_none();
        Ok(source)
    }

    fn scan(&mut self, path: String, live: &impl Fn() -> bool) -> io::Result<()> {
        check(live() && self.offer.entries < MAX_ENTRIES)?;
        relative(&path)?;
        let full = self.root.join(&path);
        let full = if path.is_empty() { &self.root } else { &full };
        let meta = full.symlink_metadata()?;
        check(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)?;
        self.offer.entries += 1;
        if meta.is_dir() {
            let _guard = directory(full)?;
            let children = fs::read_dir(full)?;
            self.entries.push_back(Entry {
                path: path.clone(),
                size: None,
            });
            for child in children {
                let name = child?
                    .file_name()
                    .into_string()
                    .map_err(|_| io::ErrorKind::InvalidData)?;
                check(safe_name(&name))?;
                self.scan(
                    if path.is_empty() {
                        name
                    } else {
                        format!("{path}/{name}")
                    },
                    live,
                )?;
            }
        } else {
            let size = open_file(full)?.metadata()?.len();
            check(size <= MAX_BYTES - self.offer.bytes)?;
            self.offer.bytes += size;
            self.entries.push_back(Entry {
                path,
                size: Some(size),
            });
        }
        Ok(())
    }

    pub fn read(&mut self) -> io::Result<Block> {
        if let Some((reader, remaining)) = &mut self.current {
            let count = (*remaining).min(BLOCK as u64) as usize;
            let mut data = vec![0; count];
            reader.read_exact(&mut data)?;
            self.hash.update(&data);
            *remaining -= count as u64;
            if *remaining == 0 {
                self.current = None;
            }
            return Ok(Block::Data(data));
        }
        let Some(Entry { path, size }) = self.entries.pop_front() else {
            return Ok(Block::End(*self.hash.finalize().as_bytes()));
        };
        if let Some(len) = size {
            let full = if path.is_empty() {
                self.root.clone()
            } else {
                self.root.join(&path)
            };
            let _guard = lock_chain(full.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
            let file = open_file(&full)?;
            check(file.metadata()?.len() == len)?;
            if len > 0 {
                self.current = Some((BufReader::with_capacity(65536, file), len));
            }
        }
        entry_hash(&mut self.hash, &path, size);
        Ok(Block::Entry { path, size })
    }
}

pub(super) struct Sink {
    current: Option<(BufWriter<File>, u64)>,
    dirs: HashSet<String>,
    hash: blake3::Hasher,
    left: Offer,
    target: PathBuf,
    _stage_lock: File,
    stage: tempfile::TempDir,
    _parents: Vec<File>,
}

impl Sink {
    pub fn new(root: &Path, offer: Offer) -> io::Result<Self> {
        let parents = lock_chain(root)?;
        let mut free = 0;
        // SAFETY: the terminated path and the output slot outlive the call.
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide(root).as_ptr()), Some(&mut free), None, None) }?;
        Self::prepare(root, offer, parents, free)
    }

    fn prepare(root: &Path, offer: Offer, parents: Vec<File>, free: u64) -> io::Result<Self> {
        check(safe_name(&offer.name) && Packet::Offer(offer.clone()).valid())?;
        if free < offer.bytes + u64::from(offer.entries) * 4096 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let target = root.join(&offer.name);
        match target.symlink_metadata() {
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let stage = tempfile::Builder::new().prefix(".rw-").tempdir_in(root)?;
        let guard = directory(stage.path())?;
        Ok(Self {
            current: None,
            dirs: HashSet::new(),
            hash: blake3::Hasher::new(),
            left: offer,
            target,
            _stage_lock: guard,
            stage,
            _parents: parents,
        })
    }

    pub fn write(&mut self, block: Block, live: &impl Fn() -> bool) -> io::Result<bool> {
        let root = self.stage.path().join("payload");
        match block {
            Block::Entry { path, size } => {
                check(self.current.is_none() && self.left.entries > 0)?;
                relative(&path)?;
                let first = self.dirs.is_empty();
                check(
                    first == path.is_empty() && (!first || self.left.directory == size.is_none()),
                )?;
                let full = if first {
                    root
                } else {
                    let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
                    check(self.dirs.contains(parent))?;
                    root.join(&path)
                };
                let _guard = lock_chain(full.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
                entry_hash(&mut self.hash, &path, size);
                self.left.entries -= 1;
                if let Some(len) = size {
                    self.left.bytes = self
                        .left
                        .bytes
                        .checked_sub(len)
                        .ok_or(io::ErrorKind::InvalidData)?;
                    let file = OpenOptions::new()
                        .write(true)
                        .share_mode(0)
                        .create_new(true)
                        .open(full)?;
                    if len > 0 {
                        self.current = Some((BufWriter::with_capacity(65536, file), len));
                    }
                } else {
                    fs::create_dir(full)?;
                    self.dirs.insert(path);
                }
            }
            Block::Data(data) => {
                let (writer, remaining) =
                    self.current.as_mut().ok_or(io::ErrorKind::InvalidData)?;
                check(data.len() as u64 == (*remaining).min(BLOCK as u64))?;
                writer.write_all(&data)?;
                self.hash.update(&data);
                *remaining -= data.len() as u64;
                if *remaining == 0 {
                    writer.flush()?;
                    self.current = None;
                }
            }
            Block::End(digest) => {
                check(
                    self.current.is_none()
                        && self.left.entries == 0
                        && self.left.bytes == 0
                        && self.hash.finalize().as_bytes() == &digest
                        && live(),
                )?;
                // SAFETY: both UTF-16 paths remain live and terminated through the move.
                unsafe {
                    MoveFileExW(
                        PCWSTR(wide(&root).as_ptr()),
                        PCWSTR(wide(&self.target).as_ptr()),
                        MOVE_FILE_FLAGS(0),
                    )
                }?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
