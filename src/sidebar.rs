//! The list of folders and connections.

use gpui::{
    ClickEvent, Context, Div, DragMoveEvent, Entity, FontWeight, KeyDownEvent, Role, ScrollStrategy, SharedString,
    Window, WindowControlArea, div, prelude::*, px, rgb, uniform_list,
};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_component::scroll::ScrollableElement;

use crate::app::{
    DIM, FOLDERS, FRAME, HOVER, LINE, LIVE, Main, SELECTED, SIDE, TEXT, TITLE, WARN, app_icon, confirm,
    describe_connection, folder_icon, icon, signal, terminal_icon, text_field,
};
use crate::connections::{Id, Kind, Place};
use crate::form::Form;
use crate::ssh;
use crate::updates;

struct DraggedItem {
    id: Id,
    name: SharedString,
}

/// Follows the mouse while dragging.
pub struct DragLabel(pub SharedString);

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.))
            .py(px(4.))
            .rounded(px(5.))
            .bg(rgb(SIDE))
            .border_1()
            .border_color(rgb(LINE))
            .text_color(rgb(TEXT))
            .text_size(px(13.))
            .child(self.0.clone())
    }
}

impl Main {
    /// Where a new item should go: the selected folder, or the selected connection's folder.
    pub fn selected_folder(&self) -> Option<Id> {
        let item = self.all().item(self.selected?)?;
        match item.kind {
            Kind::Folder { .. } => Some(item.id),
            Kind::Connection { .. } => item.folder,
        }
    }

    pub fn new_item(&mut self, folder: Option<Id>, is_folder: bool, window: &mut Window, cx: &mut Context<Self>) {
        let form = Form::new(self.all(), None, folder, is_folder, window, cx);
        self.show_form(form, window, cx);
    }

    pub(crate) fn edit_item(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let form = Form::new(self.all(), Some(id), None, false, window, cx);
        self.show_form(form, window, cx);
    }

    fn delete_item(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.all().item(id) else { return };
        let title = match (&item.kind, self.all().connections_in(id).len()) {
            (Kind::Connection { .. }, _) | (_, 0) => format!("Delete {}?", item.name),
            (_, 1) => format!("Delete {} and the connection in it?", item.name),
            (_, count) => format!("Delete {} and the {count} connections in it?", item.name),
        };
        let this = cx.entity();
        let action = confirm(
            title,
            "This can't be undone. Open sessions stay open.",
            "Delete",
            window,
            cx,
            move |window, cx| {
                this.update(cx, |this, cx| {
                    this.edit(cx, |all| all.remove(id));
                    this.close_stale_forms(window, cx);
                });
            },
        );
        action.focus(window, cx);
    }

    /// The next connection asks about the server's fingerprint again.
    fn forget_server(&mut self, id: Id, cx: &mut Context<Self>) {
        let Some((host, port)) = self.all().address(id).map(|(host, port)| (host.to_owned(), port)) else { return };
        self.edit(cx, |all| all.set_known_key(&host, port, None));
    }

    /// Each PC has its own folders open.
    fn toggle_folder(&mut self, id: Id, cx: &mut Context<Self>) {
        if let Some(vault) = &mut self.vault {
            vault.connections.toggle_folder(id);
            self.save(cx);
        }
    }

    pub fn connect_first_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = self.search.read(cx).value();
        let is_connection =
            |id: Id| matches!(self.all().item(id).map(|item| &item.kind), Some(Kind::Connection { .. }));
        let first = self.all().rows(&search).into_iter().map(|row| row.0).find(|&id| is_connection(id));
        if let Some(id) = first.filter(|_| !search.trim().is_empty()) {
            self.show_or_connect(id, window, cx);
        }
    }

    fn click_item(&mut self, id: Id, clicks: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(id);
        self.tree_focus.focus(window, cx);
        let is_folder = matches!(self.all().item(id).map(|item| &item.kind), Some(Kind::Folder { .. }));
        match clicks {
            2 if is_folder => self.toggle_folder(id, cx),
            1 => {
                if let Some(tab) = self.terminal_tab(id).or(self.files_tab(id)) {
                    self.activate(tab, window, cx);
                }
            }
            2 => self.show_or_connect(id, window, cx),
            _ => {}
        }
        cx.notify();
    }

    fn on_tree_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let rows = self.all().rows(&self.search.read(cx).value());
        let at = rows.iter().position(|row| Some(row.0) == self.selected);
        let select = |this: &mut Self, at: usize| {
            this.selected = rows.get(at).map(|row| row.0).or(this.selected);
            this.tree_scroll.scroll_to_item(at, ScrollStrategy::Nearest);
        };
        let selected = self.selected.and_then(|id| self.all().item(id));
        let folder = selected.and_then(|item| match item.kind {
            Kind::Folder { .. } => Some((item.id, self.all().is_closed(item.id))),
            Kind::Connection { .. } => None,
        });
        let parent = selected.and_then(|item| item.folder);
        match event.keystroke.key.as_str() {
            "down" => select(self, at.map_or(0, |at| (at + 1).min(rows.len().saturating_sub(1)))),
            "up" => select(self, at.map_or(0, |at| at.saturating_sub(1))),
            "right" if let Some((id, true)) = folder => self.toggle_folder(id, cx),
            "left" => match (folder, parent) {
                (Some((id, false)), _) => self.toggle_folder(id, cx),
                (_, Some(parent)) => {
                    if let Some(at) = rows.iter().position(|row| row.0 == parent) {
                        select(self, at);
                    }
                }
                _ => {}
            },
            "enter" => match (folder, self.selected) {
                (Some((id, _)), _) => self.toggle_folder(id, cx),
                (None, Some(id)) => self.show_or_connect(id, window, cx),
                _ => {}
            },
            "f2" if let Some(id) = self.selected => self.edit_item(id, window, cx),
            "delete" if let Some(id) = self.selected => self.delete_item(id, window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Folders take a drop in their middle. Near an edge, and on connections, it goes in between.
    fn drag_over_item(&mut self, id: Id, event: &DragMoveEvent<DraggedItem>, cx: &mut Context<Self>) {
        if !event.bounds.contains(&event.event.position) {
            return;
        }
        let height = (event.event.position.y - event.bounds.top()) / event.bounds.size.height;
        let is_folder = matches!(self.all().item(id).map(|item| &item.kind), Some(Kind::Folder { .. }));
        let place = match (is_folder, height) {
            (true, ..0.25) => Place::Before(id),
            (true, _) => Place::Into(Some(id)),
            (false, ..0.5) => Place::Before(id),
            (false, _) => Place::After(id),
        };
        if self.drop != Some(place) {
            self.drop = Some(place);
            cx.notify();
        }
    }

    fn drop_item(&mut self, dragged: Id, place: Place, cx: &mut Context<Self>) {
        self.drop = None;
        self.edit(cx, |all| all.move_to(dragged, place));
    }

    fn render_row(&self, id: Id, depth: usize, dragging: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let all = self.all();
        let item = all.item(id).expect("rows only lists items that exist");
        let name: SharedString = item.name.clone().into();
        let colour = rgb(all.colour(id).map_or(DIM, |colour| FOLDERS[colour % FOLDERS.len()]));
        let folder = matches!(item.kind, Kind::Folder { .. }).then(|| all.is_closed(id));
        // Where a new item goes when it's added from this row's menu.
        let inside = if folder.is_some() { Some(id) } else { item.folder };
        let (latency, selected) = (self.latency(id), self.selected == Some(id));
        let drop = self.drop.filter(|_| dragging);
        let indent = px(4. + depth as f32 * 20.);
        let line = || div().absolute().left(indent).right_0().h(px(2.)).bg(rgb(TEXT));
        let this = cx.entity();
        div()
            .id(("item", id as usize))
            .relative()
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(27.))
            .w_full()
            .pl(indent)
            .pr(px(9.))
            .rounded(px(4.))
            .map(|row| if selected { row.bg(rgb(SELECTED)) } else { row.hover(|row| row.bg(rgb(HOVER))) })
            .when(drop == Some(Place::Into(Some(id))), |row| row.bg(rgb(LINE)))
            .when(drop == Some(Place::Before(id)), |row| row.child(line().top_0()))
            .when(drop == Some(Place::After(id)), |row| row.child(line().bottom_0()))
            .role(Role::TreeItem)
            .aria_label(describe_connection(&name, latency))
            .aria_selected(selected)
            .aria_level(depth + 1)
            .map(|row| match folder {
                Some(collapsed) => row
                    .aria_expanded(!collapsed)
                    .child(
                        slot()
                            .id("arrow")
                            .h_full()
                            .child(icon(if collapsed { "\u{e76c}" } else { "\u{e70d}" }).text_size(px(9.)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_folder(id, cx);
                                cx.stop_propagation();
                            })),
                    )
                    .child(folder_icon(colour)),
                None => row.child(slot().children(latency.map(signal))).child(terminal_icon(if latency.is_some() {
                    LIVE
                } else {
                    DIM
                })),
            })
            .child(div().flex_1().min_w_0().truncate().child(name.clone()))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_item(id, event.click_count(), window, cx);
            }))
            .on_drag(DraggedItem { id, name }, |item, _, _, cx| cx.new(|_| DragLabel(item.name.clone())))
            .on_drag_move(cx.listener(move |this, event, _, cx| this.drag_over_item(id, event, cx)))
            .on_drop(cx.listener(|this, dragged: &DraggedItem, _, cx| {
                if let Some(place) = this.drop {
                    this.drop_item(dragged.id, place, cx);
                }
                // The list behind would otherwise move it to the end.
                cx.stop_propagation();
            }))
            .context_menu(move |menu, _, cx| {
                this.update(cx, |this, cx| {
                    this.selected = Some(id);
                    cx.notify();
                });
                let main = this.read(cx);
                let open = main.terminal_tab(id).is_some();
                let known =
                    main.all().address(id).is_some_and(|(host, port)| main.all().known_key(host, port).is_some());
                let menu = if folder.is_some() { menu } else { connect_item(menu, &this, id, open).separator() };
                edit_items(add_items(menu, &this, inside).separator(), &this, id, known)
            })
    }

    pub fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let rows = self.all().rows(&self.search.read(cx).value());
        let nothing = rows.is_empty().then(|| {
            if self.search.read(cx).value().is_empty() { "Right-click here to add a server" } else { "No matches" }
        });
        let trouble = self.synced.needs_code || self.synced.problem.is_some();
        let this = cx.entity();
        div()
            .w(px(270.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(SIDE))
            .border_r_1()
            .border_color(rgb(LINE))
            .child(
                div()
                    .id("title")
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(42.))
                    .px(px(14.))
                    .gap(px(9.))
                    .bg(rgb(FRAME))
                    .window_control_area(WindowControlArea::Drag)
                    .child(app_icon(18.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(14.)).child(TITLE)),
            )
            .child(
                div().p(px(8.)).child(text_field(
                    Input::new(&self.search)
                        .suffix(icon("\u{e721}").text_color(rgb(DIM)).text_size(px(12.)))
                        .cleanable(true)
                        .aria_label("Search"),
                    &self.search,
                    window,
                    cx,
                )),
            )
            .children(nothing.map(|text| div().px(px(14.)).py(px(4.)).text_color(rgb(DIM)).child(text)))
            .child(
                div()
                    .id("tree")
                    .flex_1()
                    .min_h_0()
                    .px(px(6.))
                    .track_focus(&self.tree_focus)
                    .role(Role::Tree)
                    .aria_label("Connections")
                    .on_key_down(cx.listener(Self::on_tree_key))
                    .on_drop(cx.listener(|this, dragged: &DraggedItem, _, cx| {
                        this.drop_item(dragged.id, Place::Into(None), cx);
                    }))
                    .child(
                        uniform_list(
                            "rows",
                            rows.len(),
                            cx.processor(move |this, range, _, cx| {
                                let dragging = cx.has_active_drag();
                                let range: std::ops::Range<usize> = range;
                                range
                                    .filter_map(|i| rows.get(i))
                                    .map(|&(id, depth)| this.render_row(id, depth, dragging, cx))
                                    .collect()
                            }),
                        )
                        .track_scroll(&self.tree_scroll)
                        .size_full(),
                    )
                    .vertical_scrollbar(&self.tree_scroll)
                    // The rows have their own menus, so this is for the space below them.
                    .context_menu(move |menu, _, _| add_items(menu, &this, None)),
            )
            .children(self.update.clone().map(|version| {
                let text: SharedString = format!("Version {version} is out").into();
                div()
                    .id("update")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(9.))
                    .h(px(42.))
                    .px(px(14.))
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .hover(|row| row.bg(rgb(HOVER)))
                    .role(Role::Link)
                    .aria_label(text.clone())
                    .child(icon("\u{e896}").text_color(rgb(LIVE)).text_size(px(14.)))
                    .child(div().flex_1().child(text))
                    .child(div().text_color(rgb(LIVE)).child("Download"))
                    .on_click(|_, _, cx| cx.open_url(updates::DOWNLOAD))
            }))
            .child(
                div()
                    .id("settings")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(9.))
                    .h(px(42.))
                    .px(px(14.))
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .hover(|row| row.bg(rgb(HOVER)))
                    .role(Role::Button)
                    .aria_label(if trouble { "Settings, syncing needs attention" } else { "Settings" })
                    .child(icon("\u{e713}").text_size(px(14.)))
                    .child(div().flex_1().child("Settings"))
                    .when(trouble, |row| row.child(icon("\u{e7ba}").text_color(rgb(WARN)).text_size(px(13.))))
                    .on_click(cx.listener(|this, _, window, cx| this.show_settings(window, cx))),
            )
    }
}

/// Holds the arrow or the connected dot, so the icons after it line up.
pub fn slot() -> Div {
    div().flex().flex_none().items_center().justify_center().w(px(16.))
}

pub fn item<T: 'static>(
    label: impl Into<SharedString>,
    view: &Entity<T>,
    action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> PopupMenuItem {
    let view = view.clone();
    PopupMenuItem::new(label).on_click(move |_, window, cx| view.update(cx, |view, cx| action(view, window, cx)))
}

fn connect_item(menu: PopupMenu, main: &Entity<Main>, id: Id, open: bool) -> PopupMenu {
    let label = if open { "Open another session" } else { "Connect" };
    menu.item(item(label, main, move |main, window, cx| main.connect(id, false, window, cx))).item(item(
        "Browse files",
        main,
        move |main, window, cx| main.show_files(id, window, cx),
    ))
}

fn edit_items(menu: PopupMenu, main: &Entity<Main>, id: Id, known: bool) -> PopupMenu {
    menu.item(item("Edit", main, move |main, window, cx| main.edit_item(id, window, cx)))
        .when(known, |menu| menu.item(item(ssh::FORGET, main, move |main, _, cx| main.forget_server(id, cx))))
        .item(item("Delete", main, move |main, window, cx| main.delete_item(id, window, cx)).danger())
}

fn add_items(menu: PopupMenu, main: &Entity<Main>, folder: Option<Id>) -> PopupMenu {
    menu.item(item("New connection", main, move |main, window, cx| main.new_item(folder, false, window, cx)))
        .item(item("New folder", main, move |main, window, cx| main.new_item(folder, true, window, cx)))
}
