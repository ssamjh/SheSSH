//! Files on a server: listing, copying and deleting them. Nothing here knows about the window.
//!
//! A file is copied under a temporary name and only takes its real name once it's complete, so
//! a copy that's stopped or cut off never ruins the file it was going to replace.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::stream::{self, StreamExt};
use russh_sftp::client::error::Error;
use russh_sftp::client::fs::File;
use russh_sftp::client::{Config, SftpSession};
use russh_sftp::protocol::{FileAttributes, OpenFlags, SftpString, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

/// The signed-in connection a files tab works through. Empty while there isn't one.
pub type Link = Mutex<Option<Arc<SftpSession>>>;
/// A path or name on the server, which doesn't have to be valid text.
pub type Remote = SftpString;
pub type Result<T, E = String> = std::result::Result<T, E>;

pub const LOST: &str = "The connection was lost.";
const REFUSED: &str = "The server refused.";
/// How many files to copy side by side. Small ones mostly wait for the server.
const COPIES: usize = 4;
/// How many other requests to have waiting on the server at once.
const REQUESTS: usize = 32;
const CHUNK: usize = 256 * 1024;
/// Added to a file's name until it's complete.
const PART: &str = ".transfer";

pub async fn start(stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static) -> Result<SftpSession> {
    // A slow upload can take a while to be answered. The connection notices for itself if it's dead.
    // The rest keeps enough on its way at once to be fast on distant servers, as OpenSSH does.
    let config =
        Config { request_timeout_secs: 120, max_concurrent_reads: 64, max_concurrent_writes: 64, ..Default::default() };
    SftpSession::new_with_config(stream, config).await.map_err(explain)
}

fn explain(error: Error) -> String {
    match error {
        Error::Status(status) => match status.status_code {
            StatusCode::PermissionDenied => "You don't have permission.".into(),
            StatusCode::NoSuchFile => "It isn't there.".into(),
            // Most servers only say "Failure".
            StatusCode::Failure => REFUSED.into(),
            _ => status.error_message,
        },
        Error::Timeout => "The server stopped answering.".into(),
        // The second is what requests that were still waiting get.
        Error::IO(_) | Error::UnexpectedBehavior(_) => LOST.into(),
        other => other.to_string(),
    }
}

/// For reading and writing, which can go wrong on either side.
fn explain_io(error: std::io::Error) -> String {
    match error.downcast() {
        Ok(error) => explain(error),
        Err(error) if error.to_string() == "Failure" => REFUSED.into(),
        Err(error) => error.to_string(),
    }
}

#[derive(Clone)]
pub struct Entry {
    pub name: Remote,
    /// Also true for a link to a folder.
    pub folder: bool,
    pub link: bool,
    /// False for things like devices, which can't be copied.
    pub regular: bool,
    pub size: u64,
    /// In seconds since 1970.
    pub changed: u32,
    pub rights: String,
}

pub async fn list(sftp: &Arc<SftpSession>, folder: &Remote) -> Result<Vec<Entry>, Error> {
    let found: Vec<_> = sftp.read_dir(folder.clone()).await?.collect();
    let entries = found
        .into_iter()
        // A name with a slash in it could only be a trick.
        .filter(|entry| {
            !matches!(entry.file_name().as_bytes(), b"" | b"." | b"..") && !entry.file_name().contains(&b'/')
        })
        .map(|entry| {
            let sftp = sftp.clone();
            async move {
                let mut about = entry.metadata();
                let link = about.is_symlink();
                if link && let Ok(target) = sftp.metadata(entry.path()).await {
                    about = target;
                }
                Entry {
                    name: entry.file_name(),
                    folder: about.is_dir(),
                    link,
                    regular: about.is_regular(),
                    size: about.len(),
                    changed: about.mtime.unwrap_or(0),
                    rights: about.permissions().to_string(),
                }
            }
        });
    Ok(stream::iter(entries).buffered(REQUESTS).collect().await)
}

/// A file's size and when it changed, to notice when someone else changes it.
pub type Stamp = (u64, u32);

/// `None` if it isn't there.
async fn stamp(sftp: &SftpSession, path: &Remote) -> Result<Option<Stamp>> {
    match sftp.metadata(path.clone()).await {
        Ok(about) => Ok(Some((about.len(), about.mtime.unwrap_or(0)))),
        Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(e) => Err(explain(e)),
    }
}

/// The folder a path is in. The top one is in itself.
pub fn parent(path: &Remote) -> Remote {
    let end = path.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
    Remote::from(&path[..end.max(1).min(path.len())])
}

/// A folder and all the ones it's in, up to the top.
pub fn up_from(path: &Remote) -> impl Iterator<Item = Remote> + use<> {
    std::iter::successors(Some(path.clone()), |path| Some(parent(path)).filter(|above| above != path))
}

/// The folders among what's in a folder, as full paths in order of name.
pub fn folders(path: &Remote, entries: &[Entry]) -> Vec<Remote> {
    let mut names: Vec<_> = entries.iter().filter(|entry| entry.folder).map(|entry| &entry.name).collect();
    names.sort_by_cached_key(|name| name.to_string_lossy().to_lowercase());
    names.into_iter().map(|name| path.join(name)).collect()
}

/// The folders inside each of these. Any that can't be opened are left out.
pub async fn look_in(sftp: Arc<SftpSession>, paths: Vec<Remote>) -> Vec<(Remote, Vec<Remote>)> {
    let looks = paths.into_iter().map(|path| {
        let sftp = sftp.clone();
        async move { list(&sftp, &path).await.ok().map(|entries| (folders(&path, &entries), path)) }
    });
    let found: Vec<_> = stream::iter(looks).buffer_unordered(COPIES).collect().await;
    found.into_iter().flatten().map(|(inside, path)| (path, inside)).collect()
}

// ---- Copying

enum Way {
    Up { from: PathBuf, to: Remote },
    Down { from: Remote, to: PathBuf },
}

struct Copy {
    way: Way,
    size: u64,
    changed: u32,
    /// There's something with this name already.
    exists: bool,
}

/// Everything a copy will do, worked out before it starts so it can ask about replacing files.
#[derive(Default)]
pub struct Plan {
    /// To be made first, outer ones before the ones inside.
    new_folders: Vec<Way>,
    files: Vec<Copy>,
    /// Links to folders, which could go round in circles, and things that aren't files.
    left_out: usize,
    /// Folders the server wouldn't show what's in.
    closed: Vec<String>,
}

/// One thing to go in a File Explorer window.
pub struct Offered<'a> {
    pub path: &'a Path,
    /// `None` for a folder.
    pub file: Option<(&'a Remote, u64, u32)>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.new_folders.is_empty()
    }

    pub fn is_upload(&self) -> bool {
        self.files.iter().map(|copy| &copy.way).chain(&self.new_folders).any(|way| matches!(way, Way::Up { .. }))
    }

    pub fn files(&self) -> usize {
        self.files.len()
    }

    /// The files that would be replaced.
    pub fn clashes(&self) -> Vec<String> {
        self.files.iter().filter(|copy| copy.exists).map(|copy| copy.way.name()).collect()
    }

    /// What it won't copy, to tell the user.
    pub fn missing(&self) -> Option<String> {
        let closed = || format!("You don't have permission to open {}.", some_of(&self.closed));
        let left_out = match self.left_out {
            1 => "Left out 1 link or special file.".into(),
            count => format!("Left out {count} links or special files."),
        };
        match (self.closed.is_empty(), self.left_out) {
            (true, 0) => None,
            (true, _) => Some(left_out),
            (false, 0) => Some(closed()),
            (false, _) => Some(format!("{} {left_out}", closed())),
        }
    }

    pub fn keep_existing(&mut self) {
        self.files.retain(|copy| !copy.exists);
    }

    /// What a download would create, folders first.
    pub fn offered(&self) -> impl Iterator<Item = Offered<'_>> {
        let folders = self.new_folders.iter().map(|way| (way, None));
        folders.chain(self.files.iter().map(|copy| (&copy.way, Some(copy)))).filter_map(|(way, copy)| match way {
            Way::Down { from, to } => {
                Some(Offered { path: to, file: copy.map(|copy| (from, copy.size, copy.changed)) })
            }
            Way::Up { .. } => None,
        })
    }
}

/// `into` has to exist.
pub async fn plan_upload(sftp: Arc<SftpSession>, paths: Vec<PathBuf>, into: Remote) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut waiting = vec![(paths, into, true)];
    while let Some((paths, into, exists)) = waiting.pop() {
        let there: HashSet<Remote> = if exists {
            sftp.read_dir(into.clone()).await.map_err(explain)?.map(|entry| entry.file_name()).collect()
        } else {
            HashSet::new()
        };
        for path in paths {
            let unreadable = |e| format!("Can't read {}. {e}", path.display());
            // A whole drive has no name.
            let Some(name) = path.file_name() else {
                plan.left_out += 1;
                continue;
            };
            let name = Remote::from(name.to_string_lossy().into_owned());
            let (to, exists) = (into.join(&name), there.contains(&name));
            let about = tokio::fs::metadata(&path).await.map_err(unreadable)?;
            if !about.is_dir() {
                let way = Way::Up { from: path, to };
                plan.files.push(Copy { way, size: about.len(), changed: modified(&about), exists });
            } else if tokio::fs::symlink_metadata(&path).await.map_err(unreadable)?.is_symlink() {
                plan.left_out += 1;
            } else {
                let mut inside = Vec::new();
                let mut folder = tokio::fs::read_dir(&path).await.map_err(unreadable)?;
                while let Some(entry) = folder.next_entry().await.map_err(unreadable)? {
                    inside.push(entry.path());
                }
                if !exists {
                    plan.new_folders.push(Way::Up { from: path, to: to.clone() });
                }
                waiting.push((inside, to, exists));
            }
        }
    }
    Ok(plan)
}

/// With no folder to copy `into`, it plans relative paths that don't replace anything.
pub async fn plan_download(sftp: Arc<SftpSession>, from: Remote, entries: Vec<Entry>, into: PathBuf) -> Result<Plan> {
    let mut plan = Plan::default();
    let relative = into.as_os_str().is_empty();
    let mut waiting = vec![(entries, from, into)];
    let mut top = true;
    while let Some((entries, from, into)) = waiting.pop() {
        let mut taken = HashSet::new();
        for entry in entries {
            // Following a link the user picked is fine, but the ones inside could go round in circles.
            if (entry.folder && entry.link && !top) || !(entry.folder || entry.regular) {
                plan.left_out += 1;
                continue;
            }
            let (from, to) = (from.join(&entry.name), into.join(local_name(&entry.name, &mut taken)));
            let exists = !relative && tokio::fs::symlink_metadata(&to).await.is_ok();
            if entry.folder {
                let inside = match list(&sftp, &from).await {
                    // The rest can still be copied.
                    Err(Error::Status(status)) if status.status_code == StatusCode::PermissionDenied => {
                        plan.closed.push(file_name(&from));
                        continue;
                    }
                    inside => inside.map_err(|e| format!("{}: {}", file_name(&from), explain(e)))?,
                };
                if !exists {
                    plan.new_folders.push(Way::Down { from: from.clone(), to: to.clone() });
                }
                waiting.push((inside, from, to));
            } else {
                let way = Way::Down { from, to };
                plan.files.push(Copy { way, size: entry.size, changed: entry.changed, exists });
            }
        }
        top = false;
    }
    Ok(plan)
}

fn modified(about: &std::fs::Metadata) -> u32 {
    let since = about.modified().ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    since.map_or(0, |time| time.as_secs() as u32)
}

/// Plans fetching one file into a new folder to edit it, and says how it looks on the server now.
pub async fn plan_edit(sftp: Arc<SftpSession>, from: Remote, mut entry: Entry, into: PathBuf) -> Result<(Plan, Stamp)> {
    let seen = stamp(&sftp, &from.join(&entry.name)).await?.ok_or("It isn't there.")?;
    (entry.size, entry.changed) = seen;
    let mut plan = plan_download(sftp, from.clone(), vec![entry], into.clone()).await?;
    plan.new_folders.push(Way::Down { from, to: into });
    Ok((plan, seen))
}

/// Puts an edited file back, and says how it looks on the server afterwards. If it no longer
/// looks the way it was `seen` there, it's left alone and the answer is `None`.
pub async fn save(sftp: Arc<SftpSession>, from: PathBuf, to: Remote, seen: Option<Stamp>) -> Result<Option<Stamp>> {
    if seen.is_some() && stamp(&sftp, &to).await? != seen {
        return Ok(None);
    }
    let changed = modified(&tokio::fs::metadata(&from).await.map_err(|e| e.to_string())?);
    let copier = Copier { sftp, progress: Default::default(), parts: Default::default(), editing: true };
    copier.copy(&Copy { way: Way::Up { from, to: to.clone() }, size: 0, changed, exists: true }).await?;
    stamp(&copier.sftp, &to).await
}

/// A name from the server that's safe to use on Windows. Without this, a hostile server could
/// name a file `..\..\something` to have it written elsewhere. `taken` has the names already
/// used in the same folder, because Windows sees no difference between `Notes` and `notes`.
fn local_name(name: &Remote, taken: &mut HashSet<String>) -> String {
    let mut safe: String = name
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .collect();
    // Windows drops these from the end, which would also turn ".." into the folder above.
    let kept = safe.trim_end_matches(['.', ' ']).len();
    safe.replace_range(kept.., &"_".repeat(safe[kept..].chars().count()));
    let stem = safe.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let numbered = |device: &str| {
        let number = stem.strip_prefix(device).unwrap_or_default();
        number.chars().count() == 1 && number.chars().all(|c| "123456789¹²³".contains(c))
    };
    if matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || numbered("COM") || numbered("LPT") {
        safe.insert(0, '_');
    }
    let (stem, extension) = match safe.rfind('.') {
        Some(dot) if dot > 0 => safe.split_at(dot),
        _ => (&*safe, ""),
    };
    let mut names = std::iter::once(safe.clone()).chain((2..).map(|n| format!("{stem} ({n}){extension}")));
    names.find(|name| taken.insert(name.to_lowercase())).expect("there's always another number")
}

/// How a copy is going, for the window to look at.
#[derive(Default)]
pub struct Progress {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub files_left: AtomicUsize,
    /// The file that started last.
    pub current: Mutex<String>,
}

pub struct Outcome {
    /// What wasn't copied, to try again.
    pub left: Plan,
    pub problem: Option<String>,
}

/// Something half-copied, to be cleared away if it doesn't finish.
#[derive(Clone, PartialEq)]
enum Part {
    Here(PathBuf),
    There(Remote),
}

struct Copier {
    sftp: Arc<SftpSession>,
    progress: Arc<Progress>,
    parts: Mutex<Vec<Part>>,
    /// Whether to write straight into the old file when a new one in its place isn't allowed, or
    /// would belong to someone else.
    editing: bool,
}

/// Copies everything it can, until it's done or `stop` is notified.
pub async fn run(sftp: Arc<SftpSession>, mut plan: Plan, progress: Arc<Progress>, stop: Arc<Notify>) -> Outcome {
    progress.total.store(plan.files.iter().map(|copy| copy.size).sum(), Ordering::Relaxed);
    progress.files_left.store(plan.files.len(), Ordering::Relaxed);
    let copier = Copier { sftp, progress, parts: Default::default(), editing: false };
    let problem = Mutex::new(None);
    let finished = Mutex::new(HashSet::new());
    let failed = |name: String, why: String| {
        problem.lock().unwrap().get_or_insert(format!("{name}: {why}"));
    };
    let work = async {
        for folder in &plan.new_folders {
            if let Err(why) = copier.make_folder(folder).await {
                failed(folder.name(), why);
            }
        }
        let copies = stream::iter(plan.files.iter().enumerate());
        copies
            .for_each_concurrent(COPIES, |(at, copy)| {
                let (copier, finished, failed) = (&copier, &finished, &failed);
                async move {
                    match copier.copy(copy).await {
                        Ok(()) => _ = finished.lock().unwrap().insert(at),
                        Err(why) => failed(copy.way.name(), why),
                    }
                    copier.progress.files_left.fetch_sub(1, Ordering::Relaxed);
                }
            })
            .await;
    };
    tokio::select! {
        () = work => {}
        () = stop.notified() => {}
    }
    let parts = std::mem::take(&mut *copier.parts.lock().unwrap());
    for part in &parts {
        copier.clear(part).await;
    }
    let (finished, problem) = (finished.into_inner().unwrap(), problem.into_inner().unwrap());
    let mut at = 0..;
    plan.files.retain(|_| !finished.contains(&at.next().unwrap()));
    if plan.files.is_empty() && problem.is_none() {
        plan.new_folders.clear();
    }
    Outcome { left: plan, problem }
}

impl Way {
    fn name(&self) -> String {
        match self {
            Way::Up { from, .. } => from.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            Way::Down { from, .. } => file_name(from),
        }
    }
}

/// As many names as fit in a sentence.
pub fn some_of(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first, second, third, _, rest @ ..] if !rest.is_empty() => {
            format!("{first}, {second}, {third} and {} more", rest.len() + 1)
        }
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}

/// The last part of a path, to show.
pub fn file_name(path: &Remote) -> String {
    String::from_utf8_lossy(path.rsplit(|&byte| byte == b'/').next().unwrap_or_default()).into_owned()
}

impl Copier {
    async fn make_folder(&self, folder: &Way) -> Result<()> {
        match folder {
            Way::Up { to, .. } => match self.sftp.create_dir(to.clone()).await {
                Err(e) if !self.sftp.metadata(to.clone()).await.is_ok_and(|about| about.is_dir()) => Err(explain(e)),
                _ => Ok(()),
            },
            Way::Down { to, .. } => tokio::fs::create_dir_all(to).await.map_err(|e| e.to_string()),
        }
    }

    async fn copy(&self, copy: &Copy) -> Result<()> {
        *self.progress.current.lock().unwrap() = copy.way.name();
        let part = match &copy.way {
            Way::Up { to, .. } => Part::There({
                let mut part = self.real_path(to).await;
                part.push_str(PART);
                part
            }),
            Way::Down { to, .. } => Part::Here({
                let mut part = to.clone().into_os_string();
                part.push(PART);
                part.into()
            }),
        };
        self.parts.lock().unwrap().push(part.clone());
        let copied = AtomicU64::new(0);
        let result = match (&copy.way, &part) {
            (Way::Up { from, .. }, Part::There(part)) => self.upload(from, part, copy.changed, &copied).await,
            (Way::Down { from, to }, Part::Here(part)) => self.download(from, part, to, copy.changed, &copied).await,
            _ => unreachable!("the part is always on the side it's copied to"),
        };
        if result.is_err() {
            self.clear(&part).await;
            self.progress.done.fetch_sub(copied.into_inner(), Ordering::Relaxed);
        }
        self.parts.lock().unwrap().retain(|other| *other != part);
        result
    }

    /// Replacing a link replaces the file it points to, and the link stays.
    async fn real_path(&self, path: &Remote) -> Remote {
        match self.sftp.symlink_metadata(path.clone()).await {
            Ok(about) if about.is_symlink() => self.sftp.canonicalize(path.clone()).await.unwrap_or(path.clone()),
            _ => path.clone(),
        }
    }

    async fn upload(&self, from: &Path, part: &Remote, changed: u32, copied: &AtomicU64) -> Result<()> {
        let to = Remote::from(&part[..part.len() - PART.len()]);
        let mut source = tokio::fs::File::open(from).await.map_err(|e| e.to_string())?;
        let old = self.sftp.metadata(to.clone()).await.ok();
        if old.as_ref().is_some_and(|old| old.is_dir()) {
            return Err("There's already a folder with that name.".into());
        }
        let permissions = old.as_ref().and_then(|old| old.permissions).map(|mode| mode & 0o7777);
        // From the start, so that a private file is never readable by others for a moment.
        let attributes = FileAttributes { permissions, ..Default::default() };
        let new = self.start_part(part, attributes.clone(), old.as_ref()).await?;
        let in_place = new.is_none();
        let mut target = match new {
            Some(target) => target,
            None => {
                let flags = OpenFlags::TRUNCATE | OpenFlags::WRITE;
                self.sftp.open_with_flags(to.clone(), flags).await.map_err(explain)?
            }
        };
        let full = |why| if why == REFUSED { "The server refused. Its disk may be full.".into() } else { why };
        self.pour(&mut source, &mut target, copied).await.map_err(full)?;
        // Not every server or user may do these, and the file is fine without.
        if old.is_some() {
            let _ = target.set_metadata(attributes).await;
        }
        let times = FileAttributes { atime: Some(changed), mtime: Some(changed), ..Default::default() };
        let _ = target.set_metadata(times).await;
        target.close().await.map_err(|e| full(explain_io(e)))?;
        if in_place {
            return Ok(());
        }
        if !self.sftp.posix_rename(part.clone(), to.clone()).await.map_err(explain)? {
            // Older servers can't replace a file in one step.
            if old.is_some() {
                self.sftp.remove_file(to.clone()).await.map_err(explain)?;
            }
            self.sftp.rename(part.clone(), to).await.map_err(explain)?;
        }
        Ok(())
    }

    /// Starts the file that will take the old one's place. `None` if the old one has to be written to instead.
    async fn start_part(
        &self,
        part: &Remote,
        attributes: FileAttributes,
        old: Option<&FileAttributes>,
    ) -> Result<Option<File>> {
        let flags = OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE;
        let target = match self.sftp.open_with_flags_and_attributes(part.clone(), flags, attributes).await {
            Err(Error::Status(status))
                if self.editing && old.is_some() && status.status_code == StatusCode::PermissionDenied =>
            {
                return Ok(None);
            }
            target => target.map_err(explain)?,
        };
        if let Some(old) = old {
            // Not every user may do this.
            let owner = FileAttributes { uid: old.uid, gid: old.gid, ..Default::default() };
            let _ = target.set_metadata(owner).await;
            let kept = |new: FileAttributes| (new.uid, new.gid) == (old.uid, old.gid);
            if self.editing && !target.metadata().await.is_ok_and(kept) {
                let _ = target.close().await;
                self.clear(&Part::There(part.clone())).await;
                return Ok(None);
            }
        }
        Ok(Some(target))
    }

    async fn download(&self, from: &Remote, part: &Path, to: &Path, changed: u32, copied: &AtomicU64) -> Result<()> {
        let local = |e: std::io::Error| e.to_string();
        if tokio::fs::metadata(to).await.is_ok_and(|about| about.is_dir()) {
            return Err("There's already a folder with that name.".into());
        }
        let mut source = self.sftp.open(from.clone()).await.map_err(explain)?;
        let mut target = tokio::fs::File::create(part).await.map_err(local)?;
        self.pour(&mut source, &mut target, copied).await?;
        target.flush().await.map_err(local)?;
        let _ = target.into_std().await.set_modified(time(changed));
        tokio::fs::rename(part, to).await.map_err(local)
    }

    async fn pour(
        &self,
        source: &mut (impl AsyncRead + Unpin),
        target: &mut (impl AsyncWrite + Unpin),
        copied: &AtomicU64,
    ) -> Result<()> {
        let mut buffer = vec![0; CHUNK];
        loop {
            let length = source.read(&mut buffer).await.map_err(explain_io)?;
            if length == 0 {
                return Ok(());
            }
            target.write_all(&buffer[..length]).await.map_err(explain_io)?;
            copied.fetch_add(length as u64, Ordering::Relaxed);
            self.progress.done.fetch_add(length as u64, Ordering::Relaxed);
        }
    }

    async fn clear(&self, part: &Part) {
        let clearing = async {
            match part {
                Part::Here(path) => _ = tokio::fs::remove_file(path).await,
                Part::There(path) => _ = self.sftp.remove_file(path.clone()).await,
            }
        };
        // The connection may be gone.
        let _ = tokio::time::timeout(Duration::from_secs(5), clearing).await;
    }
}

pub fn time(seconds: u32) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds.into())
}

// ---- Changing

/// Deletes folders with everything in them. Links are removed, not what they point to.
pub async fn delete(sftp: Arc<SftpSession>, from: Remote, entries: Vec<Entry>) -> Result<()> {
    let (mut folders, mut files) = (Vec::new(), Vec::new());
    let mut waiting = vec![(from, entries)];
    while let Some((from, entries)) = waiting.pop() {
        for entry in entries {
            let path = from.join(&entry.name);
            if entry.folder && !entry.link {
                let inside = list(&sftp, &path).await.map_err(|e| format!("{}: {}", file_name(&path), explain(e)))?;
                folders.push(path.clone());
                waiting.push((path, inside));
            } else {
                files.push(path);
            }
        }
    }
    let removals = files.into_iter().map(|path| {
        let sftp = sftp.clone();
        async move { sftp.remove_file(path.clone()).await.map_err(|e| format!("{}: {}", file_name(&path), explain(e))) }
    });
    let results: Vec<Result<()>> = stream::iter(removals).buffer_unordered(REQUESTS).collect().await;
    results.into_iter().collect::<Result<()>>()?;
    // The ones inside come later in the list, so they go first.
    for path in folders.into_iter().rev() {
        sftp.remove_dir(path.clone()).await.map_err(|e| format!("{}: {}", file_name(&path), explain(e)))?;
    }
    Ok(())
}

pub async fn make_folder(sftp: Arc<SftpSession>, path: Remote) -> Result<()> {
    if sftp.symlink_metadata(path.clone()).await.is_ok() {
        return Err("There's already something with that name.".into());
    }
    sftp.create_dir(path).await.map_err(explain)
}

pub async fn rename(sftp: Arc<SftpSession>, from: Remote, to: Remote) -> Result<()> {
    // Some servers would replace the other file without a word.
    if sftp.symlink_metadata(to.clone()).await.is_ok() {
        return Err("There's already something with that name.".into());
    }
    sftp.rename(from, to).await.map_err(explain)
}

/// Moves things from one folder to another, stopping at the first that can't be.
pub async fn move_to(sftp: Arc<SftpSession>, from: Remote, names: Vec<Remote>, to: Remote) -> Result<()> {
    for name in names {
        let moved = rename(sftp.clone(), from.join(&name), to.join(&name)).await;
        moved.map_err(|why| format!("{}: {why}", name.to_string_lossy()))?;
    }
    Ok(())
}

/// The full path of a folder, which may be given relative to the one signed in to.
pub async fn open_folder(sftp: Arc<SftpSession>, path: Remote) -> Result<(Remote, Vec<Entry>)> {
    let path = sftp.canonicalize(path).await.map_err(explain)?;
    let entries = list(&sftp, &path).await.map_err(explain)?;
    Ok((path, entries))
}

#[cfg(test)]
pub mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Seek, SeekFrom, Write};

    use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, SftpHandle, Status, Version};
    use russh_sftp::server;

    use super::*;

    /// A temporary folder that's removed afterwards.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new() -> Self {
            use std::hash::{BuildHasher, Hasher};
            let id = std::collections::hash_map::RandomState::new().build_hasher().finish();
            let path = std::env::temp_dir().join(format!("shessh-files-{id:x}"));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }

        pub fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.0.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Serves a folder on this PC as if it were a server's `/`.
    struct TestServer {
        root: PathBuf,
        open: HashMap<Vec<u8>, Open>,
        /// Refuses writes past this many bytes, like a full disk.
        room: u64,
    }

    enum Open {
        File(std::fs::File),
        Folder(Vec<File>),
    }

    impl TestServer {
        fn path(&self, path: &Remote) -> PathBuf {
            self.root.join(path.to_str().unwrap().trim_start_matches('/'))
        }

        fn about(path: PathBuf) -> Result<FileAttributes, StatusCode> {
            let about = std::fs::metadata(path).map_err(code)?;
            let changed = about.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs() as u32;
            let permissions = Some(if about.is_dir() { 0o040755 } else { 0o100644 });
            let (atime, mtime) = (Some(changed), Some(changed));
            Ok(FileAttributes { size: Some(about.len()), permissions, atime, mtime, ..Default::default() })
        }
    }

    fn code(error: std::io::Error) -> StatusCode {
        if error.kind() == std::io::ErrorKind::NotFound { StatusCode::NoSuchFile } else { StatusCode::Failure }
    }

    fn done(id: u32, result: std::io::Result<()>) -> Result<Status, StatusCode> {
        result.map_err(code)?;
        Ok(Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() })
    }

    impl server::Handler for TestServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, StatusCode> {
            Ok(Version::new())
        }

        async fn realpath(&mut self, id: u32, path: Remote) -> Result<Name, StatusCode> {
            let path = if path == "." { "/".into() } else { path };
            Ok(Name { id, files: vec![File::dummy(path)] })
        }

        async fn open(
            &mut self,
            id: u32,
            path: Remote,
            flags: OpenFlags,
            _: FileAttributes,
        ) -> Result<Handle, StatusCode> {
            let write = flags.contains(OpenFlags::WRITE);
            let create = flags.contains(OpenFlags::CREATE);
            let place = self.path(&path);
            // Files can be changed in this one, but not added.
            if create && place.parent().unwrap().ends_with("closed") && !place.exists() {
                return Err(StatusCode::PermissionDenied);
            }
            let mut options = std::fs::OpenOptions::new();
            options.read(!write).write(write).create(create).truncate(flags.contains(OpenFlags::TRUNCATE));
            let file = options.open(place).map_err(code)?;
            let handle = format!("{id}").into_bytes();
            self.open.insert(handle.clone(), Open::File(file));
            Ok(Handle { id, handle: handle.into() })
        }

        async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data, StatusCode> {
            let Some(Open::File(file)) = self.open.get_mut(handle.as_bytes()) else { return Err(StatusCode::Failure) };
            file.seek(SeekFrom::Start(offset)).map_err(code)?;
            let mut data = Vec::new();
            file.take(len.into()).read_to_end(&mut data).map_err(code)?;
            if data.is_empty() { Err(StatusCode::Eof) } else { Ok(Data { id, data }) }
        }

        async fn write(
            &mut self,
            id: u32,
            handle: SftpHandle,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<Status, StatusCode> {
            let Some(Open::File(file)) = self.open.get_mut(handle.as_bytes()) else { return Err(StatusCode::Failure) };
            if offset + data.len() as u64 > self.room {
                return Err(StatusCode::Failure);
            }
            file.seek(SeekFrom::Start(offset)).map_err(code)?;
            done(id, file.write_all(&data))
        }

        async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, StatusCode> {
            self.open.remove(handle.as_bytes());
            done(id, Ok(()))
        }

        async fn opendir(&mut self, id: u32, path: Remote) -> Result<Handle, StatusCode> {
            let mut files = Vec::new();
            for entry in std::fs::read_dir(self.path(&path)).map_err(code)? {
                let entry = entry.map_err(code)?;
                let name = entry.file_name().to_string_lossy().into_owned();
                files.push(File::new(name, Self::about(entry.path())?));
            }
            let handle = format!("{id}").into_bytes();
            self.open.insert(handle.clone(), Open::Folder(files));
            Ok(Handle { id, handle: handle.into() })
        }

        async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, StatusCode> {
            match self.open.get_mut(handle.as_bytes()) {
                Some(Open::Folder(files)) if !files.is_empty() => Ok(Name { id, files: std::mem::take(files) }),
                _ => Err(StatusCode::Eof),
            }
        }

        async fn stat(&mut self, id: u32, path: Remote) -> Result<Attrs, StatusCode> {
            Ok(Attrs { id, attrs: Self::about(self.path(&path))? })
        }

        async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, StatusCode> {
            let Some(Open::File(file)) = self.open.get(handle.as_bytes()) else { return Err(StatusCode::Failure) };
            Ok(Attrs {
                id,
                attrs: FileAttributes { size: file.metadata().ok().map(|a| a.len()), ..Default::default() },
            })
        }

        async fn lstat(&mut self, id: u32, path: Remote) -> Result<Attrs, StatusCode> {
            self.stat(id, path).await
        }

        async fn mkdir(&mut self, id: u32, path: Remote, _: FileAttributes) -> Result<Status, StatusCode> {
            done(id, std::fs::create_dir(self.path(&path)))
        }

        async fn remove(&mut self, id: u32, path: Remote) -> Result<Status, StatusCode> {
            done(id, std::fs::remove_file(self.path(&path)))
        }

        async fn rmdir(&mut self, id: u32, path: Remote) -> Result<Status, StatusCode> {
            done(id, std::fs::remove_dir(self.path(&path)))
        }

        async fn rename(&mut self, id: u32, from: Remote, to: Remote) -> Result<Status, StatusCode> {
            // As the oldest version of SFTP has it.
            if self.path(&to).exists() {
                return Err(StatusCode::Failure);
            }
            done(id, std::fs::rename(self.path(&from), self.path(&to)))
        }
    }

    pub async fn connect(root: &Folder, room: u64) -> Arc<SftpSession> {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        server::run(theirs, TestServer { root: root.0.clone(), open: HashMap::new(), room }).await;
        Arc::new(start(ours).await.unwrap())
    }

    async fn go(sftp: &Arc<SftpSession>, plan: Plan) -> (Outcome, Arc<Progress>) {
        let progress = Arc::new(Progress::default());
        (run(sftp.clone(), plan, progress.clone(), Default::default()).await, progress)
    }

    #[tokio::test]
    async fn folders_go_there_and_back() {
        let (server, pc) = (Folder::new(), Folder::new());
        let sftp = connect(&server, u64::MAX).await;
        // Bigger than one request, and not a round number of them.
        let big = "0123456789abcdef".repeat(100_000) + "end";
        pc.write("site/index.html", "hello");
        pc.write("site/assets/big.bin", &big);
        std::fs::create_dir(pc.0.join("site/empty")).unwrap();

        let plan = plan_upload(sftp.clone(), vec![pc.0.join("site")], "/".into()).await.unwrap();
        assert!(plan.is_upload());
        assert_eq!((plan.files.len(), plan.clashes().len()), (2, 0));
        let (outcome, progress) = go(&sftp, plan).await;
        assert!(outcome.problem.is_none() && outcome.left.is_empty());
        assert_eq!(progress.done.load(Ordering::Relaxed), big.len() as u64 + 5);
        assert_eq!(server.read("site/index.html"), "hello");
        assert!(server.read("site/assets/big.bin") == big);
        assert!(server.0.join("site/empty").is_dir());

        let (path, entries) = open_folder(sftp.clone(), ".".into()).await.unwrap();
        assert_eq!((path.to_string(), entries.len(), entries[0].folder), ("/".into(), 1, true));
        let back = pc.0.join("back");
        std::fs::create_dir(&back).unwrap();
        let plan = plan_download(sftp.clone(), path.clone(), entries.clone(), back).await.unwrap();
        assert!(!plan.is_upload());
        let (outcome, _) = go(&sftp, plan).await;
        assert!(outcome.problem.is_none() && outcome.left.is_empty());
        assert!(pc.read("back/site/assets/big.bin") == big);
        assert!(pc.0.join("back/site/empty").is_dir());

        delete(sftp.clone(), path, entries).await.unwrap();
        assert_eq!(std::fs::read_dir(&server.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn replacing_is_asked_about_first() {
        let (server, pc) = (Folder::new(), Folder::new());
        let sftp = connect(&server, u64::MAX).await;
        server.write("docs/old.txt", "theirs");
        pc.write("docs/old.txt", "ours");
        pc.write("docs/new.txt", "new");

        let plan = || plan_upload(sftp.clone(), vec![pc.0.join("docs")], "/".into());
        let mut kept = plan().await.unwrap();
        assert_eq!((kept.clashes(), kept.new_folders.len()), (vec!["old.txt".into()], 0));
        kept.keep_existing();
        assert!(go(&sftp, kept).await.0.problem.is_none());
        assert_eq!((server.read("docs/old.txt"), server.read("docs/new.txt")), ("theirs".into(), "new".into()));

        assert!(go(&sftp, plan().await.unwrap()).await.0.problem.is_none());
        assert_eq!(server.read("docs/old.txt"), "ours");

        let taken = rename(sftp.clone(), "/docs/new.txt".into(), "/docs/old.txt".into()).await;
        assert!(taken.is_err() && make_folder(sftp.clone(), "/docs".into()).await.is_err());
        assert_eq!(server.read("docs/old.txt"), "ours");
    }

    #[tokio::test]
    async fn a_failed_copy_leaves_the_old_file_alone() {
        let (server, pc) = (Folder::new(), Folder::new());
        let sftp = connect(&server, 1_000_000).await;
        server.write("data.bin", "precious");
        let big = pc.write("data.bin", &"x".repeat(3_000_000));
        let small = pc.write("small.txt", "fits");
        let plan = plan_upload(sftp.clone(), vec![big, small], "/".into()).await.unwrap();
        let (outcome, progress) = go(&sftp, plan).await;
        assert_eq!(outcome.problem.unwrap(), "data.bin: The server refused. Its disk may be full.");
        assert_eq!(outcome.left.files.len(), 1);
        assert_eq!(progress.done.load(Ordering::Relaxed), 4);
        assert_eq!((server.read("data.bin"), server.read("small.txt")), ("precious".into(), "fits".into()));
        assert_eq!(std::fs::read_dir(&server.0).unwrap().count(), 2, "the half-copied file is still there");
    }

    #[tokio::test]
    async fn edited_files_go_back() {
        let (server, pc) = (Folder::new(), Folder::new());
        let sftp = connect(&server, 1000).await;
        for folder in ["open", "closed"] {
            let there = server.write(&format!("{folder}/notes.txt"), "old");
            let remote = Remote::from(format!("/{folder}/notes.txt"));
            let from = parent(&remote);
            let entry = list(&sftp, &from).await.unwrap().remove(0);
            let (plan, seen) = plan_edit(sftp.clone(), from, entry, pc.0.join(folder)).await.unwrap();
            assert!(go(&sftp, plan).await.0.problem.is_none());
            let name = format!("{folder}/notes.txt");
            assert_eq!(pc.read(&name), "old");

            let here = pc.write(&name, "edited");
            let save = |seen| save(sftp.clone(), here.clone(), remote.clone(), seen);
            let seen = save(Some(seen)).await.unwrap();
            assert_eq!((server.read(&name), seen.map(|seen| seen.0)), ("edited".into(), Some(6)));

            // Someone else's change is only replaced when asked to, and so is a file that's gone.
            std::fs::write(&there, "someone else's").unwrap();
            assert_eq!(save(seen).await, Ok(None));
            assert_eq!(server.read(&name), "someone else's");
            assert!(save(None).await.unwrap().is_some());
            assert_eq!(server.read(&name), "edited");
            std::fs::remove_file(&there).unwrap();
            assert_eq!(save(seen).await, Ok(None));
            assert_eq!(std::fs::read_dir(there.parent().unwrap()).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn stopping_clears_up() {
        let (server, pc) = (Folder::new(), Folder::new());
        let sftp = connect(&server, u64::MAX).await;
        let big = pc.write("big.bin", &"x".repeat(50_000_000));
        let plan = plan_upload(sftp.clone(), vec![big], "/".into()).await.unwrap();
        let (progress, stop) = (Arc::new(Progress::default()), Arc::new(Notify::new()));
        let copying = tokio::spawn(run(sftp, plan, progress.clone(), stop.clone()));
        while progress.done.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        stop.notify_one();
        let outcome = copying.await.unwrap();
        assert_eq!(outcome.left.files.len(), 1);
        assert_eq!(std::fs::read_dir(&server.0).unwrap().count(), 0);
    }

    #[test]
    fn names_from_a_server_cant_escape() {
        let name = |name: &str| local_name(&name.into(), &mut HashSet::new());
        assert_eq!(name("notes.txt"), "notes.txt");
        assert_eq!(name(".bashrc"), ".bashrc");
        assert_eq!(name("kōrero 🎉.md"), "kōrero 🎉.md");
        assert_eq!(name(r"..\..\evil.exe"), ".._.._evil.exe");
        assert_eq!(name(r"C:\evil.exe"), "C__evil.exe");
        assert_eq!(name("file.txt:hidden"), "file.txt_hidden");
        assert_eq!(name(".."), "__");
        assert_eq!(name("trailing. "), "trailing__");
        assert_eq!(name("con"), "_con");
        assert_eq!(name("COM1.txt"), "_COM1.txt");
        assert_eq!(name("common"), "common");
        assert_eq!(name("a\nb"), "a_b");
        let mut taken = HashSet::new();
        let names = ["Notes.txt", "notes.txt", "NOTES.txt"].map(|name| local_name(&name.into(), &mut taken));
        assert_eq!(names, ["Notes.txt", "notes (2).txt", "NOTES (3).txt"]);
    }

    #[test]
    fn lists_of_names() {
        let names = ["a", "b", "c", "d", "e"].map(String::from);
        for (count, shown) in [(1, "a"), (2, "a and b"), (4, "a, b, c and d"), (5, "a, b, c and 2 more")] {
            assert_eq!(some_of(&names[..count]), shown);
        }
    }

    #[test]
    fn folders_above() {
        for (path, above) in [("/home/sam", "/home"), ("/home", "/"), ("/", "/")] {
            assert_eq!(parent(&path.into()).to_string(), above);
        }
    }
}
