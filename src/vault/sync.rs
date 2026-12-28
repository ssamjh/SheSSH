//! Keeps several PCs the same through a folder that something else syncs, such as OneDrive.
//!
//! Each PC only ever writes its own file there, so there's nothing for the folder's own syncing
//! to clash over. It reads everyone else's and merges them into its own vault, which stays on the PC.

use std::time::SystemTime;

use super::*;
use crate::connections::SyncTo;

/// The vault files in the folder, to notice when one changes.
pub type Listing = Vec<(PathBuf, u64, Option<SystemTime>)>;

/// A snapshot of the vault, to work with while the window carries on.
pub struct Share {
    connections: Connections,
    header: Header,
    key: Key,
    to: SyncTo,
}

/// What came of looking in the folder.
#[derive(Default)]
pub struct Exchange {
    /// The other PCs' copies, to be merged.
    pub incoming: Vec<Connections>,
    /// The other PCs' names.
    pub others: Vec<String>,
    pub problem: Option<String>,
    /// The folder has a vault with another key, so it takes that vault's recovery code.
    pub needs_code: bool,
    /// Pass this to the next [`Share::exchange`]. `None` means it's worth trying again anyway.
    pub seen: Option<Listing>,
}

impl SyncTo {
    pub fn new(folder: PathBuf) -> Self {
        let pc = std::env::var("COMPUTERNAME").unwrap_or("PC".into());
        Self { folder, file: format!("{pc}-{:08x}.vault", u32::generate()) }
    }
}

/// The PC's name from its file's name.
fn pc_name(path: &Path) -> String {
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    name.rsplit_once('-').map_or(&*name, |(pc, _)| pc).to_owned()
}

fn list(folder: &Path) -> io::Result<Listing> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder)? {
        let (path, about) = {
            let entry = entry?;
            (entry.path(), entry.metadata()?)
        };
        if about.is_file() && path.extension().is_some_and(|extension| extension == "vault") {
            files.push((path, about.len(), about.modified().ok()));
        }
    }
    files.sort();
    Ok(files)
}

/// The first version's files were never made for sharing.
fn read_shared_header(file: &[u8]) -> Result<Header> {
    read_header(file).and_then(|header| if header.version < 2 { Err(Error::Damaged) } else { Ok(header) })
}

/// The newest key in the folder that the recovery code opens, other than `known`.
fn find_key(folder: &Path, code: &str, known: Option<KeyId>) -> Result<(Header, Key)> {
    let files = list(folder)?;
    if files.is_empty() {
        return Err(Error::Missing);
    }
    let mut found: Option<(Header, Key)> = None;
    for (path, ..) in files {
        let Ok(file) = fs::read(path) else { continue };
        let Ok(header) = read_shared_header(&file) else { continue };
        if Some(header.key_id) == known || found.as_ref().is_some_and(|best| best.0.generation >= header.generation) {
            continue;
        }
        if let Some(key) = open_recovery(code, &header).filter(|key| read_connections(&file, key).is_ok()) {
            found = Some((header, key));
        }
    }
    found.ok_or(Error::WrongCode)
}

impl Vault {
    /// Makes this PC's vault from the one in a synced folder. The first exchange fills it.
    pub fn join(path: &Path, folder: &Path, code: &str) -> Result<Self> {
        let (header, key) = find_key(folder, code, None)?;
        let mut connections = Connections::default();
        connections.local.sync = Some(SyncTo::new(folder.into()));
        Self::start(path, connections, header.recovery, header.generation, key)
    }

    /// Switches to the key of the vault in the synced folder, keeping what's in this one.
    /// If it fails, nothing has changed.
    pub fn adopt(&mut self, code: &str, device: &impl Device) -> Result<()> {
        let Some(to) = self.connections.local.sync.clone() else { return Ok(()) };
        let (header, key) = find_key(&to.folder, code, Some(self.header.key_id))?;
        self.change_key(key, header.recovery, header.generation.max(self.header.generation), device)
    }

    /// Replaces the recovery code for every PC. The others need the new one to carry on syncing.
    pub fn replace_shared_code(&mut self, device: &impl Device) -> Result<RecoveryCode> {
        // The files left by other PCs go away with the old code, so take in what they have first.
        if let Some(exchange) = self.share().and_then(|share| share.exchange(None)) {
            if exchange.needs_code {
                return Err(Error::NotSynced("Enter the current recovery code first.".into()));
            }
            if let Some(problem) = exchange.problem {
                return Err(Error::NotSynced(problem));
            }
            exchange.incoming.into_iter().for_each(|theirs| self.connections.merge(theirs));
        }
        self.replace_recovery_code(device)
    }

    /// `None` when syncing is off.
    pub fn share(&self) -> Option<Share> {
        let to = self.connections.local.sync.clone()?;
        Some(Share { connections: self.connections.clone(), header: self.header.clone(), key: self.key.clone(), to })
    }
}

impl Share {
    /// Reads the other PCs' files and brings this PC's own up to date. Slow, if the folder is.
    /// Does nothing and returns `None` if the folder is still as it was in `seen`.
    pub fn exchange(self, seen: Option<Listing>) -> Option<Exchange> {
        let files = match list(&self.to.folder) {
            Ok(files) if seen.as_ref() == Some(&files) => return None,
            Ok(files) => files,
            Err(e) => {
                let problem = Some(format!("Can't open the synced folder. {e}"));
                return Some(Exchange { problem, ..Default::default() });
            }
        };
        Some(self.exchange_with(files))
    }

    fn exchange_with(mut self, files: Listing) -> Exchange {
        let own = self.to.folder.join(&self.to.file);
        let joined = files.iter().any(|(path, ..)| *path == own);
        let mut result = Exchange { seen: Some(files.clone()), ..Default::default() };
        let mut retired = Vec::new();
        for (path, ..) in files {
            if path == own {
                continue;
            }
            let pc = pc_name(&path);
            let file = match fs::read(&path) {
                Ok(file) => file,
                // Probably being written right now.
                Err(e) => {
                    result.problem = Some(format!("Can't read {pc}'s file. {e}"));
                    result.seen = None;
                    continue;
                }
            };
            let header = match read_shared_header(&file) {
                Ok(header) => header,
                Err(Error::Newer) => {
                    result.problem = Some(format!("{pc} has a newer version of this app. Update this PC to match."));
                    continue;
                }
                Err(_) => {
                    result.problem = Some(format!("{pc}'s file is damaged or hasn't finished syncing."));
                    continue;
                }
            };
            if header.key_id == self.header.key_id {
                match read_connections(&file, &self.key) {
                    Ok(theirs) => result.incoming.push(theirs),
                    Err(_) => result.problem = Some(format!("{pc}'s file is damaged or hasn't finished syncing.")),
                }
                result.others.push(pc);
            } else if self.connections.local.retired_keys.contains(&header.key_id) {
                retired.push(path);
            } else if !joined || header.generation >= self.header.generation {
                // Adding this PC's file now would only make the other PC ask for a code too.
                return Exchange { needs_code: true, seen: result.seen, ..Default::default() };
            } else {
                result.problem = Some(format!("{pc} still needs the new recovery code."));
            }
        }

        for theirs in &result.incoming {
            self.connections.merge(theirs.clone());
        }
        self.connections.local = Default::default();
        self.header.device = None;
        let current = fs::read(&own).ok().and_then(|file| read_connections(&file, &self.key).ok());
        if current.as_ref() != Some(&self.connections) {
            let saved = encode(&self.header, &self.key, &self.connections).and_then(|bytes| replace_file(&own, &bytes));
            if let Err(e) = saved {
                result.problem = Some(format!("Can't save to the synced folder. {e}"));
                result.seen = None;
                return result;
            }
        }
        // The old recovery code still opens these. What was in them has been merged already.
        for path in retired {
            if fs::remove_file(path).is_err() {
                result.seen = None;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{FakePc, Folder};
    use super::*;
    use crate::connections::{Kind, Settings};

    /// A PC with its own vault, and maybe a synced folder.
    struct Pc {
        chip: FakePc,
        home: Folder,
        vault: Vault,
    }

    impl Pc {
        fn new() -> (Self, RecoveryCode) {
            let (chip, home) = (FakePc::new(), Folder::new());
            let (mut vault, code) = Vault::create(&home.vault()).unwrap();
            vault.lock_to_this_pc(&chip, false).unwrap();
            (Self { chip, home, vault }, code)
        }

        fn joining(folder: &Folder, code: &str) -> Self {
            let (chip, home) = (FakePc::new(), Folder::new());
            let mut vault = Vault::join(&home.vault(), &folder.0, code).unwrap_or_else(|e| panic!("{e}"));
            vault.lock_to_this_pc(&chip, false).unwrap();
            Self { chip, home, vault }
        }

        fn use_folder(&mut self, folder: &Folder) {
            self.vault.connections.local.sync = Some(SyncTo::new(folder.0.clone()));
        }

        /// As the window does it.
        fn sync(&mut self) -> Exchange {
            let mut exchange = self.vault.share().unwrap().exchange(None).unwrap();
            std::mem::take(&mut exchange.incoming).into_iter().for_each(|theirs| self.vault.connections.merge(theirs));
            self.vault.save().unwrap();
            exchange
        }

        fn add(&mut self, name: &str) {
            let host = "10.0.0.1".into();
            self.vault.connections.add(None, name, Kind::Connection { host }, Settings::default());
        }

        fn names(&self) -> Vec<String> {
            let all = &self.vault.connections;
            let mut names: Vec<_> = all.rows("").iter().map(|row| all.item(row.0).unwrap().name.clone()).collect();
            names.sort();
            names
        }

        fn own_file(&self) -> PathBuf {
            let to = self.vault.connections.local.sync.as_ref().unwrap();
            to.folder.join(&to.file)
        }
    }

    #[test]
    fn two_pcs_end_up_the_same() {
        let folder = Folder::new();
        let (mut a, code) = Pc::new();
        a.add("one");
        a.use_folder(&folder);
        a.sync();

        assert!(matches!(Vault::join(&folder.0.join("x"), &folder.0, "wrong"), Err(Error::WrongCode)));
        let empty = Folder::new();
        assert!(matches!(Vault::join(&empty.vault(), &empty.0, &code.0), Err(Error::Missing)));
        let mut b = Pc::joining(&folder, &code.0);
        b.sync();
        assert_eq!(b.names(), ["one"]);

        // Both change something before seeing the other's change.
        a.add("two");
        b.add("three");
        a.sync();
        let exchange = b.sync();
        assert_eq!((exchange.others.len(), exchange.problem), (1, None));
        a.sync();
        assert_eq!(a.names(), ["one", "three", "two"]);
        assert_eq!(b.names(), a.names());

        // Nothing is written when there's nothing new, or the two PCs would set each other off forever.
        let settled = |pc: &mut Pc| {
            let before = fs::read(pc.own_file()).unwrap();
            pc.sync();
            fs::read(pc.own_file()).unwrap() == before
        };
        b.sync();
        a.sync();
        assert!(settled(&mut a) && settled(&mut b));
        let seen = a.sync().seen;
        assert!(a.vault.share().unwrap().exchange(seen).is_none());

        // The shared files say nothing readable, and can't be opened by the chip of any PC.
        for (path, ..) in list(&folder.0).unwrap() {
            let file = fs::read(path).unwrap();
            assert!(!file.windows(3).any(|part| part == b"one"));
            assert!(read_header(&file).unwrap().device.is_none());
        }
        // Each PC still opens its own vault by itself.
        let Pc { chip, home, vault } = b;
        drop(vault);
        assert!(Vault::open(&home.vault(), &chip).is_ok());
    }

    #[test]
    fn a_new_code_locks_out_the_other_pcs_until_they_have_it() {
        let folder = Folder::new();
        let (mut a, old_code) = Pc::new();
        a.use_folder(&folder);
        a.add("one");
        a.sync();
        let mut b = Pc::joining(&folder, &old_code.0);
        b.sync();
        b.add("from b");
        b.sync();

        let new_code = a.vault.replace_shared_code(&a.chip).unwrap_or_else(|e| panic!("{e}"));
        a.sync();
        assert_eq!(a.names(), ["from b", "one"]);
        // Nothing the old code opens is left.
        assert!(!b.own_file().exists());
        assert!(matches!(find_key(&folder.0, &old_code.0, None), Err(Error::WrongCode)));

        // The other PC notices, leaves the folder alone, and keeps its own changes.
        b.add("offline");
        assert!(b.sync().needs_code);
        assert!(!b.own_file().exists());
        assert!(matches!(b.vault.adopt(&old_code.0, &b.chip), Err(Error::WrongCode)));
        assert!(matches!(b.vault.replace_shared_code(&b.chip), Err(Error::NotSynced(_))));
        b.vault.adopt(&new_code.0, &b.chip).unwrap();
        assert!(!b.sync().needs_code);
        assert!(!a.sync().needs_code);
        assert_eq!(a.names(), ["from b", "offline", "one"]);
        assert_eq!(b.names(), a.names());
    }

    #[test]
    fn separate_vaults_are_combined() {
        let folder = Folder::new();
        let (mut a, code) = Pc::new();
        a.use_folder(&folder);
        a.add("one");
        a.sync();
        let (mut b, _) = Pc::new();
        b.add("two");
        // Even if its code has been replaced more often.
        b.vault.replace_recovery_code(&b.chip).unwrap();
        b.use_folder(&folder);
        assert!(b.sync().needs_code);
        b.vault.adopt(&code.0, &b.chip).unwrap();
        b.sync();
        assert!(!a.sync().needs_code);
        assert_eq!(a.names(), ["one", "two"]);
        assert_eq!(b.names(), a.names());
    }

    #[test]
    fn trouble_in_the_folder_loses_nothing() {
        let folder = Folder::new();
        let (mut a, code) = Pc::new();
        a.use_folder(&folder);
        a.add("one");
        a.sync();
        let mut b = Pc::joining(&folder, &code.0);
        b.sync();

        // A file that has only partly arrived, then arrives.
        let whole = fs::read(a.own_file()).unwrap();
        fs::write(a.own_file(), &whole[..whole.len() - 5]).unwrap();
        assert!(b.sync().problem.is_some());
        assert_eq!(b.names(), ["one"]);
        fs::write(a.own_file(), &whole).unwrap();
        assert!(b.sync().problem.is_none());

        // An older copy comes back, as when a backup is restored.
        a.add("two");
        a.sync();
        b.sync();
        fs::write(a.own_file(), &whole).unwrap();
        b.sync();
        assert_eq!(b.names(), ["one", "two"]);
        // A copy made by the sync app is just one more to merge.
        fs::write(folder.0.join("copy (1).vault"), &whole).unwrap();
        assert!(b.sync().problem.is_none());

        fs::write(folder.0.join("NEW-1.vault"), b"{\"version\":99}\nanything").unwrap();
        assert!(b.sync().problem.unwrap().contains("newer version"));
        fs::remove_dir_all(&folder.0).unwrap();
        let exchange = b.sync();
        assert!(exchange.problem.is_some() && exchange.seen.is_none());
        assert_eq!(b.names(), ["one", "two"]);
        // It picks up where it left off once the folder is back.
        fs::create_dir(&folder.0).unwrap();
        assert!(b.sync().problem.is_none() && b.own_file().exists());
    }
}
