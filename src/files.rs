//! A server's files, laid out like File Explorer. Files are dragged in and out to copy them.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, DragMoveEvent, ElementId, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, KeyDownEvent, Modifiers, MouseButton, NavigationDirection, PathPromptOptions,
    PlatformInput, Role, ScrollStrategy, SharedString, UniformListScrollHandle, Window, div, img, prelude::*, px, rgb,
    uniform_list,
};
use gpui_component::WindowExt;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{ContextMenuExt, PopupMenu};
use gpui_component::progress::Progress as ProgressBar;
use gpui_component::resizable::{h_resizable, resizable_panel};
use gpui_component::scroll::ScrollableElement;
use gpui_component::tooltip::Tooltip;
use russh_sftp::client::SftpSession;
use tokio::sync::Notify;

use crate::app::{DANGER, DIM, EDGE, FRAME, HOVER, LINE, LIVE, SELECTED, TEXT, confirm, icon, text_field};
use crate::dragout;
use crate::explorer::{self, show_size, show_time};
use crate::sftp::{self, Entry, LOST, Link, Outcome, Plan, Progress, Remote, Stamp, some_of};
use crate::sidebar::{DragLabel, item, slot};
use crate::terminal::TerminalView;

const ROW: f32 = 26.;
/// In a window narrower than this, the tree would leave no room for the files' names.
const ROOM_FOR_TREE: f32 = 900.;
/// How far back to look when working out the speed.
const RECENT: Duration = Duration::from_secs(3);
const OPENING: &str = "Opening…";
/// Has its own place to show how it's going.
const COPYING: &str = "";
const SAVING: &str = "Saving…";
/// How often to look whether an edited file has been saved.
const LOOK: Duration = Duration::from_millis(500);
/// Most files open sooner than this, and showing how it's going would only flicker.
const MOMENT: Duration = Duration::from_millis(500);

pub struct FilesView {
    /// Signs in, and says what's happening while there's no connection.
    terminal: Entity<TerminalView>,
    link: Arc<Link>,
    sftp: Option<Arc<SftpSession>>,
    runtime: tokio::runtime::Handle,

    /// Missing until the first one has opened.
    folder: Option<Remote>,
    entries: Vec<Entry>,
    /// Whether names starting with a dot are shown, and how many in this folder aren't.
    show_hidden: bool,
    hidden: usize,
    sort: (Column, bool),
    back: Vec<Remote>,
    forward: Vec<Remote>,
    /// Counts the folders asked for, so that a slow answer can't replace a later one.
    asked: usize,

    /// The folders open in the tree, and the ones inside each.
    branches: HashMap<Remote, Vec<Remote>>,
    tree_focus: FocusHandle,
    tree_scroll: UniformListScrollHandle,

    selected: HashSet<Remote>,
    /// The last one clicked or moved to, and where a Shift selection starts.
    cursor: Option<Remote>,
    anchor: Option<Remote>,
    /// The row the mouse went down on, and whether it was selected already.
    pressed: Option<(usize, bool)>,

    /// What the server is being waited on for.
    doing: Vec<&'static str>,
    problem: Option<SharedString>,
    /// What the last copy or save did.
    note: Option<SharedString>,
    /// One at a time, except that files being opened don't wait for the rest.
    copying: Vec<Copying>,
    waiting: VecDeque<Plan>,
    failed: Vec<Plan>,
    why: String,
    /// How many drags out of the window are still going.
    dragging: usize,

    /// On their way to the text editor.
    opening: Vec<Remote>,
    /// Never gets shorter, so a place in it stays right.
    edits: Vec<Edit>,
    copies: Copies,

    address: Entity<InputState>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
}

struct Copying {
    progress: Arc<Progress>,
    stop: Arc<Notify>,
    cancelled: bool,
    upload: bool,
    /// Fetching a file to edit.
    opening: bool,
    started: Instant,
    files: usize,
    /// How much was done at moments in the last few seconds.
    recent: VecDeque<(Instant, u64)>,
}

/// A file open in the text editor, which goes back to the server whenever it's saved.
struct Edit {
    remote: Remote,
    local: PathBuf,
    /// How it last looked on the server, to notice when someone else changes it.
    seen: Stamp,
    /// How the copy on this PC looked when it was last the same as the server's.
    sent: Look,
    /// How it looked last time, to wait for the editor to finish writing.
    found: Look,
    /// Not to be tried again until it changes.
    tried: Option<Look>,
    saving: bool,
    snag: Option<Snag>,
}

/// When a file on this PC changed, and its size.
type Look = (SystemTime, u64);

/// Why an edited file isn't on the server.
enum Snag {
    Failed(String),
    /// Someone else changed it there.
    Changed,
}

impl Edit {
    fn name(&self) -> String {
        sftp::file_name(&self.remote)
    }

    fn unsaved(&self) -> bool {
        look(&self.local).is_some_and(|now| now != self.sent)
    }

    /// Whether the editor has just finished saving it.
    fn due(&mut self) -> bool {
        // Some editors save by putting a new file in its place, so it can be missing for a moment.
        let Some(now) = look(&self.local) else { return false };
        let settled = std::mem::replace(&mut self.found, now) == now;
        let new = now != self.sent && Some(now) != self.tried;
        settled && new && !self.saving && std::fs::File::open(&self.local).is_ok()
    }
}

fn look(path: &Path) -> Option<Look> {
    let about = std::fs::metadata(path).ok()?;
    Some((about.modified().ok()?, about.len()))
}

/// The folder for files being edited, which goes when the tab closes, and how many it has had.
// shortcut: stays behind if the app crashes. Clear old ones at startup if that ever adds up.
struct Copies(PathBuf, usize);

impl Drop for Copies {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Name,
    Size,
    Changed,
    Rights,
}

/// How a folder was reached, for the Back and Forward buttons.
enum Way {
    New,
    Back,
    Forward,
    Refresh,
}

/// The selected files, with what to call them.
struct DraggedFiles(SharedString);

/// Asks for files starting with a dot to be shown or not, in every tab.
pub struct ShowHidden(pub bool);

impl EventEmitter<ShowHidden> for FilesView {}

impl FilesView {
    pub fn new(
        terminal: Entity<TerminalView>,
        link: Arc<Link>,
        runtime: tokio::runtime::Handle,
        show_hidden: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_in(&terminal, window, |this, _, window, cx| this.check_link(window, cx)).detach();
        let address = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe_in(&address, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => this.go_to_address(window, cx),
            InputEvent::Blur => this.show_address(window, cx),
            _ => {}
        })
        .detach();
        let copies = std::env::temp_dir().join(format!("SheSSH\\{}-{}", std::process::id(), cx.entity_id()));
        Self {
            terminal,
            link,
            sftp: None,
            runtime,
            folder: None,
            entries: Vec::new(),
            show_hidden,
            hidden: 0,
            sort: (Column::Name, false),
            back: Vec::new(),
            forward: Vec::new(),
            asked: 0,
            branches: HashMap::new(),
            tree_focus: cx.focus_handle(),
            tree_scroll: UniformListScrollHandle::new(),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            pressed: None,
            doing: Vec::new(),
            problem: None,
            note: None,
            copying: Vec::new(),
            waiting: VecDeque::new(),
            failed: Vec::new(),
            why: String::new(),
            dragging: 0,
            opening: Vec::new(),
            edits: Vec::new(),
            copies: Copies(copies, 0),
            address,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
        }
    }

    /// Closing now would cut something off.
    pub fn is_copying(&self) -> bool {
        self.copying.iter().any(|copying| !copying.opening) || self.dragging > 0
    }

    /// Edited files with changes that aren't on the server.
    pub fn unsaved(&self) -> Vec<String> {
        self.edits.iter().filter(|edit| edit.unsaved()).map(Edit::name).collect()
    }

    /// An edited file couldn't be saved.
    pub fn has_snag(&self) -> bool {
        self.edits.iter().any(|edit| edit.snag.is_some())
    }

    /// Follows the connection as it comes and goes.
    fn check_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.link.lock().unwrap().clone();
        if same(&now, &self.sftp) {
            return;
        }
        let focused = self.focus_handle(cx).contains_focused(window, cx)
            || self.address_focused(window, cx)
            || self.tree_focus.is_focused(window);
        self.sftp = now;
        self.asked += 1;
        self.doing.clear();
        // Whatever was going on went with the old connection.
        for copying in &self.copying {
            copying.stop.notify_one();
        }
        if self.sftp.is_some() {
            for edit in &mut self.edits {
                (edit.tried, edit.snag) = (None, None);
            }
        }
        if !self.waiting.is_empty() {
            self.failed.extend(self.waiting.drain(..));
            self.why = LOST.into();
        }
        if focused {
            self.focus_handle(cx).focus(window, cx);
        }
        self.refresh(window, cx);
        cx.notify();
    }

    /// Runs `work` away from the window's thread, showing `doing` meanwhile, then hands `done` the result.
    fn ask<T: Send + 'static>(
        &mut self,
        doing: &'static str,
        work: impl Future<Output = T> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        // Trying something else makes an old complaint stale.
        if !matches!(doing, OPENING | COPYING | SAVING) {
            self.problem = None;
        }
        self.doing.push(doing);
        cx.notify();
        let work = self.runtime.spawn(work);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = work.await else { return };
            // Fails only if the tab has closed.
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(at) = this.doing.iter().position(|other| *other == doing) {
                    this.doing.remove(at);
                }
                done(this, result, window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    // ---- Going places

    fn go(&mut self, to: Remote, way: Way, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        self.asked += 1;
        let (asked, shown) = (self.asked, to.to_string_lossy().into_owned());
        self.ask(OPENING, sftp::open_folder(sftp, to), window, cx, move |this, result, window, cx| {
            if asked != this.asked {
                return;
            }
            match result {
                Ok((folder, entries)) => this.show(folder, entries, way, window, cx),
                // It opens by itself once the connection is back.
                Err(why) if why == LOST => {}
                Err(why) => this.problem = Some(format!("Can't open {shown}. {why}").into()),
            }
        });
    }

    fn show(&mut self, folder: Remote, entries: Vec<Entry>, way: Way, window: &mut Window, cx: &mut Context<Self>) {
        let moved = self.folder.as_ref() != Some(&folder);
        let old = self.folder.replace(folder.clone()).filter(|old| *old != folder);
        match way {
            Way::New if old.is_some() => {
                self.back.extend(old.clone());
                self.forward.clear();
            }
            Way::Back => {
                self.back.pop();
                self.forward.extend(old.clone());
            }
            Way::Forward => {
                self.forward.pop();
                self.back.extend(old.clone());
            }
            _ => {}
        }
        if moved || self.branches.contains_key(&folder) {
            self.branches.insert(folder.clone(), sftp::folders(&folder, &entries));
        }
        if moved {
            let closed: Vec<_> = sftp::up_from(&folder).filter(|above| !self.branches.contains_key(above)).collect();
            self.open_branches(closed, true, window, cx);
        }
        let all = entries.len();
        self.entries = entries;
        if !self.show_hidden {
            self.entries.retain(|entry| !entry.name.starts_with(b"."));
        }
        self.hidden = all - self.entries.len();
        self.sort_entries();
        if let Some(old) = old {
            self.selected.clear();
            (self.cursor, self.anchor, self.problem, self.note) = (None, None, None, None);
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            // Coming out of a folder, it's the one selected.
            if sftp::parent(&old) == folder {
                let name = Remote::from(old.rsplit(|&byte| byte == b'/').next().unwrap_or_default());
                self.select_name(name);
            }
        }
        // Some may have gone, or be hidden.
        let there: HashSet<&Remote> = self.entries.iter().map(|entry| &entry.name).collect();
        self.selected.retain(|name| there.contains(name));
        if !self.address_focused(window, cx) {
            self.show_address(window, cx);
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.folder.clone().unwrap_or(".".into());
        self.go(folder, Way::Refresh, window, cx);
        // The one shown gets its own from that.
        let open = self.tree_rows().into_iter().map(|(path, _)| path);
        let open = open.filter(|path| self.branches.contains_key(path) && self.folder.as_ref() != Some(path)).collect();
        self.open_branches(open, false, window, cx);
    }

    pub fn set_show_hidden(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.show_hidden = show;
        self.refresh(window, cx);
        cx.notify();
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(folder) = self.back.last().cloned() {
            self.go(folder, Way::Back, window, cx);
        }
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(folder) = self.forward.last().cloned() {
            self.go(folder, Way::Forward, window, cx);
        }
    }

    fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(folder) = &self.folder {
            self.go(sftp::parent(folder), Way::New, window, cx);
        }
    }

    fn address_focused(&self, window: &Window, cx: &App) -> bool {
        self.address.focus_handle(cx).is_focused(window)
    }

    fn shown_folder(&self) -> String {
        self.folder.as_ref().map(|folder| folder.to_string_lossy().into_owned()).unwrap_or_default()
    }

    fn show_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.shown_folder();
        self.address.update(cx, |address, cx| address.set_value(folder, window, cx));
    }

    fn go_to_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.address.read(cx).value().trim().to_owned();
        self.focus.focus(window, cx);
        let to = match (&self.folder, typed.strip_prefix('~')) {
            // A name that isn't valid text can't be typed back in.
            _ if typed.is_empty() || typed == self.shown_folder() => return self.refresh(window, cx),
            // The server takes these from the folder signed in to.
            (_, Some("" | "/")) => ".".into(),
            (_, Some(rest)) if rest.starts_with('/') => rest.trim_start_matches('/').into(),
            (Some(folder), _) if !typed.starts_with('/') => folder.join(Remote::from(typed.as_str())),
            _ => typed.as_str().into(),
        };
        self.go(to, Way::New, window, cx);
    }

    // ---- The tree

    /// The folders showing in the tree, and how deep each one is.
    fn tree_rows(&self) -> Vec<(Remote, usize)> {
        let here: Vec<Remote> = self.folder.iter().flat_map(sftp::up_from).collect();
        let (mut rows, mut waiting) = (Vec::new(), vec![(Remote::from("/"), 0)]);
        while let Some((path, depth)) = waiting.pop() {
            if let Some(inside) = self.branches.get(&path) {
                // The way to the folder shown is there even if it's hidden, or the server won't list it.
                let way = here.iter().find(|step| **step != path && sftp::parent(step) == path);
                let unlisted = way.filter(|way| !inside.contains(way));
                let shown = inside
                    .iter()
                    .filter(|path| self.show_hidden || Some(*path) == way || !sftp::file_name(path).starts_with('.'));
                // The last one in is the first one out.
                waiting.extend(shown.chain(unlisted).rev().map(|path| (path.clone(), depth + 1)));
            }
            rows.push((path, depth));
        }
        rows
    }

    fn place_in_tree(&self, rows: &[(Remote, usize)]) -> Option<usize> {
        rows.iter().position(|(path, _)| Some(path) == self.folder.as_ref())
    }

    /// Opens folders in the tree, or looks again in ones that are open. `reveal` scrolls to the folder shown.
    fn open_branches(&mut self, folders: Vec<Remote>, reveal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        for folder in &folders {
            self.branches.entry(folder.clone()).or_default();
        }
        self.ask(OPENING, sftp::look_in(sftp, folders), window, cx, move |this, found, _, _| {
            for (folder, inside) in found {
                // It may have been closed again meanwhile.
                if let Some(branch) = this.branches.get_mut(&folder) {
                    *branch = inside;
                }
            }
            if let Some(at) = this.place_in_tree(&this.tree_rows()).filter(|_| reveal) {
                this.tree_scroll.scroll_to_item(at, ScrollStrategy::Nearest);
            }
        });
    }

    fn toggle_branch(&mut self, folder: &Remote, window: &mut Window, cx: &mut Context<Self>) {
        if self.branches.remove(folder).is_none() {
            self.open_branches(vec![folder.clone()], false, window, cx);
        }
        cx.notify();
    }

    fn on_tree_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.tree_rows();
        let (Some(at), false) = (self.place_in_tree(&rows), event.keystroke.modifiers.modified()) else { return };
        let (folder, open) = (&rows[at].0, self.branches.contains_key(&rows[at].0));
        let to = match event.keystroke.key.as_str() {
            "down" => rows.get(at + 1),
            "up" => at.checked_sub(1).and_then(|at| rows.get(at)),
            "right" if !open => return self.toggle_branch(folder, window, cx),
            "left" if open => return self.toggle_branch(folder, window, cx),
            "left" | "backspace" => return self.go_up(window, cx),
            "f5" => return self.refresh(window, cx),
            _ => return,
        };
        if let Some((folder, _)) = to {
            self.go(folder.clone(), Way::New, window, cx);
        }
        cx.stop_propagation();
    }

    // ---- Selecting

    fn sort_entries(&mut self) {
        let (column, backwards) = self.sort;
        self.entries.sort_by_cached_key(|entry| entry.name.to_string_lossy().to_lowercase());
        // Already in order of name, which decides between equal ones.
        self.entries.sort_by(|a, b| {
            let order = match column {
                Column::Name => std::cmp::Ordering::Equal,
                Column::Size => a.size.cmp(&b.size),
                Column::Changed => a.changed.cmp(&b.changed),
                Column::Rights => a.rights.cmp(&b.rights),
            };
            b.folder.cmp(&a.folder).then(if backwards { order.reverse() } else { order })
        });
        if column == Column::Name && backwards {
            let folders = self.entries.partition_point(|entry| entry.folder);
            self.entries[..folders].reverse();
            self.entries[folders..].reverse();
        }
    }

    fn position(&self, name: &Option<Remote>) -> Option<usize> {
        self.entries.iter().position(|entry| Some(&entry.name) == name.as_ref())
    }

    fn select(&mut self, at: usize, modifiers: Modifiers) {
        let Some(name) = self.entries.get(at).map(|entry| entry.name.clone()) else { return };
        if modifiers.shift {
            let from = self.position(&self.anchor).unwrap_or(at);
            if !modifiers.control {
                self.selected.clear();
            }
            let range = &self.entries[from.min(at)..=from.max(at)];
            self.selected.extend(range.iter().map(|entry| entry.name.clone()));
        } else {
            if !modifiers.control {
                self.selected.clear();
            }
            if !self.selected.remove(&name) {
                self.selected.insert(name.clone());
            }
            self.anchor = Some(name.clone());
        }
        self.cursor = Some(name);
    }

    fn select_name(&mut self, name: Remote) {
        self.selected = [name.clone()].into();
        (self.cursor, self.anchor) = (Some(name.clone()), Some(name));
        if let Some(at) = self.position(&self.cursor) {
            self.scroll.scroll_to_item(at, ScrollStrategy::Nearest);
        }
    }

    fn chosen(&self) -> Vec<Entry> {
        self.entries.iter().filter(|entry| self.selected.contains(&entry.name)).cloned().collect()
    }

    fn open(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        match &self.folder {
            Some(folder) if entry.folder => self.go(folder.join(&entry.name), Way::New, window, cx),
            _ => self.edit(entry, window, cx),
        }
    }

    fn click(&mut self, at: usize, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.click_count() == 2 {
            if let Some(entry) = self.entries.get(at).cloned() {
                self.open(entry, window, cx);
            }
        } else if let Some((_, true)) = self.pressed.take() {
            self.select(at, event.modifiers());
        }
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let Modifiers { control, alt, shift, .. } = modifiers;
        let last = self.entries.len().saturating_sub(1);
        let at = self.position(&self.cursor);
        let page = 15;
        let to = match key {
            _ if control || alt => None,
            "down" => Some(at.map_or(0, |at| at + 1)),
            "up" => Some(at.map_or(0, |at| at.saturating_sub(1))),
            "pagedown" => Some(at.map_or(0, |at| at + page)),
            "pageup" => Some(at.map_or(0, |at| at.saturating_sub(page))),
            "home" => Some(0),
            "end" => Some(last),
            _ => None,
        };
        let chosen = || self.chosen();
        match key {
            _ if let Some(to) = to => {
                self.select(to.min(last), Modifiers { shift, ..Default::default() });
                self.scroll.scroll_to_item(to.min(last), ScrollStrategy::Nearest);
            }
            "a" if control => self.selected = self.entries.iter().map(|entry| entry.name.clone()).collect(),
            "left" if alt => self.go_back(window, cx),
            "right" if alt => self.go_forward(window, cx),
            "up" if alt => self.go_up(window, cx),
            "backspace" => self.go_up(window, cx),
            "f5" => self.refresh(window, cx),
            "f2" => self.rename(window, cx),
            "delete" => self.delete(window, cx),
            "escape" if cx.stop_active_drag(window) => {}
            "enter" => match <[Entry; 1]>::try_from(chosen()) {
                Ok([entry]) => self.open(entry, window, cx),
                Err(entries) => self.download(entries, window, cx),
            },
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    // ---- Changing

    fn ask_name(
        &self,
        title: &'static str,
        value: String,
        action: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, &str, &mut Window, &mut Context<Self>) + 'static,
    ) {
        // Leaves the extension alone when typing over the name.
        let stem = value.rfind('.').filter(|&dot| dot > 0).unwrap_or(value.len());
        let name = cx.new(|cx| InputState::new(window, cx).default_value(value));
        name.update(cx, |name, cx| name.set_selected_range(0..stem, cx));
        let (this, then, opening) = (cx.entity(), Rc::new(then), Cell::new(true));
        window.open_dialog(cx, move |dialog, window, cx| {
            if opening.replace(false) {
                name.focus_handle(cx).focus(window, cx);
            }
            let (this, then, typed) = (this.clone(), then.clone(), name.clone());
            dialog
                .title(title)
                .w(px(400.))
                .child(text_field(Input::new(&name).aria_label(title), &name, window, cx))
                .footer(buttons().child(
                    div().flex_1().child(DialogAction::new().child(Button::new("ok").primary().label(action).w_full())),
                ))
                .on_ok(move |_, window, cx| {
                    let typed = typed.read(cx).value();
                    let usable = !matches!(&*typed, "" | "." | "..") && !typed.contains('/');
                    if usable {
                        this.update(cx, |this, cx| then(this, &typed, window, cx));
                    }
                    usable
                })
        });
    }

    fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ask_name("New folder", String::new(), "Create", window, cx, |this, name, window, cx| {
            let (Some(sftp), Some(folder)) = (this.sftp.clone(), &this.folder) else { return };
            let name = Remote::from(name);
            let work = sftp::make_folder(sftp, folder.join(&name));
            this.ask("Creating the folder…", work, window, cx, |this, result, window, cx| {
                this.changed(name, result, window, cx);
            });
        });
    }

    fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok([entry]) = <[Entry; 1]>::try_from(self.chosen()) else { return };
        let (Some(folder), shown) = (self.folder.clone(), entry.name.to_string_lossy().into_owned()) else { return };
        let old = shown.clone();
        self.ask_name("Rename", shown, "Rename", window, cx, move |this, name, window, cx| {
            let Some(sftp) = this.sftp.clone().filter(|_| name != old) else { return };
            let name = Remote::from(name);
            let work = sftp::rename(sftp, folder.join(&entry.name), folder.join(&name));
            this.ask("Renaming…", work, window, cx, |this, result, window, cx| {
                this.changed(name, result, window, cx);
            });
        });
    }

    /// Shows what a new or renamed thing did to the folder, with it selected.
    fn changed(&mut self, name: Remote, result: sftp::Result<()>, window: &mut Window, cx: &mut Context<Self>) {
        match result {
            Ok(()) => self.select_name(name),
            Err(why) => self.problem = Some(why.into()),
        }
        self.refresh(window, cx);
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (chosen, Some(folder)) = (self.chosen(), self.folder.clone()) else { return };
        let title = match &chosen[..] {
            [] => return,
            [one] => format!("Delete {}?", one.name.to_string_lossy()),
            more => format!("Delete {} items?", more.len()),
        };
        let description = if chosen.iter().any(|entry| entry.folder && !entry.link) {
            "Folders go with everything in them. This can't be undone."
        } else {
            "This can't be undone."
        };
        let this = cx.entity();
        let action = confirm(title, description, "Delete", window, cx, move |window, cx| {
            this.update(cx, |this, cx| {
                let Some(sftp) = this.sftp.clone() else { return };
                let work = sftp::delete(sftp, folder.clone(), chosen.clone());
                this.ask("Deleting…", work, window, cx, |this, result, window, cx| {
                    this.problem = result.err().map(|why| format!("Not everything was deleted. {why}").into());
                    this.refresh(window, cx);
                });
            });
        });
        action.focus(window, cx);
    }

    /// Moves the selected files to another folder on the server.
    fn move_to(&mut self, into: Remote, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(sftp), Some(from)) = (self.sftp.clone(), self.folder.clone()) else { return };
        let names: Vec<_> = self.chosen().into_iter().map(|entry| entry.name).collect();
        let inside_itself = sftp::up_from(&into).any(|above| names.iter().any(|name| from.join(name) == above));
        if names.is_empty() || into == from || inside_itself {
            return;
        }
        let done = format!("Moved {} to {}", count(names.len(), "item"), folder_name(&into));
        self.ask("Moving…", sftp::move_to(sftp, from, names, into), window, cx, move |this, result, window, cx| {
            match result {
                Ok(()) => this.note = Some(done.into()),
                Err(why) => this.problem = Some(format!("Not everything was moved. {why}").into()),
            }
            this.refresh(window, cx);
        });
    }

    /// The selected files were dragged to a row.
    fn drop_on_row(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.entries.get(at).filter(|entry| entry.folder).map(|entry| &entry.name);
        match (self.pressed.take(), &self.folder, folder) {
            // Not getting past the row it started on makes it a click by an unsteady hand.
            (Some((from, selected)), ..) if from == at => {
                if selected {
                    self.select(at, window.modifiers());
                }
            }
            (_, Some(here), Some(folder)) => self.move_to(here.join(folder), window, cx),
            _ => {}
        }
        cx.notify();
    }

    // ---- Editing

    /// Opens a file in the text editor.
    fn edit(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(sftp), Some(folder)) = (self.sftp.clone(), self.folder.clone()) else { return };
        let remote = folder.join(&entry.name);
        if self.opening.contains(&remote) {
            return;
        }
        self.problem = None;
        if !entry.regular {
            let why = if entry.link { "What it links to isn't there." } else { "It isn't an ordinary file." };
            self.problem = Some(format!("Can't open {}. {why}", entry.name.to_string_lossy()).into());
            return;
        }
        let open = self.edits.iter().rfind(|edit| edit.remote == remote && look(&edit.local).is_some());
        let open = open.map(|edit| (edit.local.clone(), edit.seen, edit.unsaved()));
        if let Some((local, _, true)) = open {
            return self.show_in_editor(&local);
        }
        self.opening.push(remote.clone());
        // A new folder each time, so the file keeps its name and an older copy is left alone.
        self.copies.1 += 1;
        let into = self.copies.0.join(self.copies.1.to_string());
        let work = sftp::plan_edit(sftp.clone(), folder, entry, into);
        self.ask(OPENING, work, window, cx, move |this, planned, window, cx| {
            let (plan, seen) = match (planned, open) {
                (Ok((_, seen)), Some((local, old, _))) if seen == old => {
                    this.opening.retain(|other| *other != remote);
                    return this.show_in_editor(&local);
                }
                (Ok(planned), _) => planned,
                (Err(why), _) => {
                    this.opening.retain(|other| *other != remote);
                    this.problem = Some(format!("Can't open {}. {why}", sftp::file_name(&remote)).into());
                    return;
                }
            };
            let Some(local) = plan.offered().find(|one| one.file.is_some()).map(|one| one.path.to_owned()) else {
                return;
            };
            this.start(sftp, plan, true, window, cx, move |this, copying, outcome, window, cx| {
                this.opening.retain(|other| *other != remote);
                if copying.cancelled {
                    return;
                }
                let Some(sent) = look(&local).filter(|_| outcome.left.is_empty()) else {
                    let why = outcome.problem.unwrap_or(format!("{}: {LOST}", sftp::file_name(&remote)));
                    this.problem = Some(format!("Can't open {why}").into());
                    return;
                };
                this.show_in_editor(&local);
                let edit = Edit { remote, local, seen, sent, found: sent, tried: None, saving: false, snag: None };
                this.edits.push(edit);
                if this.edits.len() == 1 {
                    this.watch(window, cx);
                }
            });
        });
    }

    fn show_in_editor(&mut self, local: &Path) {
        if let Err(why) = explorer::edit(local) {
            self.problem = Some(format!("Can't open the text editor. {why}").into());
        }
    }

    /// Sends edited files back as they're saved, for as long as the tab is open.
    fn watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let look = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                for at in 0..this.edits.len() {
                    if !this.edits[at].due() {
                        continue;
                    }
                    if this.sftp.is_some() {
                        this.save(at, false, window, cx);
                    } else {
                        // It goes once the connection is back.
                        this.edits[at].tried = Some(this.edits[at].found);
                        window.request_attention();
                        cx.notify();
                    }
                }
            };
            while this.update_in(cx, look).is_ok() {
                cx.background_executor().timer(LOOK).await;
            }
        })
        .detach();
    }

    /// `replace` also saves over changes someone else made.
    fn save(&mut self, at: usize, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(sftp), Some(edit)) = (self.sftp.clone(), self.edits.get_mut(at)) else { return };
        if std::mem::replace(&mut edit.saving, true) {
            return;
        }
        // Saved again while this is on its way, it won't look like this any more and goes again.
        let sent = edit.found;
        let seen = (!replace).then_some(edit.seen);
        let work = sftp::save(sftp.clone(), edit.local.clone(), edit.remote.clone(), seen);
        self.ask(SAVING, work, window, cx, move |this, result, window, _| {
            let edit = &mut this.edits[at];
            edit.saving = false;
            if let Ok(Some(seen)) = result {
                (edit.seen, edit.sent, edit.snag) = (seen, sent, None);
                this.note = Some(format!("Saved {}", edit.name()).into());
                let folder = this.folder.as_ref();
                let shown = this
                    .entries
                    .iter_mut()
                    .find(|entry| folder.is_some_and(|folder| folder.join(&entry.name) == edit.remote));
                if let Some(entry) = shown {
                    (entry.size, entry.changed) = seen;
                }
            } else if same(&this.sftp, &Some(sftp)) {
                edit.tried = Some(sent);
                edit.snag = Some(result.map_or_else(Snag::Failed, |_| Snag::Changed));
                this.note = None;
                window.request_attention();
                // The tab shows it too.
                window.refresh();
            }
        });
    }

    // ---- Copying

    fn pick(
        &mut self,
        directories: bool,
        multiple: bool,
        prompt: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Vec<PathBuf>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let options = PathPromptOptions { files: !directories, directories, multiple, prompt: Some(prompt.into()) };
        let chosen = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let _ = this.update_in(cx, |this, window, cx| then(this, paths, window, cx));
        })
        .detach();
    }

    fn pick_upload(&mut self, folders: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(into) = self.folder.clone() else { return };
        self.pick(folders, true, "Upload", window, cx, move |this, paths, window, cx| {
            this.upload(paths, into, window, cx);
        });
    }

    fn upload(&mut self, paths: Vec<PathBuf>, into: Remote, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return self.lost(cx) };
        self.ask("Getting ready…", sftp::plan_upload(sftp, paths, into), window, cx, Self::planned);
    }

    fn download(&mut self, entries: Vec<Entry>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(from) = self.folder.clone().filter(|_| !entries.is_empty()) else { return };
        self.pick(true, false, "Download here", window, cx, move |this, paths, window, cx| {
            let Some(into) = paths.into_iter().next() else { return };
            let Some(sftp) = this.sftp.clone() else { return this.lost(cx) };
            this.ask("Getting ready…", sftp::plan_download(sftp, from, entries, into), window, cx, Self::planned);
        });
    }

    fn lost(&mut self, cx: &mut Context<Self>) {
        self.problem = Some(LOST.into());
        cx.notify();
    }

    fn planned(&mut self, plan: sftp::Result<Plan>, window: &mut Window, cx: &mut Context<Self>) {
        let plan = match plan {
            Ok(plan) => plan,
            Err(why) => return self.problem = Some(why.into()),
        };
        self.problem = plan.missing().map(SharedString::from);
        if plan.clashes().is_empty() {
            self.copy(plan, window, cx);
        } else {
            self.ask_about_replacing(plan, window, cx);
        }
    }

    fn ask_about_replacing(&mut self, plan: Plan, window: &mut Window, cx: &mut Context<Self>) {
        let names = plan.clashes();
        let place = if plan.is_upload() { "on the server" } else { "on this PC" };
        let title = format!("Replace {} {place}?", count(names.len(), "file"));
        let (names, others) = (some_of(&names), plan.files() > names.len());
        let (this, plan) = (cx.entity(), Rc::new(Cell::new(Some(plan))));
        window.open_dialog(cx, move |dialog, _, _| {
            let answer = |id: &'static str, label: &'static str, replace: bool| {
                let (this, plan) = (this.clone(), plan.clone());
                Button::new(id).label(label).on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    let Some(mut plan) = plan.take() else { return };
                    if !replace {
                        plan.keep_existing();
                    }
                    this.update(cx, |this, cx| this.copy(plan, window, cx));
                })
            };
            let footer = buttons()
                .when(others, |footer| footer.child(button_slot(answer("skip", "Skip", false).outline())))
                .child(button_slot(answer("replace", "Replace", true).primary()));
            // Pressing Enter shouldn't be enough to replace something.
            dialog.title(title.clone()).w(px(420.)).child(names.clone()).footer(footer).on_ok(|_, _, _| false)
        });
    }

    fn copy(&mut self, plan: Plan, window: &mut Window, cx: &mut Context<Self>) {
        if !plan.is_empty() {
            self.waiting.push_back(plan);
            self.copy_next(window, cx);
        }
        cx.notify();
    }

    fn copy_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let busy = self.copying.iter().any(|copying| !copying.opening);
        let Some(sftp) = self.sftp.clone().filter(|_| !busy) else { return };
        let Some(plan) = self.waiting.pop_front() else { return };
        self.note = None;
        let used = Some(sftp.clone());
        self.start(sftp, plan, false, window, cx, move |this, copying, outcome, window, cx| {
            let left = outcome.left.files();
            if !copying.cancelled && !outcome.left.is_empty() {
                let why = outcome.problem.unwrap_or_default();
                let lost = why.ends_with(LOST) || !same(&this.sftp, &used);
                this.why = if lost { LOST.into() } else { why };
                this.failed.push(outcome.left);
            }
            let verb = if copying.upload { "Uploaded" } else { "Downloaded" };
            this.note = match copying.files - left {
                _ if copying.cancelled => Some("Cancelled".into()),
                0 => None,
                done => Some(format!("{verb} {}", count(done, "file")).into()),
            };
            if copying.upload {
                this.refresh(window, cx);
            }
            this.copy_next(window, cx);
        });
    }

    fn start(
        &mut self,
        sftp: Arc<SftpSession>,
        plan: Plan,
        opening: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Copying, Outcome, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let (progress, stop) = (Arc::<Progress>::default(), Arc::<Notify>::default());
        self.copying.push(Copying {
            progress: progress.clone(),
            stop: stop.clone(),
            cancelled: false,
            upload: plan.is_upload(),
            opening,
            started: Instant::now(),
            files: plan.files(),
            recent: VecDeque::new(),
        });
        let (doing, this_one) = (if opening { OPENING } else { COPYING }, stop.clone());
        self.ask(doing, sftp::run(sftp, plan, progress, stop.clone()), window, cx, move |this, outcome, window, cx| {
            if let Some(at) = this.copying.iter().position(|copying| Arc::ptr_eq(&copying.stop, &this_one)) {
                let copying = this.copying.remove(at);
                done(this, copying, outcome, window, cx);
            }
        });
        cx.spawn(async move |this, cx| {
            let measure = |this: &mut Self, cx: &mut Context<Self>| {
                let copying = this.copying.iter_mut().find(|copying| Arc::ptr_eq(&copying.stop, &stop))?;
                let now = Instant::now();
                copying.recent.push_back((now, copying.progress.done.load(Ordering::Relaxed)));
                while copying.recent.front().is_some_and(|(then, _)| now - *then > RECENT) {
                    copying.recent.pop_front();
                }
                cx.notify();
                Some(())
            };
            while let Ok(Some(())) = this.update(cx, measure) {
                cx.background_executor().timer(Duration::from_millis(200)).await;
            }
        })
        .detach();
    }

    fn cancel(&mut self, stop: &Arc<Notify>, cx: &mut Context<Self>) {
        let Some(copying) = self.copying.iter_mut().find(|copying| Arc::ptr_eq(&copying.stop, stop)) else { return };
        copying.cancelled = true;
        copying.stop.notify_one();
        if !copying.opening {
            self.waiting.clear();
        }
        cx.notify();
    }

    fn try_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.waiting.extend(self.failed.drain(..));
        self.copy_next(window, cx);
        cx.notify();
    }

    /// Hands the selected files over to Windows once they're dragged off the window.
    fn drag_out(&mut self, _: &DragMoveEvent<DraggedFiles>, window: &mut Window, cx: &mut Context<Self>) {
        // A test would drop them on whatever is under the real mouse.
        if cfg!(test) || dragout::over_app() {
            return;
        }
        cx.stop_active_drag(window);
        let entries = self.chosen();
        if let (Some(sftp), Some(folder), false) = (self.sftp.clone(), self.folder.clone(), entries.is_empty()) {
            let source = dragout::Source { sftp, runtime: self.runtime.clone(), folder, entries };
            let finished = dragout::start(source);
            self.dragging += 1;
            cx.spawn(async move |this, cx| {
                let missing = finished.await.unwrap_or_default();
                let _ = this.update(cx, |this, cx| {
                    this.dragging -= 1;
                    this.problem = missing.map(SharedString::from).or(this.problem.take());
                    cx.notify();
                });
            })
            .detach();
        }
    }

    // ---- Drawing

    fn render_toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let top = self.folder.as_ref().is_none_or(|folder| sftp::parent(folder) == *folder);
        let some = !self.selected.is_empty();
        let tool = |glyph: &'static str,
                    label: &'static str,
                    enabled: bool,
                    action: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            div()
                .id(label)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(32.))
                .rounded(px(4.))
                .text_color(rgb(if enabled { TEXT } else { EDGE }))
                .role(Role::Button)
                .aria_label(label)
                .child(icon(glyph).text_size(px(14.)))
                .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
                .when(enabled, |tool| {
                    tool.hover(|tool| tool.bg(rgb(HOVER)))
                        .on_click(cx.listener(move |this, _, window, cx| action(this, window, cx)))
                })
        };
        let (eye, hidden) = match self.show_hidden {
            true => ("\u{e7b3}", "Hide names starting with a dot"),
            false => ("\u{ed1a}", "Show names starting with a dot"),
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .p(px(8.))
            .border_b_1()
            .border_color(rgb(LINE))
            .child(tool("\u{e72b}", "Back", !self.back.is_empty(), Self::go_back))
            .child(tool("\u{e72a}", "Forward", !self.forward.is_empty(), Self::go_forward))
            .child(tool("\u{e74a}", "Up", !top, Self::go_up))
            .child(tool("\u{e72c}", "Refresh", true, Self::refresh))
            .child(div().flex_1().min_w_0().mx(px(6.)).child(text_field(
                Input::new(&self.address).aria_label("Folder"),
                &self.address,
                window,
                cx,
            )))
            .child(tool(eye, hidden, true, |this, _, cx| cx.emit(ShowHidden(!this.show_hidden))))
            .child(tool("\u{e8f4}", "New folder", true, Self::new_folder))
            .child(tool("\u{e898}", "Upload files", true, |this, window, cx| this.pick_upload(false, window, cx)))
            .child(tool("\u{e896}", "Download", some, |this, window, cx| this.download(this.chosen(), window, cx)))
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let title = |column: Column, label: &'static str| {
            let arrow = (self.sort.0 == column).then_some(if self.sort.1 { "\u{e70d}" } else { "\u{e70e}" });
            div()
                .id(label)
                .flex()
                .items_center()
                .h_full()
                .gap(px(6.))
                .map(|title| place(title, column))
                .hover(|title| title.text_color(rgb(TEXT)))
                .role(Role::ColumnHeader)
                .aria_label(label)
                .child(label)
                .children(arrow.map(|arrow| icon(arrow).text_size(px(8.))))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sort = (column, this.sort.0 == column && !this.sort.1);
                    this.sort_entries();
                    cx.notify();
                }))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(28.))
            .px(px(14.))
            .gap(px(12.))
            .text_color(rgb(DIM))
            .border_b_1()
            .border_color(rgb(LINE))
            .child(title(Column::Name, "Name"))
            .child(title(Column::Size, "Size"))
            .child(title(Column::Changed, "Changed"))
            .child(title(Column::Rights, "Rights"))
    }

    fn render_row(&self, at: usize, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let entry = &self.entries[at];
        let name: SharedString = entry.name.to_string_lossy().into_owned().into();
        let selected = self.selected.contains(&entry.name);
        let size = if entry.folder { String::new() } else { show_size(entry.size) };
        let changed = if entry.changed == 0 { String::new() } else { show_time(entry.changed) };
        let picture = picture(&name, entry.folder, window);
        let dragged = match self.selected.len() {
            several @ 2.. if selected => count(several, "item").into(),
            _ => name.clone(),
        };
        let kind = if entry.folder { "folder" } else { &size };
        let folder = self.folder.as_ref().filter(|_| entry.folder).map(|folder| folder.join(&entry.name));
        let this = cx.entity();
        div()
            .id(("file", at))
            .flex()
            .items_center()
            .w_full()
            .h(px(ROW))
            .px(px(8.))
            .gap(px(12.))
            .rounded(px(4.))
            .map(|row| if selected { row.bg(rgb(SELECTED)) } else { row.hover(|row| row.bg(rgb(HOVER))) })
            .role(Role::ListBoxOption)
            .aria_label(format!("{name}, {kind}, {changed}"))
            .aria_selected(selected)
            .when(self.cursor.as_ref() == Some(&entry.name), |row| row.aria_active_descendant())
            .child(
                place(div().flex().items_center().gap(px(8.)), Column::Name)
                    .child(picture)
                    .child(div().min_w_0().truncate().child(name))
                    .when(entry.link, |cell| cell.child(icon("\u{e71b}").text_color(rgb(DIM)).text_size(px(10.)))),
            )
            .child(place(div().flex().text_color(rgb(DIM)), Column::Size).child(size))
            .child(place(div().text_color(rgb(DIM)).truncate(), Column::Changed).child(changed))
            .child(place(div().text_color(rgb(DIM)).truncate(), Column::Rights).child(entry.rights.clone()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    let selected = this.entries.get(at).is_some_and(|entry| this.selected.contains(&entry.name));
                    // One that's already selected might be the start of dragging all of them.
                    this.pressed = Some((at, selected));
                    if !selected {
                        this.select(at, event.modifiers);
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    let selected = this.entries.get(at).is_some_and(|entry| this.selected.contains(&entry.name));
                    this.pressed = Some((at, selected));
                    if !selected {
                        this.select(at, Modifiers::default());
                    }
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| this.click(at, event, window, cx)))
            .on_drag(DraggedFiles(dragged), |dragged, _, _, cx| cx.new(|_| DragLabel(dragged.0.clone())))
            .on_drop(cx.listener(move |this, _: &DraggedFiles, window, cx| this.drop_on_row(at, window, cx)))
            .when_some(folder, |row, folder| takes_files(row, folder, cx))
            .context_menu(move |menu, _, cx| {
                let one = this.read(cx).chosen().len() == 1;
                let menu = menu
                    .when(one, |menu| {
                        menu.item(item("Open", &this, |this, window, cx| {
                            if let Some(entry) = this.chosen().pop() {
                                this.open(entry, window, cx);
                            }
                        }))
                    })
                    .item(item("Download", &this, |this, window, cx| this.download(this.chosen(), window, cx)))
                    .when(one, |menu| {
                        menu.item(item("Rename", &this, |this, window, cx| this.rename(window, cx))).item(item(
                            "Copy path",
                            &this,
                            |this, _, cx| this.copy_path(cx),
                        ))
                    })
                    .item(item("Delete", &this, |this, window, cx| this.delete(window, cx)).danger())
                    .separator();
                folder_items(menu, &this)
            })
    }

    fn copy_path(&self, cx: &mut Context<Self>) {
        if let (Some(folder), Some(entry)) = (&self.folder, self.chosen().first()) {
            let path = folder.join(&entry.name).to_string_lossy().into_owned();
            cx.write_to_clipboard(ClipboardItem::new_string(path));
        }
    }

    fn render_branch(
        &self,
        at: usize,
        (path, depth): &(Remote, usize),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let name: SharedString = folder_name(path).into();
        let shown = self.folder.as_ref() == Some(path);
        let inside = self.branches.get(path);
        let arrow = match inside {
            Some(inside) if inside.is_empty() => None,
            Some(_) => Some("\u{e70d}"),
            None => Some("\u{e76c}"),
        };
        let (toggled, opened, into) = (path.clone(), path.clone(), path.clone());
        let row = div()
            .id(("branch", at))
            .flex()
            .items_center()
            .w_full()
            .h(px(ROW))
            .pl(px(2. + *depth as f32 * 14.))
            .pr(px(8.))
            .gap(px(6.))
            .rounded(px(4.))
            .map(|row| if shown { row.bg(rgb(SELECTED)) } else { row.hover(|row| row.bg(rgb(HOVER))) })
            .role(Role::TreeItem)
            .aria_label(name.clone())
            .aria_selected(shown)
            .aria_level(depth + 1)
            .aria_expanded(inside.is_some())
            .child(slot().id("arrow").h_full().children(arrow.map(|arrow| icon(arrow).text_size(px(9.)))).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.toggle_branch(&toggled, window, cx);
                    cx.stop_propagation();
                }),
            ))
            .child(picture(&name, true, window))
            .child(div().flex_1().min_w_0().truncate().child(name))
            .on_click(cx.listener(move |this, _, window, cx| this.go(opened.clone(), Way::New, window, cx)))
            .on_drop(cx.listener(move |this, _: &DraggedFiles, window, cx| this.move_to(into.clone(), window, cx)));
        takes_files(row, path.clone(), cx)
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let rows = self.tree_rows();
        div()
            .id("folders")
            .relative()
            .size_full()
            .p(px(6.))
            .track_focus(&self.tree_focus)
            .role(Role::Tree)
            .aria_label("Folders")
            .on_key_down(cx.listener(Self::on_tree_key))
            .child(
                uniform_list(
                    "branches",
                    rows.len(),
                    cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                        range.map(|at| this.render_branch(at, &rows[at], window, cx)).collect()
                    }),
                )
                .track_scroll(&self.tree_scroll)
                .size_full(),
            )
            .vertical_scrollbar(&self.tree_scroll)
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let clear = |this: &mut Self, _: &gpui::MouseDownEvent, _: &mut Window, cx: &mut Context<Self>| {
            // A row that's been pressed says so before this is asked.
            if this.pressed.is_none() {
                this.selected.clear();
                cx.notify();
            }
        };
        let empty = self.entries.is_empty() && self.folder.is_some() && self.doing.is_empty();
        div()
            .id("files")
            .relative()
            .flex_1()
            .min_h_0()
            .p(px(6.))
            .border_1()
            .border_color(gpui::transparent_black())
            .track_focus(&self.focus)
            .role(Role::ListBox)
            .aria_label("Files")
            .on_key_down(cx.listener(Self::on_key))
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.pressed = None))
            .on_mouse_down(MouseButton::Left, cx.listener(clear))
            .on_mouse_down(MouseButton::Right, cx.listener(clear))
            .on_drag_move(cx.listener(Self::drag_out))
            .on_drag_move(|event: &DragMoveEvent<ExternalPaths>, window, cx| {
                // While the last thing used was the keyboard, even just for Alt+Tab, nothing counts as being
                // under the mouse and the drop would be ignored. An ordinary mouse move puts that right.
                if window.last_input_was_keyboard() {
                    let moved = PlatformInput::MouseMove(event.event.clone());
                    window.defer(cx, move |window, cx| _ = window.dispatch_event(moved, cx));
                }
            })
            .drag_over::<ExternalPaths>(|style, _, _, _| style.border_color(rgb(LIVE)))
            .on_drop(cx.listener(|this, dropped: &ExternalPaths, window, cx| {
                if let Some(folder) = this.folder.clone() {
                    this.upload(dropped.paths().to_vec(), folder, window, cx);
                }
            }))
            .child(
                uniform_list(
                    "rows",
                    self.entries.len(),
                    cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                        range.map(|at| this.render_row(at, window, cx)).collect()
                    }),
                )
                .track_scroll(&self.scroll)
                .size_full(),
            )
            .when(empty, |list| {
                let text = div().text_color(rgb(DIM)).child("Drop files here to upload them");
                list.child(div().absolute().inset_0().flex().items_center().justify_center().child(text))
            })
            .vertical_scrollbar(&self.scroll)
            .context_menu(move |menu, _, _| folder_items(menu, &this))
    }

    fn render_copying(&self, copying: &Copying, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let progress = &copying.progress;
        let (done, total) = (progress.done.load(Ordering::Relaxed), progress.total.load(Ordering::Relaxed));
        let mut files = progress.files_left.load(Ordering::Relaxed);
        if !copying.opening {
            files += self.waiting.iter().map(Plan::files).sum::<usize>();
        }
        let mut text = format!("{} of {}", show_size(done), show_size(total));
        if let (Some((start, before)), Some((end, after))) = (copying.recent.front(), copying.recent.back())
            && end > start
        {
            let speed = after.saturating_sub(*before) as f64 / (*end - *start).as_secs_f64();
            text += &format!(", {} a second", show_size(speed as u64));
        }
        if files > 1 {
            text += &format!(", {files} files left");
        }
        let verb = match copying {
            Copying { opening: true, .. } => "Opening",
            Copying { upload: true, .. } => "Uploading",
            _ => "Downloading",
        };
        // Tells the buttons of several apart.
        let id = Arc::as_ptr(&copying.stop) as usize;
        let stop = copying.stop.clone();
        let name = format!("{verb} {}", progress.current.lock().unwrap());
        let percent = if total == 0 { 0. } else { done as f32 / total as f32 * 100. };
        bar()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .gap(px(12.))
                            .mb(px(5.))
                            .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                            .child(div().flex_none().text_color(rgb(DIM)).child(text)),
                    )
                    .child(ProgressBar::new(("copying", id)).value(percent).color(rgb(LIVE)).accessibility_label(name)),
            )
            .child(
                Button::new(("cancel", id))
                    .outline()
                    .label("Cancel")
                    .on_click(cx.listener(move |this, _, _, cx| this.cancel(&stop, cx))),
            )
    }

    fn render_snag(&self, at: usize, snag: &Snag, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let name = self.edits[at].name();
        let (text, label, replace) = match snag {
            Snag::Failed(why) => (format!("{name} wasn't saved to the server. {why}"), "Try again", false),
            Snag::Changed => {
                let text = format!("{name} wasn't saved. It has changed on the server since you opened it.");
                (text, "Replace it", true)
            }
        };
        alert(("snag", at), text.into())
            .child(
                Button::new(("save", at))
                    .outline()
                    .label(label)
                    .on_click(cx.listener(move |this, _, window, cx| this.save(at, replace, window, cx))),
            )
            .child(Button::new(("leave", at)).ghost().label("Dismiss").on_click(cx.listener(
                move |this, _, window, _| {
                    this.edits[at].snag = None;
                    window.refresh();
                },
            )))
    }

    fn render_failed(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let text: SharedString = match self.failed.iter().map(Plan::files).sum() {
            0 => format!("Not every folder could be made. {}", self.why),
            1 => format!("1 file wasn't copied. {}", self.why),
            files => format!("{files} files weren't copied. {}", self.why),
        }
        .into();
        alert("failed", text)
            .child(
                Button::new("again")
                    .outline()
                    .label("Try again")
                    .on_click(cx.listener(|this, _, window, cx| this.try_again(window, cx))),
            )
            .child(Button::new("give-up").ghost().label("Dismiss").on_click(cx.listener(|this, _, _, cx| {
                this.failed.clear();
                cx.notify();
            })))
    }

    fn render_status(&self) -> impl IntoElement + use<> {
        let mut text = count(self.entries.len(), "item");
        if self.hidden > 0 {
            text += &format!(", {} hidden", self.hidden);
        }
        if !self.selected.is_empty() {
            let chosen = self.entries.iter().filter(|entry| self.selected.contains(&entry.name));
            let size: u64 = chosen.filter(|entry| !entry.folder).map(|entry| entry.size).sum();
            text += &format!(", {} selected", self.selected.len());
            if size > 0 {
                text += &format!(" ({})", show_size(size));
            }
        }
        let doing = self.doing.iter().rfind(|&&doing| doing != COPYING).map(|&doing| doing.into());
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(px(26.))
            .px(px(14.))
            .text_size(px(12.))
            .text_color(rgb(DIM))
            .border_t_1()
            .border_color(rgb(LINE))
            .child(text)
            .children(
                doing
                    .or(self.note.clone())
                    .map(|text: SharedString| div().id("note").role(Role::Status).aria_label(text.clone()).child(text)),
            )
    }

    fn render_files(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, window, cx| this.go_back(window, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, window, cx| this.go_forward(window, cx)),
            )
            .child(self.render_toolbar(window, cx))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("panes")
                        .child(
                            resizable_panel()
                                .size(px(200.))
                                .fixed()
                                .visible(window.viewport_size().width >= px(ROOM_FOR_TREE))
                                .child(self.render_tree(cx)),
                        )
                        .child(
                            resizable_panel().child(
                                div()
                                    .size_full()
                                    .flex()
                                    .flex_col()
                                    .child(self.render_header(cx))
                                    .child(self.render_list(cx)),
                            ),
                        ),
                ),
            )
            .children(self.problem.clone().map(|problem| {
                alert("problem", problem).child(Button::new("dismiss").ghost().label("Dismiss").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.problem = None;
                        cx.notify();
                    },
                )))
            }))
            .when(!self.failed.is_empty(), |pane| pane.child(self.render_failed(cx)))
            .children(self.edits.iter().enumerate().filter_map(|(at, edit)| {
                edit.snag.as_ref().map(|snag| self.render_snag(at, snag, cx).into_any_element())
            }))
            .children(self.copying.iter().filter_map(|copying| {
                let soon = copying.opening && copying.started.elapsed() < MOMENT;
                (!soon).then(|| self.render_copying(copying, cx).into_any_element())
            }))
            .child(self.render_status())
            .into_any_element()
    }
}

impl Render for FilesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.sftp {
            Some(_) => self.render_files(window, cx),
            None => {
                let unsaved = self.unsaved();
                let terminal = div().flex_1().min_h_0().child(self.terminal.clone());
                let pane = div().size_full().flex().flex_col().child(terminal);
                pane.when(!unsaved.is_empty(), |pane| {
                    let text = format!("Changes to {} will be saved once you're connected again.", some_of(&unsaved));
                    pane.child(alert("unsaved", text.into()))
                })
                .into_any_element()
            }
        }
    }
}

impl Focusable for FilesView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.sftp {
            Some(_) => self.focus.clone(),
            None => self.terminal.focus_handle(cx),
        }
    }
}

fn same(a: &Option<Arc<SftpSession>>, b: &Option<Arc<SftpSession>>) -> bool {
    a.as_ref().map(Arc::as_ptr) == b.as_ref().map(Arc::as_ptr)
}

/// The top folder has no name of its own.
fn folder_name(path: &Remote) -> String {
    if *path == "/" { "/".into() } else { sftp::file_name(path) }
}

fn picture(name: &str, folder: bool, window: &Window) -> AnyElement {
    match explorer::icon(name, folder, window.scale_factor() > 1.) {
        Some(picture) => img(picture).flex_none().size(px(16.)).into_any_element(),
        None => icon(if folder { "\u{e8b7}" } else { "\u{e8a5}" }).text_size(px(14.)).into_any_element(),
    }
}

/// Lets files be dropped on a folder's row. The ones from this PC are uploaded there.
fn takes_files(
    row: gpui::Stateful<gpui::Div>,
    folder: Remote,
    cx: &mut Context<FilesView>,
) -> gpui::Stateful<gpui::Div> {
    row.drag_over::<DraggedFiles>(|style, _, _, _| style.bg(rgb(EDGE)))
        .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(rgb(EDGE)))
        .on_drop(cx.listener(move |this, dropped: &ExternalPaths, window, cx| {
            this.upload(dropped.paths().to_vec(), folder.clone(), window, cx);
            // The list behind would otherwise take them too.
            cx.stop_propagation();
        }))
}

fn count(number: usize, thing: &str) -> String {
    format!("{number} {thing}{}", if number == 1 { "" } else { "s" })
}

/// Gives a heading or a cell the width of its column.
fn place<T: Styled>(cell: T, column: Column) -> T {
    match column {
        Column::Name => cell.flex_1().min_w_0(),
        Column::Size => cell.flex_none().w(px(76.)).justify_end(),
        Column::Changed => cell.flex_none().w(px(136.)),
        Column::Rights => cell.flex_none().w(px(84.)),
    }
}

/// A strip below the files.
fn bar() -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(10.))
        .px(px(14.))
        .py(px(8.))
        .bg(rgb(FRAME))
        .border_t_1()
        .border_color(rgb(LINE))
}

fn alert(id: impl Into<ElementId>, text: SharedString) -> gpui::Stateful<gpui::Div> {
    let strip = bar().border_color(rgb(DANGER)).id(id).role(Role::Alert).aria_label(text.clone());
    strip.child(div().flex_1().min_w_0().child(text))
}

/// A dialog's Cancel button, for others to go after.
fn buttons() -> DialogFooter {
    let cancel = DialogClose::new().trigger(|button| button.outline().label("Cancel"));
    DialogFooter::new().child(div().flex_1().child(cancel))
}

/// Buttons in a dialog are all as wide as each other.
fn button_slot(button: Button) -> gpui::Div {
    div().flex_1().child(button.w_full())
}

/// What can be done with the folder itself.
fn folder_items(menu: PopupMenu, files: &Entity<FilesView>) -> PopupMenu {
    menu.item(item("Upload files", files, |this, window, cx| this.pick_upload(false, window, cx)))
        .item(item("Upload folder", files, |this, window, cx| this.pick_upload(true, window, cx)))
        .item(item("New folder", files, |this, window, cx| this.new_folder(window, cx)))
        .item(item("Refresh", files, |this, window, cx| this.refresh(window, cx)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sftp::tests::Folder;

    #[test]
    fn saves_are_noticed_once_they_settle() {
        let pc = Folder::new();
        let local = pc.write("notes.txt", "old");
        let sent = look(&local).unwrap();
        let mut edit = Edit {
            remote: "/notes.txt".into(),
            local: local.clone(),
            seen: (3, 0),
            sent,
            found: sent,
            tried: None,
            saving: false,
            snag: None,
        };
        assert!(!edit.due() && !edit.unsaved());

        pc.write("notes.txt", "half");
        assert!(!edit.due() && edit.unsaved(), "it might not be finished");
        pc.write("notes.txt", "all of it");
        assert!(!edit.due());
        assert!(edit.due());

        // Not twice at once, and not over and over if it can't be saved.
        edit.saving = true;
        assert!(!edit.due());
        (edit.saving, edit.tried) = (false, Some(edit.found));
        assert!(!edit.due() && edit.unsaved());

        // Some editors write a new file and swap it in.
        std::fs::remove_file(&local).unwrap();
        assert!(!edit.due() && !edit.unsaved());
        std::fs::rename(pc.write("notes.tmp", "swapped in"), &local).unwrap();
        assert!(!edit.due());
        assert!(edit.due());
        edit.sent = edit.found;
        assert!(!edit.due() && !edit.unsaved());
    }
    /// A files tab on a folder of this PC, for clicking around in.
    struct Tab {
        server: Folder,
        files: Entity<FilesView>,
        // Its threads do the server's side.
        _runtime: tokio::runtime::Runtime,
    }

    fn open_tab(cx: &mut gpui::TestAppContext, names: &[&str]) -> (Tab, gpui::AnyWindowHandle) {
        cx.executor().allow_parking();
        cx.update(crate::app::init);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let server = Folder::new();
        for name in names {
            match name.strip_suffix('/') {
                Some(folder) => std::fs::create_dir_all(server.0.join(folder)).unwrap(),
                None => _ = server.write(name, name),
            }
        }
        let sftp = runtime.block_on(crate::sftp::tests::connect(&server, u64::MAX));
        let link = Arc::new(Link::new(Some(sftp)));
        let target = crate::ssh::Target {
            host: "127.0.0.1".into(),
            port: 1,
            known_key: None,
            username: None,
            sign_in: crate::ssh::SignIn::Ask,
        };
        let handle = runtime.handle().clone();
        let mut files = None;
        let window = cx.add_window(|window, cx| {
            let terminal = cx.new(|cx| TerminalView::new(Arc::new(target.into()), None, &handle, cx));
            let view = cx.new(|cx| FilesView::new(terminal, link, handle, false, window, cx));
            view.update(cx, |view, cx| view.check_link(window, cx));
            files = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        (Tab { server, files: files.unwrap(), _runtime: runtime }, window.into())
    }

    impl Tab {
        /// Waits for the server, which works on threads of its own.
        fn settle(&self, cx: &mut gpui::VisualTestContext) {
            for _ in 0..1000 {
                cx.run_until_parked();
                if self.files.read_with(cx, |files, _| files.doing.is_empty()) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("the server never answered");
        }

        fn row(&self, at: usize, cx: &gpui::VisualTestContext) -> gpui::Point<gpui::Pixels> {
            self.files.read_with(cx, |files, _| place_of(&files.scroll, at))
        }

        fn branch(&self, at: usize, cx: &gpui::VisualTestContext) -> gpui::Point<gpui::Pixels> {
            self.files.read_with(cx, |files, _| place_of(&files.tree_scroll, at))
        }

        /// The tree as text, indented, with the folder shown marked.
        fn tree(&self, cx: &gpui::VisualTestContext) -> Vec<String> {
            self.files.read_with(cx, |files, _| {
                let rows = files.tree_rows();
                let shown = files.place_in_tree(&rows);
                let line = |(at, (path, depth)): (usize, &(Remote, usize))| {
                    let mark = if Some(at) == shown { "*" } else { "" };
                    format!("{}{}{mark}", " ".repeat(*depth), folder_name(path))
                };
                rows.iter().enumerate().map(line).collect()
            })
        }

        fn selected(&self, cx: &gpui::VisualTestContext) -> Vec<String> {
            self.files.read_with(cx, |files, _| files.chosen().iter().map(|entry| entry.name.to_string()).collect())
        }

        fn there(&self, folder: &str) -> Vec<String> {
            let all = std::fs::read_dir(self.server.0.join(folder)).unwrap();
            let mut names: Vec<_> = all.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }

        fn drag(
            &self,
            from: gpui::Point<gpui::Pixels>,
            to: gpui::Point<gpui::Pixels>,
            modifiers: Modifiers,
            cx: &mut gpui::VisualTestContext,
        ) {
            cx.simulate_mouse_down(from, MouseButton::Left, modifiers);
            // The first move starts the drag.
            cx.simulate_mouse_move(from + gpui::point(px(3.), px(1.)), MouseButton::Left, modifiers);
            cx.simulate_mouse_move(to, MouseButton::Left, modifiers);
            cx.simulate_mouse_up(to, MouseButton::Left, modifiers);
            self.settle(cx);
        }

        /// A click by a hand that isn't quite still.
        fn shaky_click(&self, at: usize, modifiers: Modifiers, cx: &mut gpui::VisualTestContext) {
            let place = self.row(at, cx);
            self.drag(place, place + gpui::point(px(5.), px(2.)), modifiers, cx);
        }
    }

    fn place_of(list: &UniformListScrollHandle, at: usize) -> gpui::Point<gpui::Pixels> {
        list.0.borrow().base_handle.bounds().origin + gpui::point(px(60.), px(ROW * (at as f32 + 0.5)))
    }

    #[gpui::test]
    fn several_can_be_deleted(cx: &mut gpui::TestAppContext) {
        let (tab, window) = open_tab(cx, &["a.txt", "b.txt", "c.txt", "d.txt", "dir/in.txt"]);
        let cx = &mut gpui::VisualTestContext::from_window(window, cx);
        tab.settle(cx);
        // The folder comes first.
        tab.shaky_click(0, Modifiers::default(), cx);
        for at in [1, 2, 4] {
            tab.shaky_click(at, Modifiers::control(), cx);
        }
        assert_eq!(tab.selected(cx), ["dir", "a.txt", "b.txt", "d.txt"]);
        tab.shaky_click(2, Modifiers::control(), cx);
        assert_eq!(tab.selected(cx), ["dir", "a.txt", "d.txt"]);

        cx.simulate_keystrokes("delete");
        cx.simulate_keystrokes("escape");
        tab.settle(cx);
        assert_eq!(tab.there("").len(), 5, "that was only asked");

        cx.simulate_keystrokes("delete");
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() });
        tab.settle(cx);
        assert_eq!(tab.there(""), ["b.txt", "c.txt"]);
    }

    #[gpui::test]
    fn dragging_moves_files_between_folders(cx: &mut gpui::TestAppContext) {
        let (tab, window) = open_tab(cx, &["one/", "two/b.txt", "a.txt", "b.txt", "c.txt"]);
        let cx = &mut gpui::VisualTestContext::from_window(window, cx);
        tab.settle(cx);
        let none = Modifiers::default();
        cx.simulate_click(tab.row(2, cx), none);
        cx.simulate_click(tab.row(3, cx), Modifiers::shift());
        tab.drag(tab.row(3, cx), tab.row(4, cx), none, cx);
        assert_eq!(tab.there("").len(), 5, "a file can't have files in it");
        tab.drag(tab.row(2, cx), tab.row(0, cx), none, cx);
        assert_eq!(tab.there("one"), ["a.txt", "b.txt"]);
        assert_eq!(tab.there(""), ["c.txt", "one", "two"]);

        // The tree has the top folder, then the two in it.
        tab.drag(tab.row(0, cx), tab.branch(1, cx), none, cx);
        assert_eq!(tab.there(""), ["c.txt", "one", "two"], "a folder can't go in itself");
        tab.drag(tab.row(0, cx), tab.branch(2, cx), none, cx);
        assert_eq!(
            (tab.there(""), tab.there("two")),
            (vec!["c.txt".into(), "two".into()], vec!["b.txt".into(), "one".into()])
        );

        // Never over something with the same name.
        cx.simulate_click(tab.branch(1, cx), none);
        tab.settle(cx);
        tab.server.write("b.txt", "precious");
        tab.drag(tab.row(1, cx), tab.branch(0, cx), none, cx);
        assert_eq!(tab.server.read("b.txt"), "precious");
        assert!(tab.files.read_with(cx, |files, _| files.problem.is_some()));
    }

    #[gpui::test]
    fn the_tree_follows_along(cx: &mut gpui::TestAppContext) {
        let (tab, window) = open_tab(cx, &["home/sam/docs/", "home/sam/.config/app/", "home/kim/", "Etc/", "a.txt"]);
        let cx = &mut gpui::VisualTestContext::from_window(window, cx);
        tab.settle(cx);
        assert_eq!(tab.tree(cx), ["/*", " Etc", " home"]);

        let go = |to: &str, cx: &mut gpui::VisualTestContext| {
            let to = Remote::from(to);
            cx.update(|window, cx| tab.files.update(cx, |files, cx| files.go(to, Way::New, window, cx)));
            tab.settle(cx);
        };
        go("/home/sam", cx);
        assert_eq!(tab.tree(cx), ["/", " Etc", " home", "  kim", "  sam*", "   docs"]);
        // Hidden ones only show on the way to the folder that's open.
        go("/home/sam/.config", cx);
        assert_eq!(tab.tree(cx), ["/", " Etc", " home", "  kim", "  sam", "   .config*", "    app", "   docs"]);

        cx.simulate_click(tab.branch(3, cx), Modifiers::default());
        tab.settle(cx);
        assert_eq!(tab.tree(cx), ["/", " Etc", " home", "  kim*", "  sam", "   docs"]);
        cx.simulate_keystrokes("up");
        tab.settle(cx);
        cx.simulate_keystrokes("left");
        tab.settle(cx);
        assert_eq!(tab.tree(cx), ["/", " Etc", " home*"]);

        // From this PC, onto a folder that isn't the one open.
        let pc = Folder::new();
        let paths = ExternalPaths([pc.write("new.txt", "hello")].into_iter().collect());
        let position = tab.branch(1, cx);
        cx.simulate_event(gpui::FileDropEvent::Entered { position, paths });
        cx.simulate_event(gpui::FileDropEvent::Submit { position });
        tab.settle(cx);
        assert_eq!(tab.server.read("Etc/new.txt"), "hello");

        // Changes made elsewhere show up in every open branch.
        std::fs::create_dir(tab.server.0.join("var")).unwrap();
        cx.simulate_keystrokes("f5");
        tab.settle(cx);
        assert_eq!(tab.tree(cx), ["/", " Etc", " home*", " var"]);
    }
}
