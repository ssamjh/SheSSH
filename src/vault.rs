//! The encrypted file that holds everything.
//!
//! The file is one line of JSON (the [`Header`]), then the encrypted [`Connections`].
//! A random key encrypts the connections. The header holds two locked copies of that key:
//! one opens with the recovery code, the other only on this PC (see [`crate::device`]).

pub mod sync;

use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, Generate, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::connections::Connections;
use crate::device::Device;

/// Raise this whenever an older app would misread the file.
const VERSION: u32 = 2;
const NONCE: usize = 24;
/// Crockford's base 32: no I, L, O or U, so a written-down code can't be misread.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

type Key = Zeroizing<[u8; 32]>;
/// Tells keys apart without giving anything away about them.
type KeyId = [u8; 8];
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// There's no vault yet.
    Missing,
    /// This PC can't open the vault, so it takes the recovery code. Holds the reason.
    /// Once it's open, call [`Vault::lock_to_this_pc`] so the code isn't needed next time.
    NeedsCode(String),
    /// Windows Hello was dismissed. Trying again or using the recovery code both work.
    Cancelled,
    WrongCode,
    /// The file was changed by something other than this app.
    Damaged,
    InUse,
    Newer,
    /// The recovery code can't be replaced until this is sorted out.
    NotSynced(String),
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "There's no vault yet."),
            Self::NeedsCode(reason) => write!(f, "This PC can't open the vault: {reason}"),
            Self::Cancelled => write!(f, "Windows Hello was cancelled."),
            Self::WrongCode => write!(f, "That recovery code doesn't open this vault."),
            Self::Damaged => write!(f, "The vault file is damaged or was changed by something else."),
            Self::InUse => write!(f, "The vault is already open in another window."),
            Self::Newer => write!(f, "The vault was saved by a newer version of this app."),
            Self::NotSynced(reason) => write!(f, "The code wasn't replaced, because syncing isn't working. {reason}"),
            Self::Io(e) => write!(f, "Couldn't read or save the vault: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::NotFound { Self::Missing } else { Self::Io(e) }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Header {
    version: u32,
    /// The key, locked by the recovery code.
    recovery: Vec<u8>,
    /// The key, locked to this PC. `None` means the recovery code is needed every time.
    device: Option<DeviceLock>,
    /// Goes up when the recovery code is replaced, which also changes the key.
    #[serde(default)]
    generation: u32,
    #[serde(default)]
    key_id: KeyId,
}

#[derive(Clone, Serialize, Deserialize)]
struct DeviceLock {
    /// Set when Windows Hello is needed too: the message it signs to unlock.
    hello: Option<[u8; 32]>,
    /// Locked by the TPM chip. With Hello on, what's inside is locked again by the signature.
    sealed: Vec<u8>,
}

/// Shown to the user once and never stored.
pub struct RecoveryCode(pub Zeroizing<String>);

pub struct Vault {
    pub connections: Connections,
    path: PathBuf,
    header: Header,
    key: Key,
    /// Stops a second copy of the app from overwriting this one's changes. Released on close.
    _lock: File,
}

impl Vault {
    /// Makes a new vault that only the recovery code opens, until [`Vault::lock_to_this_pc`].
    pub fn create(path: &Path) -> Result<(Self, RecoveryCode)> {
        let key = Key::new(Generate::generate());
        let (code, recovery) = new_code(&key);
        Ok((Self::start(path, Connections::default(), recovery, 1, key)?, code))
    }

    fn start(path: &Path, connections: Connections, recovery: Vec<u8>, generation: u32, key: Key) -> Result<Self> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder).map_err(Error::Io)?;
        }
        let lock = lock(path)?;
        // A lone backup means the vault went missing, which needs a person to look, not an empty new one.
        for existing in [path.to_owned(), backup(path)] {
            if existing.exists() {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "one is already there").into());
            }
        }
        let header = Header { version: VERSION, recovery, device: None, generation, key_id: key_id(&key) };
        let vault = Self { connections, path: path.into(), header, key, _lock: lock };
        vault.save()?;
        Ok(vault)
    }

    /// Can wait on a Windows Hello prompt, so keep it off the window's own thread.
    pub fn open(path: &Path, device: &impl Device) -> Result<Self> {
        Self::open_with(path, |header| match &header.device {
            Some(lock) => unlock(lock, device),
            None => Err(Error::NeedsCode("it isn't locked to a PC.".into())),
        })
    }

    pub fn open_with_code(path: &Path, code: &str) -> Result<Self> {
        Self::open_with(path, |header| open_recovery(code, header).ok_or(Error::WrongCode))
    }

    fn open_with(path: &Path, find_key: impl FnOnce(&Header) -> Result<Key>) -> Result<Self> {
        // Before locking, so that looking for a vault doesn't leave files behind.
        if !path.exists() {
            return Err(Error::Missing);
        }
        let lock = lock(path)?;
        let file = fs::read(path)?;
        let header = read_header(&file)?;
        let key = find_key(&header)?;
        let connections = read_connections(&file, &key)?;
        let mut vault = Self { connections, path: path.into(), header, key, _lock: lock };
        if vault.header.version == 1 {
            vault.connections.upgrade();
            vault.header = Header { version: VERSION, generation: 1, key_id: key_id(&vault.key), ..vault.header };
            vault.save()?;
        }
        Ok(vault)
    }

    /// Keeps the previous version next to the vault, as `.bak`.
    pub fn save(&self) -> Result<()> {
        self.write(&self.header, &self.key, true)
    }

    /// If not, the recovery code is needed every time.
    pub fn is_locked_to_a_pc(&self) -> bool {
        self.header.device.is_some()
    }

    pub fn needs_hello(&self) -> bool {
        self.header.device.as_ref().is_some_and(|lock| lock.hello.is_some())
    }

    /// Lets this PC open the vault without the recovery code, asking for Windows Hello first if `hello`.
    /// Replaces any earlier lock. If it fails, nothing has changed.
    pub fn lock_to_this_pc(&mut self, device: &impl Device, hello: bool) -> Result<()> {
        let device = Some(lock_key(&self.key, device, hello)?);
        self.change_locks(Header { device, ..self.header.clone() }, self.key.clone())
    }

    /// The old code stops working. If it fails, nothing has changed.
    /// When syncing, use [`Vault::replace_shared_code`].
    fn replace_recovery_code(&mut self, device: &impl Device) -> Result<RecoveryCode> {
        // The old code and an old copy of the file reveal the key, so that has to change too.
        let key = Key::new(Generate::generate());
        let (code, recovery) = new_code(&key);
        self.change_key(key, recovery, self.header.generation + 1, device)?;
        Ok(code)
    }

    /// If it fails, nothing has changed.
    fn change_key(&mut self, key: Key, recovery: Vec<u8>, generation: u32, device: &impl Device) -> Result<()> {
        let lock = match self.header.device {
            Some(_) => Some(lock_key(&key, device, self.needs_hello())?),
            None => None,
        };
        let header = Header { version: VERSION, recovery, device: lock, generation, key_id: key_id(&key) };
        let before = self.connections.local.retired_keys.clone();
        let retired = &mut self.connections.local.retired_keys;
        retired.push(self.header.key_id);
        retired.retain(|id| *id != header.key_id);
        let result = self.change_locks(header, key);
        if result.is_err() {
            self.connections.local.retired_keys = before;
        }
        result
    }

    fn change_locks(&mut self, header: Header, key: Key) -> Result<()> {
        self.write(&header, &key, false)?;
        (self.header, self.key) = (header, key);
        Ok(())
    }

    fn write(&self, header: &Header, key: &Key, keep_previous: bool) -> Result<()> {
        let bytes = encode(header, key, &self.connections)?;
        let backup = backup(&self.path);
        if !keep_previous {
            // The backup still has the old locks, so it would be a way around the new ones.
            match fs::remove_file(&backup) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(Error::Io(e)),
                _ => {}
            }
        } else if self.path.exists() {
            fs::copy(&self.path, &backup)?;
        }
        Ok(replace_file(&self.path, &bytes)?)
    }
}

/// Swaps in a finished file, so a crash can't leave half of one.
fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let fresh = path.with_extension("new");
    let mut file = File::create(&fresh)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&fresh, path)
}

fn encode(header: &Header, key: &Key, connections: &Connections) -> io::Result<Vec<u8>> {
    // Room to spare, because growing would leave unwiped copies behind.
    let mut plain = Zeroizing::new(Vec::with_capacity(1 << 20));
    serde_json::to_writer(&mut *plain, connections)?;
    let mut bytes = serde_json::to_vec(header)?;
    bytes.push(b'\n');
    let sealed = seal(key, &plain, &bytes);
    bytes.extend(sealed);
    Ok(bytes)
}

/// The header line, including its line break, and the encrypted rest.
fn split(file: &[u8]) -> Result<(&[u8], &[u8])> {
    let end = file.iter().position(|&byte| byte == b'\n').ok_or(Error::Damaged)? + 1;
    Ok(file.split_at(end))
}

/// Nothing in it can be trusted until [`read_connections`] succeeds.
fn read_header(file: &[u8]) -> Result<Header> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let (line, _) = split(file)?;
    if serde_json::from_slice::<Version>(line).map_err(|_| Error::Damaged)?.version > VERSION {
        return Err(Error::Newer);
    }
    serde_json::from_slice(line).map_err(|_| Error::Damaged)
}

fn read_connections(file: &[u8], key: &Key) -> Result<Connections> {
    let (line, sealed) = split(file)?;
    let plain = open_sealed(key, sealed, line).ok_or(Error::Damaged)?;
    serde_json::from_slice(&plain).map_err(|_| Error::Damaged)
}

fn key_id(key: &Key) -> KeyId {
    // The app's first name. Changing it here or below would lock everyone out of their vaults.
    let hash = Sha256::new().chain_update(b"ssh-manager key id\0").chain_update(**key).finalize();
    hash[..8].try_into().expect("a hash is longer than that")
}

fn backup(path: &Path) -> PathBuf {
    path.with_extension("bak")
}

fn lock(path: &Path) -> Result<File> {
    let file = File::create(path.with_extension("lock")).map_err(Error::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::InUse),
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}

fn seal(key: &Key, plain: &[u8], context: &[u8]) -> Vec<u8> {
    let nonce = XNonce::generate();
    let sealed = XChaCha20Poly1305::new((&**key).into())
        .encrypt(&nonce, Payload { msg: plain, aad: context })
        .expect("a vault can't be big enough to fail");
    [&nonce[..], &sealed].concat()
}

/// `None` if the key is wrong or anything was changed.
fn open_sealed(key: &Key, sealed: &[u8], context: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let (nonce, sealed) = sealed.split_at_checked(NONCE)?;
    let nonce = XNonce::try_from(nonce).ok()?;
    let plain = XChaCha20Poly1305::new((&**key).into()).decrypt(&nonce, Payload { msg: sealed, aad: context });
    plain.ok().map(Zeroizing::new)
}

fn to_key(bytes: Option<Zeroizing<Vec<u8>>>) -> Option<Key> {
    Some(Key::new(bytes?.as_slice().try_into().ok()?))
}

fn open_recovery(code: &str, header: &Header) -> Option<Key> {
    to_key(open_sealed(&code_key(code), &header.recovery, b""))
}

fn lock_key(key: &Key, device: &impl Device, hello: bool) -> Result<DeviceLock> {
    if !hello {
        return Ok(DeviceLock { hello: None, sealed: device.seal(&**key)? });
    }
    let challenge: [u8; 32] = Generate::generate();
    let signature = device.sign(&challenge, true)?;
    let sealed = device.seal(&seal(&hello_key(&signature), &**key, b""))?;
    Ok(DeviceLock { hello: Some(challenge), sealed })
}

fn unlock(lock: &DeviceLock, device: &impl Device) -> Result<Key> {
    let inner = device.open(&lock.sealed)?;
    let key = match &lock.hello {
        Some(challenge) => open_sealed(&hello_key(&device.sign(challenge, false)?), &inner, b""),
        None => Some(inner),
    };
    to_key(key).ok_or_else(|| Error::NeedsCode("its lock doesn't match this PC.".into()))
}

/// The same message always gets the same signature, and only Windows Hello can make it.
fn hello_key(signature: &[u8]) -> Key {
    Key::new(Sha256::new().chain_update(b"ssh-manager hello\0").chain_update(signature).finalize().into())
}

/// Returns a new code, and the key locked by it.
fn new_code(key: &Key) -> (RecoveryCode, Vec<u8>) {
    let random = Zeroizing::new(<[u8; 25]>::generate());
    let mut code = Zeroizing::new(String::with_capacity(29));
    for (i, byte) in random.iter().enumerate() {
        if i > 0 && i % 5 == 0 {
            code.push('-');
        }
        code.push(ALPHABET[(byte % 32) as usize] as char);
    }
    let sealed = seal(&code_key(&code), &**key, b"");
    (RecoveryCode(code), sealed)
}

/// The code is 125 random bits, far too many to guess, so it doesn't need a deliberately slow hash.
fn code_key(code: &str) -> Key {
    let mut hash = Sha256::new().chain_update(b"ssh-manager recovery\0");
    for c in code.chars().filter(char::is_ascii_alphanumeric) {
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        hash.update([c as u8]);
    }
    Key::new(hash.finalize().into())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::connections::{Id, Kind, Settings, SignIn};
    use std::cell::Cell;

    /// A stand-in PC, so the Windows Hello prompts can be answered by a test.
    pub struct FakePc {
        chip: Key,
        /// `None` once the PIN has been reset, which destroys the Hello key.
        hello: Option<[u8; 32]>,
        dismiss: Cell<bool>,
        prompts: Cell<usize>,
    }

    impl FakePc {
        pub fn new() -> Self {
            let hello = Some(Generate::generate());
            Self { chip: Key::new(Generate::generate()), hello, dismiss: false.into(), prompts: 0.into() }
        }
    }

    impl Device for FakePc {
        fn seal(&self, secret: &[u8]) -> Result<Vec<u8>> {
            Ok(seal(&self.chip, secret, b""))
        }
        fn open(&self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
            open_sealed(&self.chip, sealed, b"").ok_or(Error::NeedsCode("different chip".into()))
        }
        fn sign(&self, challenge: &[u8], _: bool) -> Result<Zeroizing<Vec<u8>>> {
            self.prompts.set(self.prompts.get() + 1);
            if self.dismiss.get() {
                return Err(Error::Cancelled);
            }
            let hello = self.hello.ok_or(Error::NeedsCode("PIN was reset".into()))?;
            Ok(Zeroizing::new([&hello, challenge].concat()))
        }
    }

    /// An empty folder that's removed afterwards.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!("shessh-test-{:x}", u64::generate()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        pub fn vault(&self) -> PathBuf {
            self.0.join("test.vault")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A vault holding one server and its password, locked to `pc`.
    fn example(folder: &Folder, pc: &impl Device, hello: bool) -> RecoveryCode {
        let (mut vault, code) = Vault::create(&folder.vault()).unwrap();
        let sign_in = Some(SignIn::Password(Zeroizing::new("hunter2".into())));
        let settings = Settings { username: Some("admin".into()), sign_in, port: None };
        vault.connections.add(None, "proxmox", Kind::Connection { host: "192.168.1.10".into() }, settings);
        vault.lock_to_this_pc(pc, hello).unwrap();
        code
    }

    fn is_example(vault: Result<Vault>) -> bool {
        let vault = vault.unwrap_or_else(|e| panic!("{e}"));
        let id = only(&vault);
        let used = vault.connections.effective(id);
        let password = SignIn::Password(Zeroizing::new("hunter2".into()));
        used.username == (Some("admin"), Some(id)) && used.sign_in == (&password, Some(id))
    }

    /// The ID of the one server in it.
    fn only(vault: &Vault) -> Id {
        vault.connections.rows("")[0].0
    }

    macro_rules! fails {
        ($result:expr, $error:pat) => {
            match $result {
                Err($error) => {}
                Err(e) => panic!("wrong error: {e:?}"),
                Ok(_) => panic!("should have failed"),
            }
        };
    }

    #[test]
    fn reopens_on_the_same_pc_and_reveals_nothing() {
        let (folder, pc) = (Folder::new(), FakePc::new());
        fails!(Vault::open(&folder.vault(), &pc), Error::Missing);
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 0);
        example(&folder, &pc, false);
        assert!(is_example(Vault::open(&folder.vault(), &pc)));
        for file in fs::read_dir(&folder.0).unwrap() {
            let bytes = fs::read(file.unwrap().path()).unwrap();
            for secret in ["proxmox", "192.168.1.10", "admin", "hunter2"] {
                assert!(!bytes.windows(secret.len()).any(|part| part == secret.as_bytes()), "{secret}");
            }
        }
    }

    #[test]
    fn the_first_version_still_opens() {
        let (folder, pc) = (Folder::new(), FakePc::new());
        let key = Key::new(Generate::generate());
        let (code, recovery) = new_code(&key);
        let device = lock_key(&key, &pc, false).unwrap();
        let header = serde_json::json!({ "version": 1, "recovery": recovery, "device": device });
        let line = [&serde_json::to_vec(&header).unwrap()[..], b"\n"].concat();
        let plain = br#"{"next_id":1,"items":[{"id":1,"folder":null,"name":"proxmox",
            "kind":{"Connection":{"host":"192.168.1.10"}},
            "settings":{"port":null,"username":"admin","sign_in":{"Password":"hunter2"}}}],"keys":[]}"#;
        fs::write(folder.vault(), [&line[..], &seal(&key, plain, &line)].concat()).unwrap();

        let vault = Vault::open(&folder.vault(), &pc).unwrap();
        let id = only(&vault);
        drop(vault);
        // It's been saved in the new format, so it keeps the IDs it was given.
        let vault = Vault::open(&folder.vault(), &pc).unwrap();
        assert_eq!((only(&vault), vault.header.version), (id, VERSION));
        assert!(id > 1);
        assert!(is_example(Ok(vault)));
        assert!(is_example(Vault::open_with_code(&folder.vault(), &code.0)));
    }

    #[test]
    fn another_pc_needs_the_code() {
        let (folder, new_pc) = (Folder::new(), FakePc::new());
        let code = example(&folder, &FakePc::new(), false);
        fails!(Vault::open(&folder.vault(), &new_pc), Error::NeedsCode(_));
        fails!(Vault::open_with_code(&folder.vault(), "00000-00000-00000-00000-00000"), Error::WrongCode);
        fails!(Vault::open_with_code(&folder.vault(), ""), Error::WrongCode);
        // Typed by hand: lower case, spaces, and letters for the digits they look like.
        let typed = code.0.to_lowercase().replace('-', " ").replace('0', "o").replace('1', "l");
        let mut vault = Vault::open_with_code(&folder.vault(), &typed).unwrap();
        vault.lock_to_this_pc(&new_pc, false).unwrap();
        drop(vault);
        assert!(is_example(Vault::open(&folder.vault(), &new_pc)));
    }

    #[test]
    fn hello_is_a_real_lock() {
        let (folder, mut pc) = (Folder::new(), FakePc::new());
        let code = example(&folder, &pc, false);
        let mut vault = Vault::open(&folder.vault(), &pc).unwrap();
        vault.save().unwrap();
        assert_eq!(pc.prompts.get(), 0);

        // Dismissing the prompt while turning it on changes nothing.
        pc.dismiss.set(true);
        fails!(vault.lock_to_this_pc(&pc, true), Error::Cancelled);
        assert!(!vault.needs_hello());
        pc.dismiss.set(false);
        vault.lock_to_this_pc(&pc, true).unwrap();
        assert!(vault.needs_hello());
        // The backup from before would open without a prompt.
        assert!(!backup(&folder.vault()).exists());
        drop(vault);

        pc.prompts.set(0);
        assert!(is_example(Vault::open(&folder.vault(), &pc)));
        assert_eq!(pc.prompts.get(), 1);
        pc.dismiss.set(true);
        fails!(Vault::open(&folder.vault(), &pc), Error::Cancelled);
        assert!(is_example(Vault::open_with_code(&folder.vault(), &code.0)));
        // Pretending Hello was never on doesn't skip it.
        let bytes = fs::read(folder.vault()).unwrap();
        let end = bytes.iter().position(|&b| b == b'\n').unwrap();
        let mut header: Header = serde_json::from_slice(&bytes[..end]).unwrap();
        header.device.as_mut().unwrap().hello = None;
        fs::write(folder.vault(), [&serde_json::to_vec(&header).unwrap(), &bytes[end..]].concat()).unwrap();
        fails!(Vault::open(&folder.vault(), &pc), Error::NeedsCode(_));
        fs::write(folder.vault(), &bytes).unwrap();

        // Resetting the PIN destroys the Hello key; the code gets back in.
        pc.dismiss.set(false);
        pc.hello = None;
        fails!(Vault::open(&folder.vault(), &pc), Error::NeedsCode(_));
        pc.hello = Some([7; 32]);
        let mut vault = Vault::open_with_code(&folder.vault(), &code.0).unwrap();
        vault.lock_to_this_pc(&pc, true).unwrap();
        drop(vault);
        assert!(is_example(Vault::open(&folder.vault(), &pc)));
    }

    #[test]
    fn any_changed_byte_is_noticed() {
        let (folder, pc) = (Folder::new(), FakePc::new());
        let code = example(&folder, &pc, false);
        let good = fs::read(folder.vault()).unwrap();
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 1;
            fs::write(folder.vault(), &bad).unwrap();
            assert!(Vault::open(&folder.vault(), &pc).is_err(), "byte {i}");
            assert!(Vault::open_with_code(&folder.vault(), &code.0).is_err(), "byte {i} with the code");
        }
        for length in [0, 1, good.len() / 2, good.len() - 1] {
            fs::write(folder.vault(), &good[..length]).unwrap();
            fails!(Vault::open(&folder.vault(), &pc), Error::Damaged);
        }
        fs::write(folder.vault(), b"{\"version\":3}\nanything").unwrap();
        fails!(Vault::open(&folder.vault(), &pc), Error::Newer);
        fs::write(folder.vault(), &good).unwrap();
        assert!(is_example(Vault::open(&folder.vault(), &pc)));
    }

    #[test]
    fn replacing_the_code_locks_out_the_old_one() {
        let (folder, pc) = (Folder::new(), FakePc::new());
        let old_code = example(&folder, &pc, true);
        let old_key = Vault::open(&folder.vault(), &pc).unwrap().key.clone();
        let mut vault = Vault::open(&folder.vault(), &pc).unwrap();
        let new_code = vault.replace_recovery_code(&pc).unwrap();
        assert!(vault.needs_hello());
        assert!(*vault.key != *old_key);
        drop(vault);
        fails!(Vault::open_with_code(&folder.vault(), &old_code.0), Error::WrongCode);
        assert!(is_example(Vault::open_with_code(&folder.vault(), &new_code.0)));
        assert!(is_example(Vault::open(&folder.vault(), &pc)));
    }

    #[test]
    fn saving_keeps_the_previous_version() {
        let (folder, pc) = (Folder::new(), FakePc::new());
        example(&folder, &pc, false);
        let mut vault = Vault::open(&folder.vault(), &pc).unwrap();
        // Another copy of the app must not be able to overwrite this one's changes.
        fails!(Vault::open(&folder.vault(), &pc), Error::InUse);
        let id = only(&vault);
        vault.connections.item_mut(id).unwrap().settings.username = Some("root".into());
        vault.save().unwrap();
        // A crash part-way through a save leaves only an unfinished `.new` file, which is ignored.
        fs::write(folder.vault().with_extension("new"), b"half a fi").unwrap();
        drop(vault);
        let vault = Vault::open(&folder.vault(), &pc).unwrap();
        assert_eq!(vault.connections.effective(id).username, (Some("root"), Some(id)));
        vault.save().unwrap();
        drop(vault);

        fs::remove_file(folder.vault()).unwrap();
        fails!(Vault::create(&folder.vault()), Error::Io(_));
        fs::copy(backup(&folder.vault()), folder.vault()).unwrap();
        assert!(Vault::open(&folder.vault(), &pc).is_ok());
        fails!(Vault::create(&folder.vault()), Error::Io(_));
    }

    #[test]
    fn codes_are_random_and_easy_to_read() {
        let (_, sealed) = new_code(&Key::new([1; 32]));
        assert_eq!(sealed.len(), NONCE + 32 + 16);
        let codes: std::collections::HashSet<_> =
            (0..100).map(|_| new_code(&Key::new([1; 32])).0.0.to_string()).collect();
        assert_eq!(codes.len(), 100);
        for code in codes {
            assert_eq!(code.split('-').map(str::len).collect::<Vec<_>>(), [5; 5]);
            assert!(!code.contains(['I', 'L', 'O', 'U']));
        }
    }
}
