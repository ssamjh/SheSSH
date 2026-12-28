//! Folders, connections and keys, how settings inherit down through folders, and how the
//! copies from several PCs are merged.
//!
//! Every change is stamped with its time, and deletions leave a mark behind, so merging
//! the same copies in any order gives the same result.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use chacha20poly1305::aead::Generate;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Random, so that two PCs never give the same one to different things.
pub type Id = u64;
/// When something was changed. Later changes have higher stamps.
type Stamp = u64;

/// The space left between neighbours, so that something can be moved between them.
const GAP: i64 = 1 << 32;

/// Everything the vault keeps. Holds secrets, so nothing here can be printed with `{:?}`.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connections {
    /// Folders and connections, in the order they're shown.
    items: Vec<Item>,
    keys: Vec<Key>,
    /// Missing from vaults made before servers were remembered.
    #[serde(default)]
    servers: Vec<Server>,
    /// The IDs of deleted items and keys. They stay deleted, whatever another PC still has.
    #[serde(default)]
    deleted: BTreeSet<Id>,
    /// Only about this PC. Never merged, and left out of what other PCs see.
    #[serde(default)]
    pub local: Local,
    /// Only in the first version's files.
    #[serde(default, rename = "next_id", skip_serializing)]
    _next_id: Id,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Local {
    closed_folders: HashSet<Id>,
    pub sync: Option<SyncTo>,
    /// Names of the keys the vault had before its recovery code was replaced.
    pub retired_keys: Vec<[u8; 8]>,
    /// Whether to show files on servers whose names start with a dot. Left out while it's off, so
    /// that version 0.1.0 can still open the vault.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub show_hidden: bool,
}

/// Where this PC leaves its copy for the others, and finds theirs.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncTo {
    pub folder: PathBuf,
    /// The name of this PC's own file.
    pub file: String,
}

/// A server whose fingerprint has been accepted.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    host: String,
    port: u16,
    /// Its public key, as one line of OpenSSH text. `None` once it has been forgotten.
    key: Option<String>,
    #[serde(default)]
    changed: Stamp,
}

impl Server {
    fn is_at(&self, host: &str, port: u16) -> bool {
        self.port == port && self.host.eq_ignore_ascii_case(host)
    }
}

/// Where it is and what it says are stamped apart, so moving something on one PC while
/// editing it on another keeps both changes.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: Id,
    #[serde(default)]
    moved: Stamp,
    pub folder: Option<Id>,
    #[serde(default)]
    order: i64,
    #[serde(default)]
    changed: Stamp,
    pub name: String,
    pub kind: Kind,
    pub settings: Settings,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Kind {
    /// The colour is an index into the app's folder colours.
    Folder {
        colour: usize,
    },
    Connection {
        host: String,
    },
}

/// `None` means inherited.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub port: Option<u16>,
    pub username: Option<String>,
    pub sign_in: Option<SignIn>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum SignIn {
    Key(Id),
    Password(Zeroizing<String>),
    Ask,
}

/// Never changed once it's imported.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub id: Id,
    pub name: String,
    /// Such as "Ed25519" or "RSA 4096".
    pub algorithm: String,
    /// One line, ready for a server's `authorized_keys` file.
    pub public: String,
    /// The key file exactly as it was imported.
    pub text: Zeroizing<String>,
    pub passphrase: Option<Zeroizing<String>>,
}

/// Where to drop an item that's being moved.
#[derive(Clone, Copy, PartialEq)]
pub enum Place {
    /// Last in this folder, or at the top level.
    Into(Option<Id>),
    Before(Id),
    After(Id),
}

/// What a setting ends up as, and the item it was set on. `None` means the app default.
pub type Found<T> = (T, Option<Id>);

pub struct Effective<'a> {
    pub port: Found<u16>,
    /// With no username set anywhere, the user has to be asked.
    pub username: Found<Option<&'a str>>,
    pub sign_in: Found<&'a SignIn>,
}

/// A stamp for a change to something last changed at `previous`. It's always later than that, even
/// if the other PC's clock is ahead. The random end keeps two PCs from ever sharing one.
fn stamp(previous: Stamp) -> Stamp {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    (now << 16 | u64::generate() >> 48).max(previous + 1)
}

impl Connections {
    pub fn add(&mut self, folder: Option<Id>, name: &str, kind: Kind, settings: Settings) -> Id {
        let id = u64::generate();
        // The folder may have been deleted on another PC in the meantime.
        let folder = folder.filter(|&folder| self.item(folder).is_some());
        let order = self.items.last().map_or(0, |last| last.order + GAP);
        let now = stamp(0);
        self.items.push(Item { id, moved: now, folder, order, changed: now, name: name.into(), kind, settings });
        id
    }

    pub fn item(&self, id: Id) -> Option<&Item> {
        self.items.iter().find(|item| item.id == id)
    }

    /// For changing its name, kind or settings. Move it with [`Connections::move_to`].
    pub fn item_mut(&mut self, id: Id) -> Option<&mut Item> {
        let item = self.items.iter_mut().find(|item| item.id == id)?;
        item.changed = stamp(item.changed);
        Some(item)
    }

    pub fn is_closed(&self, folder: Id) -> bool {
        self.local.closed_folders.contains(&folder)
    }

    pub fn toggle_folder(&mut self, folder: Id) {
        if !self.local.closed_folders.remove(&folder) {
            self.local.closed_folders.insert(folder);
        }
    }

    /// The item itself, then its folder, then that folder's folder, up to the top.
    pub fn lineage(&self, id: impl Into<Option<Id>>) -> impl Iterator<Item = &Item> {
        std::iter::successors(id.into().and_then(|id| self.item(id)), |item| self.item(item.folder?))
    }

    /// Every connection in the folder and its subfolders, in the order they're shown.
    pub fn connections_in(&self, folder: Id) -> Vec<&Item> {
        let inside = self.items.iter().filter(|item| item.folder == Some(folder));
        inside
            .flat_map(|item| match item.kind {
                Kind::Connection { .. } => vec![item],
                Kind::Folder { .. } => self.connections_in(item.id),
            })
            .collect()
    }

    /// The nearest folder's colour. `None` outside any folder.
    pub fn colour(&self, id: impl Into<Option<Id>>) -> Option<usize> {
        self.lineage(id).find_map(|item| match item.kind {
            Kind::Folder { colour } => Some(colour),
            Kind::Connection { .. } => None,
        })
    }

    /// The items to list, top to bottom, and how deeply each is nested. A search looks inside
    /// closed folders and keeps the folders around each match.
    pub fn rows(&self, search: &str) -> Vec<(Id, usize)> {
        let mut rows = Vec::new();
        self.add_rows(None, 0, &search.trim().to_lowercase(), &mut rows);
        rows
    }

    fn add_rows(&self, folder: Option<Id>, depth: usize, search: &str, rows: &mut Vec<(Id, usize)>) {
        for item in self.items.iter().filter(|item| item.folder == folder) {
            let named = item.name.to_lowercase().contains(search);
            match &item.kind {
                Kind::Connection { host } if named || host.to_lowercase().contains(search) => {
                    rows.push((item.id, depth))
                }
                Kind::Connection { .. } => {}
                Kind::Folder { .. } => {
                    rows.push((item.id, depth));
                    let before = rows.len();
                    if !search.is_empty() || !self.is_closed(item.id) {
                        // A folder that matches by name shows everything in it.
                        self.add_rows(Some(item.id), depth + 1, if named { "" } else { search }, rows);
                    }
                    if !named && rows.len() == before {
                        rows.pop();
                    }
                }
            }
        }
    }

    /// Deletes a folder's contents too.
    pub fn remove(&mut self, id: Id) {
        let doomed: Vec<Id> = self
            .items
            .iter()
            .filter(|item| self.lineage(item.id).any(|above| above.id == id))
            .map(|item| item.id)
            .collect();
        self.items.retain(|item| !doomed.contains(&item.id));
        self.local.closed_folders.retain(|id| !doomed.contains(id));
        self.deleted.extend(doomed);
    }

    pub fn keys(&self) -> &[Key] {
        &self.keys
    }

    pub fn key(&self, id: Id) -> Option<&Key> {
        self.keys.iter().find(|key| key.id == id)
    }

    /// Gives the key an ID.
    pub fn add_key(&mut self, key: Key) {
        self.keys.push(Key { id: u64::generate(), ..key });
        self.sort();
    }

    pub fn remove_key(&mut self, id: Id) {
        self.keys.retain(|key| key.id != id);
        self.deleted.insert(id);
    }

    /// The address and port a connection uses. `None` for folders.
    pub fn address(&self, id: Id) -> Option<(&str, u16)> {
        match &self.item(id)?.kind {
            Kind::Connection { host } => Some((host, self.effective(id).port.0)),
            Kind::Folder { .. } => None,
        }
    }

    /// The public key accepted for this server before.
    pub fn known_key(&self, host: &str, port: u16) -> Option<&str> {
        self.servers.iter().find(|server| server.is_at(host, port))?.key.as_deref()
    }

    /// Saves the public key accepted for a server. `None` forgets it.
    pub fn set_known_key(&mut self, host: &str, port: u16, key: Option<String>) {
        match self.servers.iter_mut().find(|server| server.is_at(host, port)) {
            Some(server) => (server.key, server.changed) = (key, stamp(server.changed)),
            None => self.servers.push(Server { host: host.into(), port, key, changed: stamp(0) }),
        }
    }

    /// The items this key is set on, not those that inherit it.
    pub fn key_users(&self, key: Id) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(move |item| item.settings.sign_in == Some(SignIn::Key(key)))
    }

    /// Returns false, changing nothing, if the item can't go there, such as a folder into itself.
    pub fn move_to(&mut self, id: Id, place: Place) -> bool {
        let folder = match place {
            Place::Into(folder) => folder,
            Place::Before(next) | Place::After(next) if next != id => match self.item(next) {
                Some(next) => next.folder,
                None => return false,
            },
            _ => return false,
        };
        if let Some(folder) = folder {
            let is_folder = self.item(folder).is_some_and(|item| matches!(item.kind, Kind::Folder { .. }));
            if !is_folder || self.lineage(folder).any(|item| item.id == id) {
                return false;
            }
        }
        let position = |items: &[Item], id| items.iter().position(|item| item.id == id);
        let Some(from) = position(&self.items, id) else { return false };
        let mut item = self.items.remove(from);
        let to = match place {
            Place::Into(_) => None,
            Place::Before(next) => position(&self.items, next),
            Place::After(next) => position(&self.items, next).map(|i| i + 1),
        };
        let to = to.unwrap_or(self.items.len());
        (item.folder, item.moved) = (folder, stamp(item.moved));
        let before = to.checked_sub(1).map(|i| self.items[i].order);
        let after = self.items.get(to).map(|next| next.order);
        let order = match (before, after) {
            (None, None) => Some(0),
            (Some(before), None) => Some(before + GAP),
            (None, Some(after)) => Some(after - GAP),
            (Some(before), Some(after)) => (after - before > 1).then(|| before + (after - before) / 2),
        };
        item.order = order.unwrap_or_default();
        self.items.insert(to, item);
        if order.is_none() {
            self.space_out();
        }
        true
    }

    /// Makes room between neighbours that have none left.
    fn space_out(&mut self) {
        for (i, item) in self.items.iter_mut().enumerate() {
            (item.order, item.moved) = (i as i64 * GAP, stamp(item.moved));
        }
    }

    /// The nearest value wins, at any depth. Given a folder, that's what a new item in it would inherit.
    pub fn effective(&self, id: impl Into<Option<Id>>) -> Effective<'_> {
        let id = id.into();
        fn nearest<'a, T>(
            mut lineage: impl Iterator<Item = &'a Item>,
            get: impl Fn(&'a Settings) -> Option<T>,
        ) -> Option<(T, Option<Id>)> {
            lineage.find_map(|item| Some((get(&item.settings)?, Some(item.id))))
        }
        Effective {
            port: nearest(self.lineage(id), |s| s.port).unwrap_or((22, None)),
            username: nearest(self.lineage(id), |s| s.username.as_deref().map(Some)).unwrap_or((None, None)),
            sign_in: nearest(self.lineage(id), |s| s.sign_in.as_ref()).unwrap_or((&SignIn::Ask, None)),
        }
    }

    // ---- Several PCs

    /// Takes in another PC's copy. For each thing changed on both, the later change wins.
    pub fn merge(&mut self, other: Connections) {
        self.deleted.extend(other.deleted);
        for theirs in other.items {
            let Some(mine) = self.items.iter_mut().find(|item| item.id == theirs.id) else {
                self.items.push(theirs);
                continue;
            };
            let place = |item: &Item| (item.moved, item.folder, item.order);
            if place(&theirs) > place(mine) {
                (mine.moved, mine.folder, mine.order) = place(&theirs);
            }
            if theirs.changed > mine.changed {
                (mine.changed, mine.name, mine.kind, mine.settings) =
                    (theirs.changed, theirs.name, theirs.kind, theirs.settings);
            }
        }
        for theirs in other.keys {
            if self.key(theirs.id).is_none() {
                self.keys.push(theirs);
            }
        }
        for theirs in other.servers {
            match self.servers.iter_mut().find(|server| server.is_at(&theirs.host, theirs.port)) {
                Some(mine) if theirs.changed > mine.changed => *mine = theirs,
                Some(_) => {}
                None => self.servers.push(theirs),
            }
        }
        self.items.retain(|item| !self.deleted.contains(&item.id));
        self.keys.retain(|key| !self.deleted.contains(&key.id));
        self.mend();
        self.sort();
    }

    /// Two changes that were fine apart can clash: something added to a folder that was deleted,
    /// or two folders moved into each other. Those go to the top level, where they can be seen.
    fn mend(&mut self) {
        let folders: HashSet<Id> =
            self.items.iter().filter(|item| matches!(item.kind, Kind::Folder { .. })).map(|item| item.id).collect();
        for item in &mut self.items {
            item.folder = item.folder.filter(|folder| folders.contains(folder));
        }
        // Going up from anywhere reaches the top in fewer steps than there are items, unless it's in a loop.
        while let Some(looped) = self.items.iter().find_map(|item| self.lineage(item.id).nth(self.items.len())) {
            let start = looped.id;
            let rest = self.lineage(start).skip(1).take_while(|item| item.id != start).map(|item| item.id);
            // Every PC has to pick the same one.
            let lowest = rest.fold(start, Id::min);
            for item in self.items.iter_mut().filter(|item| item.id == lowest) {
                item.folder = None;
            }
        }
    }

    fn sort(&mut self) {
        self.items.sort_by_key(|item| (item.order, item.id));
        self.keys.sort_by_cached_key(|key| (key.name.to_lowercase(), key.id));
    }

    /// The first version numbered things from 1, which would clash with another PC's.
    pub fn upgrade(&mut self) {
        let ids = self.items.iter().map(|item| item.id).chain(self.keys.iter().map(|key| key.id));
        let new: BTreeMap<Id, Id> = ids.map(|id| (id, u64::generate())).collect();
        let renew = |id: Id| new.get(&id).copied().unwrap_or(id);
        for item in &mut self.items {
            (item.id, item.folder) = (renew(item.id), item.folder.map(renew));
            if let Some(SignIn::Key(key)) = &mut item.settings.sign_in {
                *key = renew(*key);
            }
        }
        for key in &mut self.keys {
            key.id = renew(key.id);
        }
        self.space_out();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(host: &str) -> Kind {
        Kind::Connection { host: host.into() }
    }

    fn folder() -> Kind {
        Kind::Folder { colour: 0 }
    }

    fn password(text: &str) -> SignIn {
        SignIn::Password(Zeroizing::new(text.into()))
    }

    #[test]
    fn servers_are_remembered_by_address_and_port() {
        let mut all = Connections::default();
        for (port, key) in [(22, "old"), (2222, "other"), (22, "new")] {
            all.set_known_key("NAS.local", port, Some(key.into()));
        }
        assert_eq!(all.known_key("nas.LOCAL", 22), Some("new"));
        assert_eq!(all.known_key("nas", 22), None);
        all.set_known_key("nas.local", 22, None);
        assert_eq!((all.known_key("nas.local", 22), all.known_key("nas.local", 2222)), (None, Some("other")));
    }

    #[test]
    fn the_first_version_is_upgraded() {
        let mut all: Connections = serde_json::from_str(
            r#"{"next_id":3,"items":[
                {"id":1,"folder":null,"name":"Lab","kind":{"Folder":{"colour":2,"collapsed":true}},
                 "settings":{"port":2222,"username":null,"sign_in":{"Key":3}}},
                {"id":2,"folder":1,"name":"nas","kind":{"Connection":{"host":"10.0.0.2"}},
                 "settings":{"port":null,"username":null,"sign_in":null}}],
              "keys":[{"id":3,"name":"mine","algorithm":"Ed25519","public":"p","text":"t","passphrase":null}],
              "servers":[{"host":"10.0.0.2","port":2222,"key":"k"}]}"#,
        )
        .unwrap();
        all.upgrade();
        let rows = all.rows("");
        assert_eq!(
            rows.iter().map(|&(id, depth)| (all.item(id).unwrap().name.as_str(), depth)).collect::<Vec<_>>(),
            [("Lab", 0), ("nas", 1)]
        );
        assert!(rows.iter().all(|row| row.0 > 3));
        let used = all.effective(rows[1].0);
        assert_eq!(used.port, (2222, Some(rows[0].0)));
        assert!(matches!(used.sign_in.0, SignIn::Key(key) if all.key(*key).unwrap().name == "mine"));
        assert_eq!(all.known_key("10.0.0.2", 2222), Some("k"));
        // What's saved now reads back the same.
        let saved: Connections = serde_json::from_str(&serde_json::to_string(&all).unwrap()).unwrap();
        assert!(saved == Connections { _next_id: 0, ..all });
    }

    /// Merges both ways, checks both PCs agree, and returns the outcome.
    fn merged(a: &Connections, b: &Connections) -> Connections {
        let (mut one, mut two) = (a.clone(), b.clone());
        one.merge(b.clone());
        two.merge(a.clone());
        for all in [&mut one, &mut two] {
            all.servers.sort_by(|a, b| (&a.host, a.port).cmp(&(&b.host, b.port)));
            all.local = Local::default();
        }
        assert!(one == two);
        // Seeing the same copies again changes nothing.
        let mut again = one.clone();
        again.merge(a.clone());
        again.merge(b.clone());
        assert!(again == one);
        one
    }

    fn names(all: &Connections) -> Vec<(&str, usize)> {
        all.rows("").into_iter().map(|(id, depth)| (all.item(id).unwrap().name.as_str(), depth)).collect()
    }

    #[test]
    fn changes_from_two_pcs_are_merged() {
        let mut a = Connections::default();
        let settings = Settings::default;
        let lab = a.add(None, "Lab", folder(), settings());
        let nas = a.add(Some(lab), "nas", connection("10.0.0.2"), settings());
        let web = a.add(None, "web", connection("example.com"), settings());
        a.set_known_key("nas", 22, Some("old".into()));
        let mut b = a.clone();

        // Different things, and different sides of the same thing, all survive.
        a.add(None, "from a", connection("a"), settings());
        a.item_mut(nas).unwrap().settings.port = Some(2222);
        b.add(Some(lab), "from b", connection("b"), settings());
        assert!(b.move_to(nas, Place::Into(None)));
        b.set_known_key("nas", 22, Some("new".into()));
        a.toggle_folder(lab);
        let mut both = merged(&a, &b);
        let mut expected = [("Lab", 0), ("from b", 1), ("from a", 0), ("nas", 0), ("web", 0)];
        let mut found = names(&both);
        expected.sort();
        found.sort();
        assert_eq!(found, expected);
        assert_eq!(both.effective(nas).port.0, 2222);
        assert_eq!(both.known_key("nas", 22), Some("new"));

        // The later edit wins, even from a PC whose clock is behind.
        let mut fast = both.clone();
        fast.item_mut(web).unwrap().name = "fast".into();
        fast.items.iter_mut().find(|item| item.id == web).unwrap().changed += 1 << 50;
        both.merge(fast.clone());
        both.item_mut(web).unwrap().name = "later".into();
        assert_eq!(merged(&both, &fast).item(web).unwrap().name, "later");

        // A deletion beats an edit, and forgetting a server beats having known it.
        let mut gone = both.clone();
        gone.remove(web);
        gone.set_known_key("nas", 22, None);
        both.item_mut(web).unwrap().name = "too late".into();
        let both = merged(&both, &gone);
        assert!(both.item(web).is_none() && both.known_key("nas", 22).is_none());
    }

    #[test]
    fn clashing_changes_never_hide_anything() {
        let mut a = Connections::default();
        let settings = Settings::default;
        let x = a.add(None, "X", folder(), settings());
        let y = a.add(None, "Y", folder(), settings());
        let inside = a.add(Some(x), "inside", connection("h"), settings());
        let mut b = a.clone();
        // Two folders moved into each other.
        assert!(a.move_to(x, Place::Into(Some(y))));
        assert!(b.move_to(y, Place::Into(Some(x))));
        let looped = merged(&a, &b);
        assert_eq!(looped.rows("").len(), 3);
        assert!(looped.lineage(inside).count() == 2 || looped.lineage(inside).count() == 3);

        // Something put in a folder that the other PC deleted.
        let mut c = looped.clone();
        let mut d = looped.clone();
        c.remove(x);
        d.add(Some(x), "new", connection("n"), settings());
        let left = merged(&c, &d);
        assert!(names(&left).contains(&("new", 0)), "{:?}", names(&left));
    }

    #[test]
    fn there_is_always_room_to_move() {
        let mut all = Connections::default();
        let ids: Vec<Id> =
            (0..4).map(|i| all.add(None, &i.to_string(), connection("h"), Settings::default())).collect();
        for i in 0..200 {
            // Keeps putting things straight after the first one.
            let id = ids[1 + i % 3];
            assert!(all.move_to(id, Place::After(ids[0])));
            assert_eq!((all.items[0].id, all.items[1].id), (ids[0], id));
            assert!(all.items.windows(2).all(|pair| pair[0].order < pair[1].order), "move {i}");
        }
    }

    #[test]
    fn nothing_set_uses_the_app_defaults() {
        let mut all = Connections::default();
        let id = all.add(None, "nas", connection("10.0.0.2"), Settings::default());
        let used = all.effective(id);
        assert_eq!((used.port, used.username), ((22, None), (None, None)));
        assert!(used.sign_in == (&SignIn::Ask, None));
    }

    /// The example from the plan: `Local` sets the username and key, `Lab` the port.
    #[test]
    fn nearest_value_wins_at_any_depth() {
        let mut all = Connections::default();
        let local = Settings { username: Some("admin".into()), sign_in: Some(SignIn::Key(99)), port: None };
        let local = all.add(None, "Local", folder(), local);
        let lab = all.add(Some(local), "Lab", folder(), Settings { port: Some(2222), ..Default::default() });
        let mut deepest = lab;
        for depth in 0..50 {
            deepest = all.add(Some(deepest), &format!("level {depth}"), folder(), Settings::default());
        }
        let k3s = all.add(Some(deepest), "k3s-1", connection("192.168.1.41"), Settings::default());

        let used = all.effective(k3s);
        assert_eq!((used.port, used.username), ((2222, Some(lab)), (Some("admin"), Some(local))));
        assert!(used.sign_in == (&SignIn::Key(99), Some(local)));

        // Overriding one setting leaves the other two inherited.
        all.item_mut(k3s).unwrap().settings.username = Some("root".into());
        let used = all.effective(k3s);
        assert_eq!((used.port, used.username), ((2222, Some(lab)), (Some("root"), Some(k3s))));
        assert!(used.sign_in == (&SignIn::Key(99), Some(local)));

        // "Ask me" is a choice of its own, so it must hide the folder's key.
        all.item_mut(k3s).unwrap().settings.sign_in = Some(SignIn::Ask);
        assert!(all.effective(k3s).sign_in == (&SignIn::Ask, Some(k3s)));
        // Clearing an override goes back to inheriting.
        all.item_mut(k3s).unwrap().settings = Settings::default();
        assert_eq!(all.effective(k3s).username, (Some("admin"), Some(local)));
        // A neighbour outside `Lab` never sees its port.
        let nas = all.add(Some(local), "nas", connection("192.168.1.20"), Settings::default());
        assert_eq!(all.effective(nas).port, (22, None));
    }

    #[test]
    fn moving_changes_what_is_inherited() {
        let mut all = Connections::default();
        let port = |port| Settings { port: Some(port), ..Default::default() };
        let a = all.add(None, "A", folder(), port(1000));
        let b = all.add(None, "B", folder(), Settings { sign_in: Some(password("hunter2")), ..port(2000) });
        let inner = all.add(Some(a), "inner", folder(), Settings::default());
        let host = all.add(Some(inner), "host", connection("h"), Settings::default());
        assert_eq!(all.effective(host).port, (1000, Some(a)));

        assert!(all.move_to(inner, Place::Into(Some(b))));
        assert_eq!(all.effective(host).port, (2000, Some(b)));
        assert!(all.effective(host).sign_in == (&password("hunter2"), Some(b)));
        assert!(all.move_to(inner, Place::Into(None)));
        assert_eq!(all.effective(host).port, (22, None));

        // A folder can't go inside itself, and nothing can go inside a connection.
        assert!(all.move_to(b, Place::Into(Some(inner))));
        for (item, target) in [(inner, inner), (inner, b), (b, host), (b, 12345), (12345, a)] {
            assert!(!all.move_to(item, Place::Into(Some(target))), "{item} into {target}");
        }
        assert_eq!(all.item(inner).unwrap().folder, None);
    }

    #[test]
    fn listing_searching_ordering_and_deleting() {
        let mut all = Connections::default();
        let settings = Settings::default;
        let home = all.add(None, "Home", folder(), settings());
        let nas = all.add(Some(home), "nas", connection("10.0.0.2"), settings());
        let lab = all.add(Some(home), "Lab", folder(), settings());
        let k3s = all.add(Some(lab), "k3s-1", connection("10.0.0.3"), settings());
        let web = all.add(None, "web", connection("example.com"), settings());
        let ids = |all: &Connections, search: &str| all.rows(search).iter().map(|row| row.0).collect::<Vec<_>>();
        assert_eq!(all.rows(""), [(home, 0), (nas, 1), (lab, 1), (k3s, 2), (web, 0)]);

        // Search looks at names and addresses, inside closed folders, and keeps the folders around a match.
        all.toggle_folder(home);
        assert_eq!(ids(&all, ""), [home, web]);
        assert_eq!(ids(&all, "K3S"), [home, lab, k3s]);
        assert_eq!(ids(&all, "10.0.0.2"), [home, nas]);
        assert_eq!(ids(&all, "lab"), [home, lab, k3s]);
        assert!(ids(&all, "nothing").is_empty());
        all.toggle_folder(home);

        assert!(all.move_to(web, Place::Before(nas)));
        assert_eq!(ids(&all, ""), [home, web, nas, lab, k3s]);
        assert!(all.move_to(web, Place::After(lab)));
        assert_eq!(ids(&all, ""), [home, nas, lab, k3s, web]);
        assert!(!all.move_to(web, Place::After(web)));
        assert!(!all.move_to(home, Place::Before(k3s)));

        all.item_mut(k3s).unwrap().settings.sign_in = Some(SignIn::Key(7));
        assert_eq!(all.key_users(7).map(|item| item.id).collect::<Vec<_>>(), [k3s]);
        assert_eq!(all.connections_in(home).iter().map(|item| item.id).collect::<Vec<_>>(), [nas, k3s, web]);
        all.remove(lab);
        assert_eq!(ids(&all, ""), [home, nas, web]);
        assert_eq!(all.key_users(7).count(), 0);
    }
}
