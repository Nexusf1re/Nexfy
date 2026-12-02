#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::SystemTime,
};

use priority_queue::PriorityQueue;
use thiserror::Error;

use crate::{Error, FileId, authentication::Credentials, error::ErrorKind};

const CACHE_LIMITER_POISON_MSG: &str = "cache limiter mutex should not be poisoned";

/// The extension of an audio file still being written; cached files have none.
const PARTIAL: &str = "part";

/// Write `bytes` beside `path` and move them there: metadata cut short was
/// still found, so it was never fetched again, and the song it describes
/// did not play offline.
fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let partial = path.with_extension(PARTIAL);
    let written = fs::write(&partial, bytes).and_then(|_| fs::rename(&partial, path));
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written
}

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("audio cache location is not configured")]
    Path,
}

impl From<CacheError> for Error {
    fn from(err: CacheError) -> Self {
        Error::failed_precondition(err)
    }
}

/// Some kind of data structure that holds some paths, the size of these files and a timestamp.
/// It keeps track of the file sizes and is able to pop the path with the oldest timestamp if
/// a given limit is exceeded.
struct SizeLimiter {
    queue: PriorityQueue<PathBuf, Reverse<SystemTime>>,
    sizes: HashMap<PathBuf, u64>,
    size_limit: u64,
    in_use: u64,
    /// Files kept whatever their age: counted in `in_use`, never in `queue`,
    /// so pruning passes them by. Listed before they exist, too.
    pinned: HashSet<PathBuf>,
}

impl SizeLimiter {
    /// Creates a new instance with the given size limit.
    fn new(limit: u64) -> Self {
        Self {
            queue: PriorityQueue::new(),
            sizes: HashMap::new(),
            size_limit: limit,
            in_use: 0,
            pinned: HashSet::new(),
        }
    }

    /// Adds an entry to this data structure.
    ///
    /// If this file is already contained, it will be updated accordingly.
    fn add(&mut self, file: &Path, size: u64, accessed: SystemTime) {
        self.in_use += size;
        if !self.pinned.contains(file) {
            self.queue.push(file.to_owned(), Reverse(accessed));
        }
        if let Some(old_size) = self.sizes.insert(file.to_owned(), size) {
            // It's important that decreasing happens after
            // increasing the size, to prevent an overflow.
            self.in_use -= old_size;
        }
    }

    /// Returns true if the limit is exceeded.
    fn exceeds_limit(&self) -> bool {
        self.in_use > self.size_limit
    }

    /// Returns the least recently accessed file if the size of the cache exceeds
    /// the limit.
    ///
    /// The entry is removed from the data structure, but the caller is responsible
    /// to delete the file in the file system.
    fn pop(&mut self) -> Option<PathBuf> {
        if self.exceeds_limit() {
            if let Some((next, _)) = self.queue.pop() {
                if let Some(size) = self.sizes.remove(&next) {
                    self.in_use -= size;
                } else {
                    error!("`queue` and `sizes` should have the same keys.");
                }
                Some(next)
            } else {
                // Only pinned files are left: they stay, over the limit or not.
                None
            }
        } else {
            None
        }
    }

    /// Updates the timestamp of an existing element. Returns `true` if the item did exist.
    fn update(&mut self, file: &Path, access_time: SystemTime) -> bool {
        self.queue
            .change_priority(file, Reverse(access_time))
            .is_some()
            || self.sizes.contains_key(file)
    }

    /// Removes an element with the specified path. Returns `true` if the item did exist.
    fn remove(&mut self, file: &Path) -> bool {
        let queued = self.queue.remove(file).is_some();
        match self.sizes.remove(file) {
            Some(size) => {
                self.in_use -= size;
                true
            }
            None => queued,
        }
    }

    /// Replace the pinned files: the ones no longer pinned can be pruned again,
    /// as if just used.
    fn set_pinned(&mut self, pinned: HashSet<PathBuf>) {
        for file in self.pinned.difference(&pinned) {
            if self.sizes.contains_key(file) {
                self.queue.push(file.clone(), Reverse(SystemTime::now()));
            }
        }
        for file in &pinned {
            self.queue.remove(file);
        }
        self.pinned = pinned;
    }

    /// Bytes in use, and how many of them are pinned.
    fn usage(&self) -> (u64, u64) {
        let pinned = self.pinned.iter().filter_map(|file| self.sizes.get(file)).sum();
        (self.in_use, pinned)
    }
}

struct FsSizeLimiter {
    limiter: Mutex<SizeLimiter>,
}

impl FsSizeLimiter {
    /// Returns access time and file size of a given path.
    fn get_metadata(file: &Path) -> io::Result<(SystemTime, u64)> {
        let metadata = file.metadata()?;

        // The first of the following timestamps which is available will be chosen as access time:
        // 1. Access time
        // 2. Modification time
        // 3. Creation time
        // 4. Current time
        let access_time = metadata
            .accessed()
            .or_else(|_| metadata.modified())
            .or_else(|_| metadata.created())
            .unwrap_or_else(|_| SystemTime::now());

        let size = metadata.len();

        Ok((access_time, size))
    }

    /// Recursively search a directory for files and add them to the `limiter` struct.
    fn init_dir(limiter: &mut SizeLimiter, path: &Path) {
        let list_dir = match fs::read_dir(path) {
            Ok(list_dir) => list_dir,
            Err(e) => {
                warn!("Could not read directory {path:?} in cache dir: {e}");
                return;
            }
        };

        for entry in list_dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    warn!("Could not directory {path:?} in cache dir: {e}");
                    return;
                }
            };

            match entry.file_type() {
                Ok(file_type) if file_type.is_dir() || file_type.is_symlink() => {
                    Self::init_dir(limiter, &entry.path())
                }
                Ok(file_type) if file_type.is_file() => {
                    let path = entry.path();
                    // Left by a save cut short: never a song, only its space.
                    if path.extension().is_some_and(|ext| ext == PARTIAL) {
                        if let Err(e) = fs::remove_file(&path) {
                            warn!("Could not remove partial file {path:?}: {e}");
                        }
                        continue;
                    }
                    match Self::get_metadata(&path) {
                        Ok((access_time, size)) => {
                            limiter.add(&path, size, access_time);
                        }
                        Err(e) => {
                            warn!("Could not read file {path:?} in cache dir: {e}")
                        }
                    }
                }
                Ok(ft) => {
                    warn!(
                        "File {:?} in cache dir has unsupported type {:?}",
                        entry.path(),
                        ft
                    )
                }
                Err(e) => {
                    warn!(
                        "Could not get type of file {:?} in cache dir: {}",
                        entry.path(),
                        e
                    )
                }
            };
        }
    }

    fn add(&self, file: &Path, size: u64) {
        self.limiter
            .lock()
            .expect(CACHE_LIMITER_POISON_MSG)
            .add(file, size, SystemTime::now())
    }

    fn touch(&self, file: &Path) -> bool {
        self.limiter
            .lock()
            .expect(CACHE_LIMITER_POISON_MSG)
            .update(file, SystemTime::now())
    }

    fn remove(&self, file: &Path) -> bool {
        self.limiter
            .lock()
            .expect(CACHE_LIMITER_POISON_MSG)
            .remove(file)
    }

    fn prune_internal<F: FnMut() -> Option<PathBuf>>(mut pop: F) -> Result<(), Error> {
        let mut first = true;
        let mut count = 0;
        let mut last_error = None;

        while let Some(file) = pop() {
            if first {
                debug!("Cache dir exceeds limit, removing least recently used files.");
                first = false;
            }

            let res = fs::remove_file(&file);
            if let Err(e) = res {
                warn!("Could not remove file {file:?} from cache dir: {e}");
                last_error = Some(e);
            } else {
                count += 1;
            }
        }

        if count > 0 {
            info!("Removed {count} cache files.");
        }

        if let Some(err) = last_error {
            Err(err.into())
        } else {
            Ok(())
        }
    }

    fn prune(&self) -> Result<(), Error> {
        Self::prune_internal(|| self.limiter.lock().expect(CACHE_LIMITER_POISON_MSG).pop())
    }

    fn new(path: &Path, limit: u64) -> Result<Self, Error> {
        let mut limiter = SizeLimiter::new(limit);

        Self::init_dir(&mut limiter, path);
        Self::prune_internal(|| limiter.pop())?;

        Ok(Self {
            limiter: Mutex::new(limiter),
        })
    }
}

/// A cache for volume, credentials and audio files.
#[derive(Clone)]
pub struct Cache {
    credentials_location: Option<PathBuf>,
    memory_credentials: Option<Arc<Mutex<Option<Credentials>>>>,
    volume_location: Option<PathBuf>,
    audio_location: Option<PathBuf>,
    size_limiter: Option<Arc<FsSizeLimiter>>,
    /// Audio keys and song metadata, kept so a cached song plays offline.
    /// Outside the audio location: the size limit never prunes them.
    data_location: Option<PathBuf>,
}

impl Cache {
    pub fn new<P: AsRef<Path>>(
        credentials_path: Option<P>,
        volume_path: Option<P>,
        audio_path: Option<P>,
        size_limit: Option<u64>,
    ) -> Result<Self, Error> {
        let mut size_limiter = None;

        if let Some(location) = &credentials_path {
            fs::create_dir_all(location)?;
        }

        let credentials_location = credentials_path
            .as_ref()
            .map(|p| p.as_ref().join("credentials.json"));

        if let Some(location) = &volume_path {
            fs::create_dir_all(location)?;
        }

        let volume_location = volume_path.as_ref().map(|p| p.as_ref().join("volume"));

        if let Some(location) = &audio_path {
            fs::create_dir_all(location)?;

            if let Some(limit) = size_limit {
                let limiter = FsSizeLimiter::new(location.as_ref(), limit)?;
                size_limiter = Some(Arc::new(limiter));
            }
        }

        let audio_location = audio_path.map(|p| p.as_ref().to_owned());

        let cache = Cache {
            credentials_location,
            memory_credentials: None,
            volume_location,
            audio_location,
            size_limiter,
            data_location: None,
        };

        Ok(cache)
    }

    /// Keep each song's audio key and metadata under `dir`, so a song in the
    /// audio cache can play without a connection.
    pub fn with_data_dir(mut self, dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref();
        for sub in ["keys", "meta"] {
            if let Err(e) = fs::create_dir_all(dir.join(sub)) {
                warn!("Could not create {sub} dir in {dir:?}: {e}");
            }
        }
        self.data_location = Some(dir.to_owned());
        self
    }

    fn data_path(&self, sub: &str, name: &str) -> Option<PathBuf> {
        let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        Some(self.data_location.as_ref()?.join(sub).join(name))
    }

    /// The audio key kept for `file`, if it was ever fetched.
    pub fn audio_key(&self, file: FileId) -> Option<[u8; 16]> {
        let bytes = fs::read(self.data_path("keys", &file.to_base16())?).ok()?;
        bytes.try_into().ok()
    }

    pub fn save_audio_key(&self, file: FileId, key: &[u8; 16]) {
        if let Some(path) = self.data_path("keys", &file.to_base16()) {
            if let Err(e) = write_whole(&path, key) {
                warn!("Could not keep audio key {path:?}: {e}");
            }
        }
    }

    /// The metadata kept for `uri` (protobuf bytes), if it was ever fetched.
    pub fn metadata(&self, uri: &str) -> Option<Vec<u8>> {
        fs::read(self.data_path("meta", uri)?).ok()
    }

    pub fn save_metadata(&self, uri: &str, bytes: &[u8]) {
        if let Some(path) = self.data_path("meta", uri) {
            if let Err(e) = write_whole(&path, bytes) {
                warn!("Could not keep metadata {path:?}: {e}");
            }
        }
    }

    /// Keep credentials only in memory, shared by clones of this cache.
    ///
    /// This disables credential file reads and writes, even when `new` was
    /// given a credential directory. Volume and audio caching are unchanged.
    /// Applications can read the reusable credential after connecting and
    /// persist it in their own protected store. Existing files are not removed;
    /// migrating or deleting them remains the application's responsibility.
    pub fn with_memory_credentials(mut self) -> Self {
        self.credentials_location = None;
        self.memory_credentials = Some(Arc::new(Mutex::new(None)));
        self
    }

    pub fn credentials(&self) -> Option<Credentials> {
        if let Some(credentials) = &self.memory_credentials {
            return credentials
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
        }
        let location = self.credentials_location.as_ref()?;

        // This closure is just convencience to enable the question mark operator
        let read = || -> Result<Credentials, Error> {
            let file = File::open(location)?;
            #[cfg(unix)]
            if file.metadata()?.mode() & 0o004 != 0 {
                warn!(
                    "credential file {location:?} is currently world readable, consider using  chmod 600 {location:?} to fix this"
                )
            }
            Ok(serde_json::from_reader(file)?)
        };

        match read() {
            Ok(c) => Some(c),
            Err(e) => {
                // If the file did not exist, the file was probably not written
                // before. Otherwise, log the error.
                if e.kind != ErrorKind::NotFound {
                    warn!("Error reading credentials from cache: {e}");
                }
                None
            }
        }
    }

    pub fn save_credentials(&self, cred: &Credentials) {
        if let Some(credentials) = &self.memory_credentials {
            *credentials.lock().unwrap_or_else(PoisonError::into_inner) = Some(cred.clone());
            return;
        }
        if let Some(location) = &self.credentials_location {
            let mut file = File::options();
            #[cfg(unix)]
            let file = file.mode(0o600);
            let result = file
                .create(true)
                .write(true)
                .truncate(true)
                .open(location)
                .and_then(|file| Ok(serde_json::to_writer(file, cred)?));

            if let Err(e) = result {
                warn!("Cannot save credentials to cache: {e}")
            }
        }
    }

    pub fn volume(&self) -> Option<u16> {
        let location = self.volume_location.as_ref()?;

        let read = || -> Result<u16, Error> {
            let mut file = File::open(location)?;
            let mut contents = String::new();
            file.read_to_string(&mut contents)?;
            Ok(contents.parse()?)
        };

        match read() {
            Ok(v) => Some(v),
            Err(e) => {
                if e.kind != ErrorKind::NotFound {
                    warn!("Error reading volume from cache: {e}");
                }
                None
            }
        }
    }

    pub fn save_volume(&self, volume: u16) {
        if let Some(ref location) = self.volume_location {
            let result = File::create(location).and_then(|mut file| write!(file, "{volume}"));
            if let Err(e) = result {
                warn!("Cannot save volume to cache: {e}");
            }
        }
    }

    pub fn file_path(&self, file: FileId) -> Option<PathBuf> {
        self.audio_location.as_ref().map(|location| {
            let name = file.to_base16();
            let mut path = location.join(&name[0..2]);
            path.push(&name[2..]);
            path
        })
    }

    pub fn file(&self, file: FileId) -> Option<File> {
        let path = self.file_path(file)?;
        match File::open(&path) {
            Ok(file) => {
                if let Some(limiter) = self.size_limiter.as_deref() {
                    if !limiter.touch(&path) {
                        error!("limiter could not touch {path:?}");
                    }
                }
                Some(file)
            }
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    warn!("Error reading file from cache: {e}")
                }
                None
            }
        }
    }

    /// Written beside its place and moved there once whole: a file cut short
    /// (the app killed, the disk full) at its own name looked complete, was
    /// never fetched again and played cut short.
    pub fn save_file<F: Read>(&self, file: FileId, contents: &mut F) -> Result<PathBuf, Error> {
        if let Some(path) = self.file_path(file) {
            if let Some(parent) = path.parent() {
                let partial = path.with_extension(PARTIAL);
                let written = fs::create_dir_all(parent)
                    .and_then(|_| File::create(&partial))
                    .and_then(|mut file| {
                        let size = io::copy(contents, &mut file)?;
                        file.sync_all()?;
                        Ok(size)
                    })
                    .and_then(|size| fs::rename(&partial, &path).map(|_| size));
                match written {
                    Ok(size) => {
                        if let Some(limiter) = self.size_limiter.as_deref() {
                            limiter.add(&path, size);
                            limiter.prune()?;
                        }
                        return Ok(path);
                    }
                    Err(e) => {
                        warn!("Could not save {path:?} to the cache: {e}");
                        let _ = fs::remove_file(&partial);
                    }
                }
            }
        }
        Err(CacheError::Path.into())
    }

    /// Keep `files` whatever the size limit; the ones pinned before and not
    /// now can be pruned again.
    pub fn set_pinned(&self, files: impl IntoIterator<Item = FileId>) {
        if let Some(limiter) = self.size_limiter.as_deref() {
            let pinned = files.into_iter().filter_map(|file| self.file_path(file)).collect();
            limiter.limiter.lock().expect(CACHE_LIMITER_POISON_MSG).set_pinned(pinned);
        }
    }

    /// Change the size limit, removing the least recently used files now if
    /// the cache is over it.
    pub fn set_size_limit(&self, limit: u64) -> Result<(), Error> {
        match self.size_limiter.as_deref() {
            Some(limiter) => {
                limiter.limiter.lock().expect(CACHE_LIMITER_POISON_MSG).size_limit = limit;
                limiter.prune()
            }
            None => Ok(()),
        }
    }

    /// Remove every audio file. Pinned songs stay pinned, for when they are
    /// downloaded again.
    pub fn clear_audio(&self) -> Result<(), Error> {
        let Some(location) = &self.audio_location else {
            return Ok(());
        };
        match fs::remove_dir_all(location) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => fs::create_dir_all(location)?,
        }
        if let Some(limiter) = self.size_limiter.as_deref() {
            let mut limiter = limiter.limiter.lock().expect(CACHE_LIMITER_POISON_MSG);
            limiter.queue.clear();
            limiter.sizes.clear();
            limiter.in_use = 0;
        }
        Ok(())
    }

    /// Bytes the audio cache holds, and how many of them are pinned.
    pub fn audio_usage(&self) -> Option<(u64, u64)> {
        let limiter = self.size_limiter.as_deref()?;
        Some(limiter.limiter.lock().expect(CACHE_LIMITER_POISON_MSG).usage())
    }

    pub fn remove_file(&self, file: FileId) -> Result<(), Error> {
        let path = self.file_path(file).ok_or(CacheError::Path)?;

        fs::remove_file(&path)?;
        if let Some(limiter) = self.size_limiter.as_deref() {
            limiter.remove(&path);
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::time::Duration;

    fn ordered_time(v: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(v)
    }

    #[test]
    fn memory_credentials_share_updates_without_reading_or_writing_files() {
        let root = std::env::temp_dir().join(format!(
            "librespot-memory-credentials-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let disk = Cache::new(Some(&root), Some(&root), None, None).unwrap();
        let original = Credentials::with_password("dummy-old-user", "dummy-old-grant");
        disk.save_credentials(&original);
        let original_file = fs::read(root.join("credentials.json")).unwrap();
        let memory = disk.clone().with_memory_credentials();
        assert!(memory.credentials().is_none());
        let clone = memory.clone();
        let updated = Credentials::with_password("dummy-new-user", "dummy-new-grant");
        clone.save_credentials(&updated);
        assert_eq!(memory.credentials(), Some(updated));
        assert_eq!(
            fs::read(root.join("credentials.json")).unwrap(),
            original_file
        );
        assert_eq!(disk.credentials(), Some(original));
        memory.save_volume(1234);
        assert_eq!(disk.volume(), Some(1234));
        fs::remove_file(root.join("credentials.json")).unwrap();
        memory.save_credentials(&Credentials::with_access_token("dummy-token"));
        assert!(!root.join("credentials.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_size_limiter() {
        let mut limiter = SizeLimiter::new(1000);

        limiter.add(Path::new("a"), 500, ordered_time(2));
        limiter.add(Path::new("b"), 500, ordered_time(1));

        // b (500) -> a (500)  => sum: 1000 <= 1000
        assert!(!limiter.exceeds_limit());
        assert_eq!(limiter.pop(), None);

        limiter.add(Path::new("c"), 1000, ordered_time(3));

        // b (500) -> a (500) -> c (1000)  => sum: 2000 > 1000
        assert!(limiter.exceeds_limit());
        assert_eq!(limiter.pop().as_deref(), Some(Path::new("b")));
        // a (500) -> c (1000)  => sum: 1500 > 1000
        assert_eq!(limiter.pop().as_deref(), Some(Path::new("a")));
        // c (1000)   => sum: 1000 <= 1000
        assert_eq!(limiter.pop().as_deref(), None);

        limiter.add(Path::new("d"), 5, ordered_time(2));
        // d (5) -> c (1000) => sum: 1005 > 1000
        assert_eq!(limiter.pop().as_deref(), Some(Path::new("d")));
        // c (1000)   => sum: 1000 <= 1000
        assert_eq!(limiter.pop().as_deref(), None);

        // Test updating

        limiter.add(Path::new("e"), 500, ordered_time(3));
        //  c (1000) -> e (500)  => sum: 1500 > 1000
        assert!(limiter.update(Path::new("c"), ordered_time(4)));
        // e (500) -> c (1000)  => sum: 1500 > 1000
        assert_eq!(limiter.pop().as_deref(), Some(Path::new("e")));
        // c (1000)  => sum: 1000 <= 1000

        // Test removing
        limiter.add(Path::new("f"), 500, ordered_time(2));
        assert!(limiter.remove(Path::new("c")));
        assert!(!limiter.exceeds_limit());
    }

    /// Gives a few bytes, then fails, as a disk filling up or a cut stream.
    struct Breaks(usize);

    impl Read for Breaks {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::other("cut"));
            }
            let n = self.0.min(buf.len());
            buf[..n].fill(7);
            self.0 -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_save_cut_short_leaves_nothing_that_looks_cached() {
        let root = std::env::temp_dir().join(format!("librespot-partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cache = Cache::new(None, None, Some(&root), Some(u64::MAX)).unwrap();
        let file = FileId::from(&[0xab; 20][..]);
        let path = cache.file_path(file).unwrap();

        assert!(cache.save_file(file, &mut Breaks(100)).is_err());
        assert!(!path.exists());
        assert!(!path.with_extension(PARTIAL).exists());
        assert_eq!(cache.audio_usage(), Some((0, 0)));

        assert_eq!(cache.save_file(file, &mut &[1u8; 64][..]).unwrap(), path);
        assert_eq!(fs::read(&path).unwrap().len(), 64);

        // One left by a process killed mid-save goes at the next start.
        fs::write(path.with_extension(PARTIAL), [1u8; 10]).unwrap();
        let again = Cache::new(None, None, Some(&root), Some(u64::MAX)).unwrap();
        assert!(!path.with_extension(PARTIAL).exists());
        assert_eq!(again.audio_usage(), Some((64, 0)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pinned_files_are_never_pruned() {
        let mut limiter = SizeLimiter::new(100);
        // Pinned before it exists, as a kept song still to download.
        limiter.set_pinned([PathBuf::from("kept")].into_iter().collect());
        limiter.add(Path::new("kept"), 80, ordered_time(1));
        limiter.add(Path::new("a"), 30, ordered_time(2));
        assert_eq!(limiter.pop().as_deref(), Some(Path::new("a")));
        assert_eq!(limiter.pop(), None);
        assert_eq!(limiter.usage(), (80, 80));
        assert!(limiter.update(Path::new("kept"), ordered_time(3)));

        // Unpinned, it is an ordinary file again.
        limiter.set_pinned(HashSet::new());
        limiter.size_limit = 50;
        assert_eq!(limiter.pop().as_deref(), Some(Path::new("kept")));
        assert_eq!(limiter.usage(), (0, 0));
    }
}
