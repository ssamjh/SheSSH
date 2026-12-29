//! The window: its tabs, and the vault behind it. The sidebar and pages are in their own files.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, Focusable, FontWeight, Image, ImageFormat, Img, KeyBinding,
    MouseButton, NoAction, Role, ScrollHandle, SharedString, UniformListScrollHandle, Window, WindowControlArea,
    actions, canvas, div, img, point, prelude::*, px, rgb,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_component::{Icon, IconName, Theme, ThemeMode, WindowExt};

use crate::connections::{Connections, Id, Kind, Place, SignIn};
use crate::files::{FilesView, ShowHidden};
use crate::form::Form;
use crate::keys::Locked;
use crate::sftp::{self, Link};
use crate::ssh::{self, SharedTarget, Target};
use crate::terminal::TerminalView;
use crate::unlock::Stage;
use crate::updates;
use crate::vault::sync::Exchange;
use crate::vault::{self, Vault};

/// The strip along the top.
pub const FRAME: u32 = 0x161616;
pub const SIDE: u32 = 0x2c2c2c;
pub const PANE: u32 = 0x202020;
pub const FIELD: u32 = 0x2c2c2c;
pub const LINE: u32 = 0x3d3d3d;
pub const EDGE: u32 = 0x6d6d6d;
pub const HOVER: u32 = 0x383838;
pub const SELECTED: u32 = 0x4a4a4a;
pub const TEXT: u32 = 0xf2f2f2;
pub const DIM: u32 = 0xb0b0b0;
pub const ACCENT: u32 = 0x107c10;
/// Connected, or being typed in.
pub const LIVE: u32 = 0x3fbf3f;
pub const DANGER: u32 = 0xff7b7b;
pub const WARN: u32 = 0xffb900;
pub const FOLDERS: [u32; 8] = [0xffb900, 0x6cb2f7, 0xf08bb4, 0x6ccb7f, 0xb79cf0, 0x5fc9d8, 0xf2895c, 0xb3c46a];

pub const TITLE: &str = "SheSSH";
/// How often to look in the synced folder for other PCs' changes.
const SYNC_EVERY: Duration = Duration::from_secs(5);
const LOOK_FOR_UPDATES_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

actions!(main_window, [NextTab, PreviousTab, CloseTab]);

pub fn init(cx: &mut App) {
    gpui_component::init(cx);
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        let color = |hex: u32| rgb(hex).into();
        theme.font_family = "Segoe UI".into();
        let colors = &mut theme.colors;
        for (slot, hex) in [
            (&mut colors.background, PANE),
            (&mut colors.foreground, TEXT),
            (&mut colors.muted_foreground, DIM),
            (&mut colors.border, LINE),
            (&mut colors.input, EDGE),
            (&mut colors.ring, LIVE),
            (&mut colors.caret, TEXT),
            (&mut colors.popover, SIDE),
            (&mut colors.popover_foreground, TEXT),
            (&mut colors.secondary, FIELD),
            (&mut colors.secondary_hover, HOVER),
            (&mut colors.secondary_active, SELECTED),
            (&mut colors.selection, 0x254177),
            (&mut colors.danger, DANGER),
            (&mut colors.accent, SELECTED),
            (&mut colors.accent_foreground, TEXT),
            (&mut colors.button_primary, ACCENT),
            (&mut colors.button_primary_hover, 0x138a13),
            (&mut colors.button_primary_active, 0x0c650c),
            (&mut colors.button_primary_foreground, 0xffffff),
        ] {
            *slot = color(hex);
        }
    });
    cx.bind_keys([
        KeyBinding::new("ctrl-tab", NextTab, Some("Main")),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some("Main")),
        KeyBinding::new("ctrl-shift-w", CloseTab, Some("Main")),
        // The component library claims these for itself, but a terminal needs them.
        KeyBinding::new("tab", NoAction, Some("Terminal")),
        KeyBinding::new("shift-tab", NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-c", NoAction, Some("Terminal")),
        KeyBinding::new("shift-f10", NoAction, Some("Terminal")),
    ]);
}

pub struct Main {
    pub path: PathBuf,
    runtime: tokio::runtime::Handle,
    pub stage: Stage,
    /// Missing while locked, and while its locks are being changed in the background.
    pub vault: Option<Vault>,
    pub code: Entity<InputState>,
    pub error: Option<SharedString>,
    /// The version of a newer release.
    pub update: Option<SharedString>,

    /// How the last look in the synced folder went.
    pub synced: Exchange,
    pub syncing: bool,
    /// Something changed while syncing.
    pub sync_again: bool,

    tabs: Vec<Tab>,
    active: Option<usize>,
    next_tab: usize,
    tab_scroll: ScrollHandle,

    pub search: Entity<InputState>,
    pub selected: Option<Id>,
    /// Where an item being dragged would land.
    pub drop: Option<Place>,
    pub tree_focus: FocusHandle,
    pub tree_scroll: UniformListScrollHandle,

    /// A key being imported that needs its passphrase.
    pub locked_key: Option<Locked>,
}

struct Tab {
    id: usize,
    page: Page,
}

impl Tab {
    fn files(&self) -> Option<&Entity<FilesView>> {
        match &self.page {
            Page::Terminal { files, .. } => files.as_ref(),
            _ => None,
        }
    }
}

enum Page {
    /// The latency is there while it's connected. With files, it shows those instead of a shell.
    Terminal {
        item: Id,
        name: SharedString,
        target: SharedTarget,
        view: Entity<TerminalView>,
        files: Option<Entity<FilesView>>,
        latency: Option<u32>,
    },
    Form(Box<Form>),
    Settings,
}

/// Stands for the drawn folder in a files tab.
const FILES: &str = "";

struct DraggedTab(usize);

impl Main {
    pub fn new(path: PathBuf, runtime: tokio::runtime::Handle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search name or address").clean_on_escape());
        cx.subscribe_in(&search, window, |this, _, event, window, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.connect_first_match(window, cx),
            _ => {}
        })
        .detach();
        let code = cx.new(|cx| InputState::new(window, cx).placeholder("XXXXX-XXXXX-XXXXX-XXXXX-XXXXX"));
        cx.subscribe_in(&code, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.submit_code(window, cx);
            }
        })
        .detach();
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| this.may_close(window, cx)).unwrap_or(true)
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SYNC_EVERY).await;
                let look = this.update(cx, |this: &mut Self, cx| this.sync(this.synced.seen.clone(), cx));
                if look.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                let found = cx.background_executor().spawn(async { updates::newer() }).await;
                let told = this.update(cx, |this: &mut Self, cx| {
                    if let Some(version) = found {
                        this.update = Some(version.into());
                        cx.notify();
                    }
                });
                if told.is_err() {
                    break;
                }
                cx.background_executor().timer(LOOK_FOR_UPDATES_EVERY).await;
            }
        })
        .detach();
        let mut this = Self {
            path,
            runtime,
            stage: Stage::Working("Opening…"),
            vault: None,
            code,
            error: None,
            update: None,
            synced: Exchange::default(),
            syncing: false,
            sync_again: false,
            tabs: Vec::new(),
            active: None,
            next_tab: 0,
            tab_scroll: ScrollHandle::new(),
            search,
            selected: None,
            drop: None,
            tree_focus: cx.focus_handle(),
            tree_scroll: UniformListScrollHandle::new(),
            locked_key: None,
        };
        this.unlock(window, cx);
        this
    }

    /// Runs `work` away from the window's thread, showing `doing` meanwhile, then hands `done` the result.
    pub fn in_background<T: Send + 'static>(
        &mut self,
        doing: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.stage = Stage::Working(doing);
        cx.notify();
        let work = cx.background_executor().spawn(async move { work() });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            // Fails only if the window has closed.
            let _ = this.update_in(cx, |this, window, cx| {
                done(this, result, window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// For changes that can wait on Windows Hello. The window is covered meanwhile, so nothing else is edited.
    pub fn change_vault<T: Send + 'static>(
        &mut self,
        doing: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Vault) -> vault::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(mut vault) = self.vault.take() else { return };
        let work = move || {
            let result = change(&mut vault);
            (vault, result)
        };
        self.in_background(doing, window, cx, work, |this, (vault, result), window, cx| {
            this.vault = Some(vault);
            this.stage = Stage::Open;
            match result {
                Ok(value) => done(this, value, window, cx),
                Err(vault::Error::Cancelled) => {}
                Err(e) => this.error = Some(e.to_string().into()),
            }
            this.refresh_targets();
            this.sync(None, cx);
        });
    }

    pub fn all(&self) -> &Connections {
        static EMPTY: std::sync::LazyLock<Connections> = std::sync::LazyLock::new(Connections::default);
        self.vault.as_ref().map_or(&EMPTY, |vault| &vault.connections)
    }

    /// Changes the connections, saves them and shares them with other PCs.
    pub fn edit<T>(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Connections) -> T) -> Option<T> {
        let result = change(&mut self.vault.as_mut()?.connections);
        self.save(cx);
        self.sync(None, cx);
        Some(result)
    }

    /// Saves on this PC only.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        if let Some(Err(e)) = self.vault.as_ref().map(Vault::save) {
            self.error = Some(e.to_string().into());
        }
        self.refresh_targets();
        cx.notify();
    }

    /// Makes open tabs use the latest settings if they reconnect.
    fn refresh_targets(&self) {
        for tab in &self.tabs {
            if let Page::Terminal { item, target, .. } = &tab.page
                && let Some(latest) = find_target(self.all(), *item)
            {
                *target.lock().unwrap() = latest;
            }
        }
    }

    // ---- Tabs

    pub fn connect(&mut self, item: Id, files: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = find_target(self.all(), item) else { return };
        let name = self.all().item(item).map(|item| item.name.clone()).unwrap_or_default().into();
        let target = Arc::new(Mutex::new(target));
        let link = files.then(Arc::<Link>::default);
        let view = cx.new(|cx| TerminalView::new(target.clone(), link.clone(), &self.runtime, cx));
        let show_hidden = self.all().local.show_hidden;
        let files = link
            .map(|link| cx.new(|cx| FilesView::new(view.clone(), link, self.runtime.clone(), show_hidden, window, cx)));
        if let Some(files) = &files {
            cx.subscribe_in(files, window, |this, _, &ShowHidden(show), window, cx| {
                if let Some(vault) = &mut this.vault {
                    vault.connections.local.show_hidden = show;
                    this.save(cx);
                }
                for files in this.tabs.iter().filter_map(Tab::files) {
                    files.update(cx, |files, cx| files.set_show_hidden(show, window, cx));
                }
            })
            .detach();
        }
        cx.observe(&view, |this, view, cx| {
            // Waits its turn while the vault's locks are being changed.
            if this.vault.is_some()
                && let Some(server) = view.read(cx).take_accepted()
            {
                this.edit(cx, |all| all.set_known_key(&server.host, server.port, Some(server.key)));
            }
            let now = view.read(cx).latency();
            for tab in &mut this.tabs {
                if let Page::Terminal { view: other, latency, .. } = &mut tab.page
                    && *other == view
                    && *latency != now
                {
                    *latency = now;
                    cx.notify();
                }
            }
        })
        .detach();
        self.add_tab(Page::Terminal { item, name, target, view, files, latency: None }, window, cx);
    }

    /// Goes to the connection's tab, or connects if it hasn't got one.
    pub fn show_or_connect(&mut self, item: Id, window: &mut Window, cx: &mut Context<Self>) {
        match self.terminal_tab(item) {
            Some(tab) => self.activate(tab, window, cx),
            None => self.connect(item, false, window, cx),
        }
    }

    pub fn show_files(&mut self, item: Id, window: &mut Window, cx: &mut Context<Self>) {
        match self.files_tab(item) {
            Some(tab) => self.activate(tab, window, cx),
            None => self.connect(item, true, window, cx),
        }
    }

    pub fn terminal_tab(&self, id: Id) -> Option<usize> {
        self.find_tab(|page| matches!(page, Page::Terminal { item, files: None, .. } if *item == id))
    }

    pub fn files_tab(&self, id: Id) -> Option<usize> {
        self.find_tab(|page| matches!(page, Page::Terminal { item, files: Some(_), .. } if *item == id))
    }

    fn find_tab(&self, wanted: impl Fn(&Page) -> bool) -> Option<usize> {
        let mut tabs = self.tabs.iter().filter(|tab| wanted(&tab.page));
        let first = tabs.next()?.id;
        // Clicking the server you're already looking at shouldn't jump to its other tab.
        Some(tabs.find(|tab| Some(tab.id) == self.active).map_or(first, |tab| tab.id))
    }

    /// The worst of its sessions. `None` unless it's connected.
    pub fn latency(&self, id: Id) -> Option<u32> {
        let sessions = self.tabs.iter().filter_map(|tab| match tab.page {
            Page::Terminal { item, latency, .. } if item == id => latency,
            _ => None,
        });
        sessions.max()
    }

    pub fn show_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.iter().find(|tab| matches!(tab.page, Page::Settings)) {
            Some(tab) => self.activate(tab.id, window, cx),
            None => self.add_tab(Page::Settings, window, cx),
        }
    }

    pub fn show_form(&mut self, form: Form, window: &mut Window, cx: &mut Context<Self>) {
        let same = |tab: &&Tab| matches!(&tab.page, Page::Form(open) if form.id.is_some() && open.id == form.id);
        match self.tabs.iter().find(same) {
            Some(tab) => self.activate(tab.id, window, cx),
            None => self.add_tab(Page::Form(Box::new(form)), window, cx),
        }
    }

    pub fn active_form(&mut self) -> Option<&mut Form> {
        self.tabs.iter_mut().find(|tab| Some(tab.id) == self.active).and_then(|tab| match &mut tab.page {
            Page::Form(form) => Some(&mut **form),
            _ => None,
        })
    }

    fn add_tab(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_tab;
        self.next_tab += 1;
        self.tabs.push(Tab { id, page });
        self.activate(id, window, cx);
    }

    pub fn activate(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.tabs.iter().position(|tab| tab.id == id) else { return };
        self.active = Some(id);
        self.tab_scroll.scroll_to_item(at);
        match &self.tabs[at].page {
            Page::Terminal { item, view, files, .. } => {
                self.selected = Some(*item);
                let focus = files.as_ref().map_or_else(|| view.focus_handle(cx), |files| files.focus_handle(cx));
                focus.focus(window, cx);
            }
            Page::Form(form) => form.name.focus_handle(cx).focus(window, cx),
            Page::Settings => self.tree_focus.focus(window, cx),
        }
        cx.notify();
    }

    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active) = self.active {
            self.close(active, window, cx);
        }
    }

    /// Closes a tab, but asks first if that would cut something off.
    fn try_close(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.tabs.iter().filter(|tab| tab.id == id).find_map(Tab::files).map(|files| files.read(cx));
        let unsaved = files.map(FilesView::unsaved).unwrap_or_default();
        let (title, description, action) = if !unsaved.is_empty() {
            (unsaved_title(&unsaved), UNSAVED, "Close anyway")
        } else if files.is_some_and(FilesView::is_copying) {
            ("Stop copying?".into(), "The files that haven't finished won't be there.", "Stop and close")
        } else {
            return self.close(id, window, cx);
        };
        let this = cx.entity();
        confirm(title, description, action, window, cx, move |window, cx| {
            this.update(cx, |this, cx| this.close(id, window, cx));
        });
    }

    fn close(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.tabs.iter().position(|tab| tab.id == id) else { return };
        self.tabs.remove(at);
        if self.active == Some(id) {
            self.active = None;
            match self.tabs.get(at).or(self.tabs.last()) {
                Some(next) => self.activate(next.id, window, cx),
                None => self.tree_focus.focus(window, cx),
            }
        }
        cx.notify();
    }

    /// Closes the forms of items that no longer exist. Their sessions carry on.
    pub fn close_stale_forms(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let all = self.all();
        let gone = |id: Option<Id>| id.is_some_and(|id| all.item(id).is_none());
        let stale: Vec<usize> = self
            .tabs
            .iter()
            .filter(|tab| matches!(&tab.page, Page::Form(form) if gone(form.id) || gone(form.folder)))
            .map(|tab| tab.id)
            .collect();
        for id in stale {
            self.close(id, window, cx);
        }
    }

    fn step(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(at) = self.tabs.iter().position(|tab| Some(tab.id) == self.active) {
            let next = (at as isize + by).rem_euclid(self.tabs.len() as isize) as usize;
            self.activate(self.tabs[next].id, window, cx);
        }
    }

    fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let open = self.tabs.iter().filter(|tab| matches!(tab.page, Page::Terminal { latency: Some(_), .. })).count();
        let unsaved: Vec<_> =
            self.tabs.iter().filter_map(Tab::files).flat_map(|files| files.read(cx).unsaved()).collect();
        let (title, description) = match open {
            _ if !unsaved.is_empty() => (unsaved_title(&unsaved), UNSAVED),
            0 => return true,
            1 => ("Close the connected session?".into(), "Anything still running there may stop."),
            _ => (format!("Close {open} connected sessions?"), "Anything still running there may stop."),
        };
        if !window.has_active_dialog(cx) {
            let action = if unsaved.is_empty() { "Close" } else { "Close anyway" };
            confirm(title, description, action, window, cx, |window, _| window.remove_window());
        }
        false
    }

    // ---- Drawing

    fn render_tab(&self, tab: &Tab, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let all = self.all();
        let (id, active) = (tab.id, Some(tab.id) == self.active);
        let (name, glyph, latency) = match &tab.page {
            Page::Terminal { item, name, latency, files, .. } => {
                let name = all.item(*item).map_or(name.clone(), |item| item.name.clone().into());
                (name, files.as_ref().map(|_| FILES), *latency)
            }
            Page::Form(form) => (form.title(all), Some("\u{e70f}"), None),
            Page::Settings => ("Settings".into(), Some("\u{e713}"), None),
        };
        let snag = tab.files().is_some_and(|files| files.read(cx).has_snag());
        div()
            .id(("tab", id))
            .group("tab")
            .relative()
            .flex()
            .flex_1()
            .items_center()
            .gap(px(7.))
            .h(px(35.))
            .min_w(px(124.))
            .max_w(px(180.))
            .px(px(9.))
            .rounded_t(px(8.))
            .text_color(rgb(if active { TEXT } else { DIM }))
            .map(|tab| if active { tab.bg(rgb(PANE)).child(tab_feet()) } else { tab.hover(|tab| tab.bg(rgb(HOVER))) })
            .role(Role::Tab)
            .aria_label(describe_connection(&name, latency))
            .aria_selected(active)
            .map(|tab| match (glyph, latency) {
                (Some(FILES), _) if snag => tab.child(folder_icon(rgb(DANGER))),
                (Some(FILES), latency) => tab.child(folder_icon(rgb(if latency.is_some() { LIVE } else { DIM }))),
                (Some(glyph), _) => tab.child(icon(glyph).flex_none().text_size(px(13.))),
                (None, Some(latency)) => tab.child(signal(latency)),
                (None, None) => tab.child(terminal_icon(DIM)),
            })
            .child(div().flex_1().min_w_0().truncate().child(name))
            .child(
                div()
                    .id("close")
                    .flex_none()
                    .p(px(4.))
                    .rounded(px(4.))
                    .hover(|d| d.bg(rgb(LINE)).text_color(rgb(TEXT)))
                    .role(Role::Button)
                    .aria_label("Close tab")
                    .child(icon("\u{e8bb}").text_size(px(8.)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| this.try_close(id, window, cx))),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    // Otherwise the click would take the focus straight back from the page.
                    window.prevent_default();
                    this.activate(id, window, cx);
                }),
            )
            .on_aux_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                if event.is_middle_click() {
                    this.try_close(id, window, cx);
                }
            }))
            .on_drag(DraggedTab(id), |_, _, _, cx| cx.new(|_| gpui::EmptyView))
            .on_drag_move(cx.listener(move |this, event: &gpui::DragMoveEvent<DraggedTab>, _, cx| {
                let (dragged, x) = (event.drag(cx).0, event.event.position.x);
                if dragged != id && x >= event.bounds.left() && x < event.bounds.right() {
                    let position = |id| this.tabs.iter().position(|tab| tab.id == id);
                    if let (Some(from), Some(to)) = (position(dragged), position(id)) {
                        let tab = this.tabs.remove(from);
                        this.tabs.insert(to, tab);
                        cx.notify();
                    }
                }
            }))
    }

    fn render_page(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        match self.tabs.iter().find(|tab| Some(tab.id) == self.active).map(|tab| &tab.page) {
            Some(Page::Terminal { files: Some(files), .. }) => files.clone().into_any_element(),
            Some(Page::Terminal { view, .. }) => view.clone().into_any_element(),
            Some(Page::Form(form)) => self.render_form(form, window, cx).into_any_element(),
            Some(Page::Settings) => self.render_settings(window, cx).into_any_element(),
            None => self.render_empty(cx).into_any_element(),
        }
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let all = self.all();
        let selected = self.selected.and_then(|id| all.item(id));
        let content =
            if let Some(item) = selected {
                let id = item.id;
                let colour = rgb(FOLDERS[all.colour(id).unwrap_or(0) % FOLDERS.len()]);
                let mut panel = div()
                    .w_full()
                    .max_w(px(408.))
                    .bg(rgb(SIDE))
                    .border_1()
                    .border_color(rgb(LINE))
                    .rounded(px(6.))
                    .p(px(22.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .mb(px(16.))
                            .map(|title| match item.kind {
                                Kind::Folder { .. } => title.child(folder_icon(colour)),
                                Kind::Connection { .. } => title.child(terminal_icon(TEXT).size(px(20.))),
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(item.name.clone()),
                            ),
                    );
                let detail = |label: &'static str, value: SharedString| {
                    div()
                        .flex()
                        .items_center()
                        .py(px(5.))
                        .child(div().w(px(94.)).flex_none().text_color(rgb(DIM)).child(label))
                        .child(div().flex_1().min_w_0().truncate().child(value))
                };
                let mut browse = None;
                let action = match &item.kind {
                    Kind::Connection { host } => {
                        let settings = all.effective(id);
                        panel = panel
                            .child(detail("Address", host.clone().into()))
                            .child(detail("Port", settings.port.0.to_string().into()))
                            .child(detail("Username", settings.username.0.unwrap_or("Ask me").to_owned().into()))
                            .child(detail("Sign in with", self.describe_sign_in(settings.sign_in.0)));
                        browse = Some(
                            Button::new("browse")
                                .outline()
                                .label("Browse files")
                                .on_click(cx.listener(move |this, _, window, cx| this.show_files(id, window, cx))),
                        );
                        Button::new("connect")
                            .primary()
                            .label("Connect")
                            .on_click(cx.listener(move |this, _, window, cx| this.show_or_connect(id, window, cx)))
                    }
                    Kind::Folder { .. } => {
                        panel = panel.child(detail("Connections", all.connections_in(id).len().to_string().into()));
                        Button::new("add-in-folder").primary().label("New connection").on_click(
                            cx.listener(move |this, _, window, cx| this.new_item(Some(id), false, window, cx)),
                        )
                    }
                };
                panel.child(
                    div().flex().gap(px(8.)).mt(px(18.)).child(action).children(browse).child(
                        Button::new("edit")
                            .outline()
                            .label("Edit")
                            .on_click(cx.listener(move |this, _, window, cx| this.edit_item(id, window, cx))),
                    ),
                )
            } else {
                let first = all.rows("").is_empty();
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .child(app_icon(56.).mb(px(4.)))
                    .child(div().text_size(px(22.)).font_weight(FontWeight::SEMIBOLD).child(if first {
                        "Add your first server"
                    } else {
                        "Open a connection"
                    }))
                    .child(div().text_color(rgb(DIM)).text_center().child(if first {
                        "Start with a server address or import an SSH key."
                    } else {
                        "Select a server to see details or double-click to connect."
                    }))
                    .child(
                        div()
                            .mt(px(12.))
                            .flex()
                            .gap(px(8.))
                            .child(
                                Button::new("first").primary().label("New connection").on_click(
                                    cx.listener(|this, _, window, cx| this.new_item(None, false, window, cx)),
                                ),
                            )
                            .child(Button::new("first-key").outline().label("Import key").on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.show_settings(window, cx);
                                    this.import_key(window, cx);
                                },
                            ))),
                    )
            };
        div().size_full().flex().items_center().justify_center().p(px(20.)).child(content)
    }

    fn render_error(&self, message: SharedString, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .id("error")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .px(px(14.))
            .py(px(8.))
            .bg(rgb(FRAME))
            .border_t_1()
            .border_color(rgb(DANGER))
            .role(Role::Alert)
            .aria_label(message.clone())
            .child(div().flex_1().min_w_0().child(message))
            .child(Button::new("dismiss").ghost().label("Dismiss").on_click(cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            })))
    }

    fn render_open(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tabs: Vec<_> = self.tabs.iter().map(|tab| self.render_tab(tab, cx).into_any_element()).collect();
        div().size_full().flex().child(self.render_sidebar(window, cx)).child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_end()
                        .h(px(42.))
                        .bg(rgb(FRAME))
                        .child(
                            // Grows with the number of tabs, up to all the room there is, then scrolls.
                            div()
                                .id("tabs")
                                .flex()
                                .min_w_0()
                                // The sides leave room for the feet of the first and last tabs.
                                .px(px(8.))
                                .w(px(180. * self.tabs.len() as f32 + 16.))
                                .overflow_x_scroll()
                                .track_scroll(&self.tab_scroll)
                                .role(Role::TabList)
                                .children(tabs),
                        )
                        .child(
                            div()
                                .id("new-tab")
                                .flex_none()
                                .mb(px(6.))
                                .p(px(6.))
                                .rounded(px(5.))
                                .text_color(rgb(DIM))
                                .hover(|d| d.bg(rgb(SELECTED)))
                                .role(Role::Button)
                                .aria_label("New connection")
                                .child(icon("\u{e710}").text_size(px(11.)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.new_item(this.selected_folder(), false, window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("drag")
                                .flex_1()
                                .min_w(px(40.))
                                .h_full()
                                .window_control_area(WindowControlArea::Drag),
                        )
                        .child(window_buttons(window)),
                )
                .child(div().flex_1().min_h_0().child(self.render_page(window, cx)))
                .children(self.error.clone().map(|message| self.render_error(message, cx))),
        )
    }
}

impl Render for Main {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("Main")
            .size_full()
            .bg(rgb(PANE))
            .text_color(rgb(TEXT))
            .text_size(px(13.))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.step(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| this.step(-1, window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let Some(active) = this.active {
                    this.try_close(active, window, cx);
                }
            }))
            .child(match self.stage {
                Stage::Open => self.render_open(window, cx).into_any_element(),
                _ => self.render_unlock(window, cx).into_any_element(),
            })
    }
}

/// What to connect to and how, with everything inherited worked out.
fn find_target(all: &Connections, id: Id) -> Option<Target> {
    let (host, port) = all.address(id)?;
    let used = all.effective(id);
    Some(Target {
        host: host.to_owned(),
        port,
        known_key: all.known_key(host, port).map(String::from),
        username: used.username.0.map(String::from),
        sign_in: match used.sign_in.0 {
            SignIn::Key(key) => all.key(*key).map_or(ssh::SignIn::Ask, |key| ssh::SignIn::Key(key.clone())),
            SignIn::Password(password) => ssh::SignIn::Password(password.clone()),
            SignIn::Ask => ssh::SignIn::Ask,
        },
    })
}

/// Enter cancels, unless the action's button is given the focus. That's what this returns.
pub fn confirm(
    title: String,
    description: &'static str,
    action: &'static str,
    window: &mut Window,
    cx: &mut App,
    then: impl Fn(&mut Window, &mut App) + 'static,
) -> FocusHandle {
    let then = std::rc::Rc::new(then);
    let focus = cx.focus_handle();
    let button = focus.clone();
    window.open_alert_dialog(cx, move |dialog, _, _| {
        let then = then.clone();
        dialog
            .title(title.clone())
            .description(description)
            .footer(
                DialogFooter::new()
                    .child(div().child(DialogClose::new().trigger(|button| button.label("Cancel"))))
                    .child(div().child(
                        DialogAction::new().child(Button::new("ok").danger().label(action).track_focus(&button)),
                    )),
            )
            .on_ok(move |_, window, cx| {
                then(window, cx);
                true
            })
    });
    focus
}

const UNSAVED: &str = "The latest changes haven't reached the server, and will be lost.";

fn unsaved_title(names: &[String]) -> String {
    format!("Close without saving {}?", sftp::some_of(names))
}

pub fn app_icon(size: f32) -> Img {
    static ICON: LazyLock<Arc<Image>> =
        LazyLock::new(|| Image::from_bytes(ImageFormat::Svg, include_bytes!("../assets/icon.svg").into()).into());
    img(ICON.clone()).flex_none().size(px(size))
}

pub fn terminal_icon(colour: u32) -> Icon {
    Icon::new(IconName::SquareTerminal).flex_none().size(px(16.)).text_color(rgb(colour))
}

/// How many of four bars to show for a latency in milliseconds, their colour, and what to say about it.
fn quality(latency: u32) -> (usize, u32, String) {
    let time = if latency == 0 { "under 1 ms".into() } else { format!("{latency} ms") };
    match latency {
        ssh::NOT_TIMED => (0, LIVE, "Checking the connection".into()),
        ..50 => (4, LIVE, time),
        50..100 => (3, LIVE, time),
        100..250 => (2, WARN, time),
        250..3000 => (1, DANGER, time),
        _ => (1, DANGER, format!("No answer for {} seconds", latency / 1000)),
    }
}

/// What a screen reader says for a connection.
pub fn describe_connection(name: &SharedString, latency: Option<u32>) -> SharedString {
    latency.map_or(name.clone(), |latency| format!("{name}, connected, {}", quality(latency).2).into())
}

/// Signal bars for a connected server. Hovering shows the latency.
pub fn signal(latency: u32) -> impl IntoElement {
    let (lit, colour, text) = quality(latency);
    let bars = (0..4).map(move |i| {
        let height = px(4. + 3. * i as f32);
        div().w(px(3.)).h(height).rounded(px(1.)).bg(rgb(if i < lit { colour } else { EDGE }))
    });
    div()
        .id("signal")
        .flex()
        .flex_none()
        .items_end()
        .justify_center()
        .gap(px(1.))
        // Taller than the bars, to be easier to point at.
        .w(px(16.))
        .py(px(6.))
        .children(bars)
        .tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
}

/// A text box that underlines itself in green while it's being typed in.
pub fn text_field(input: Input, state: &Entity<InputState>, window: &Window, cx: &App) -> Div {
    let focused = state.focus_handle(cx).is_focused(window);
    div()
        .relative()
        .w_full()
        .h(px(32.))
        .flex()
        .items_center()
        .bg(rgb(FIELD))
        .border_1()
        .border_color(rgb(LINE))
        .rounded(px(4.))
        .child(input.appearance(false))
        .child(
            div().absolute().bottom_0().left_0().right_0().h(px(if focused { 2. } else { 1. })).bg(rgb(if focused {
                LIVE
            } else {
                EDGE
            })),
        )
}

/// A symbol from the icon font that comes with Windows.
pub fn icon(glyph: &'static str) -> Div {
    div().font_family("Segoe MDL2 Assets").child(glyph)
}

/// Drawn here because the icon font has no plain filled folder.
pub fn folder_icon(colour: gpui::Rgba) -> Div {
    let part = || div().absolute().left_0().bg(colour).rounded(px(1.5));
    div()
        .relative()
        .flex_none()
        .w(px(16.))
        .h(px(13.))
        .child(part().top_0().w(px(7.)).h(px(5.)))
        .child(part().top(px(2.)).w_full().h(px(11.)))
}

pub fn heading(title: impl Into<SharedString>, note: impl Into<SharedString>) -> Div {
    let note = note.into();
    div()
        .mb(px(16.))
        .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).truncate().child(title.into()))
        .when(!note.is_empty(), |heading| heading.child(div().text_color(rgb(DIM)).child(note)))
}

/// Something went wrong. Screen readers announce it.
pub fn problem(message: SharedString) -> impl IntoElement {
    div().id("problem").text_color(rgb(DANGER)).role(Role::Alert).aria_label(message.clone()).child(message)
}

/// The curves that join the active tab to the page below, drawn just outside its bottom corners.
fn tab_feet() -> impl IntoElement {
    canvas(
        |_, _, _| {},
        |bounds, _, window, _| {
            const R: gpui::Pixels = px(8.);
            for (corner, outward) in [(bounds.bottom_left(), px(-1.)), (bounds.bottom_right(), px(1.))] {
                let mut path = gpui::PathBuilder::fill();
                path.move_to(corner);
                path.line_to(point(corner.x + R * (outward / px(1.)), corner.y));
                path.curve_to(point(corner.x, corner.y - R), corner);
                path.close();
                if let Ok(path) = path.build() {
                    window.paint_path(path, rgb(PANE));
                }
            }
        },
    )
    .absolute()
    .inset_0()
}

pub fn window_buttons(window: &Window) -> impl IntoElement + use<> {
    let button = |id: &'static str, glyph, label: &'static str, area| {
        div()
            .id(id)
            .w(px(44.))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(DIM))
            .hover(move |d| d.text_color(rgb(TEXT)).bg(rgb(if id == "close" { 0xc42b1c } else { HOVER })))
            .role(Role::Button)
            .aria_label(label)
            .window_control_area(area)
            .child(icon(glyph).text_size(px(10.)))
    };
    let (glyph, label) = if window.is_maximized() { ("\u{e923}", "Restore") } else { ("\u{e922}", "Maximise") };
    div()
        .flex()
        .flex_none()
        .h_full()
        .child(button("minimise", "\u{e921}", "Minimise", WindowControlArea::Min))
        .child(button("maximise", glyph, label, WindowControlArea::Max))
        .child(button("close", "\u{e8bb}", "Close", WindowControlArea::Close))
}
