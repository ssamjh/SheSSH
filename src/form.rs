//! Adding and editing a connection or folder.

use gpui::{App, Context, Div, Entity, FontWeight, Role, SharedString, Window, div, prelude::*, px, rgb};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::DropdownMenu;
use gpui_component::scroll::ScrollableElement;
use zeroize::Zeroizing;

use crate::app::{DIM, FIELD, FOLDERS, LINE, Main, TEXT, heading, problem, text_field};
use crate::connections::{Connections, Id, Kind, Settings, SignIn};
use crate::sidebar::item;

pub struct Form {
    /// `None` for a new item.
    pub id: Option<Id>,
    pub folder: Option<Id>,
    /// Set for folders.
    colour: Option<usize>,
    pub name: Entity<InputState>,
    /// `user@address` for a connection, just the username for a folder.
    login: Entity<InputState>,
    // A username, port or sign-in that's left out is inherited.
    port: Entity<InputState>,
    password: Entity<InputState>,
    sign_in: Option<Choice>,
    /// Kept unless a new one is typed. Never shown.
    saved_password: Option<Zeroizing<String>>,
    error: Option<SharedString>,
}

#[derive(Clone, Copy, PartialEq)]
enum Choice {
    Ask,
    Password,
    Key(Id),
}

impl Form {
    /// `folder` and `is_folder` only matter for a new item.
    pub fn new(
        all: &Connections,
        id: Option<Id>,
        folder: Option<Id>,
        is_folder: bool,
        window: &mut Window,
        cx: &mut Context<Main>,
    ) -> Self {
        let item = id.and_then(|id| all.item(id));
        let nothing = Settings::default();
        let settings = item.map_or(&nothing, |item| &item.settings);
        let colour = match item.map(|item| &item.kind) {
            Some(Kind::Folder { colour, .. }) => Some(*colour),
            Some(Kind::Connection { .. }) => None,
            None => is_folder.then_some(0),
        };
        let folder = item.map_or(folder, |item| item.folder);
        let above = all.effective(folder);
        let login = match (item.map(|item| &item.kind), &settings.username) {
            (Some(Kind::Connection { host }), Some(username)) => format!("{username}@{host}"),
            (Some(Kind::Connection { host }), None) => host.clone(),
            (_, username) => username.clone().unwrap_or_default(),
        };
        let login_hint = match colour {
            Some(_) => above.username.0.unwrap_or("Ask me").to_owned(),
            None => "user@address".to_owned(),
        };
        let (sign_in, saved_password) = match &settings.sign_in {
            None => (None, None),
            Some(SignIn::Ask) => (Some(Choice::Ask), None),
            Some(SignIn::Key(key)) => (Some(Choice::Key(*key)), None),
            Some(SignIn::Password(password)) => (Some(Choice::Password), Some(password.clone())),
        };
        let mut input = |value: &str, placeholder: &str, masked: bool| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value.to_owned())
                    .placeholder(placeholder.to_owned())
                    .masked(masked)
            });
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                InputEvent::PressEnter { .. } => this.save_form(true, window, cx),
                // Keeps the note about what's inherited up to date.
                InputEvent::Change => this.change_form(cx, |_| {}),
                _ => {}
            })
            .detach();
            input
        };
        let password_hint = if saved_password.is_some() { "Saved. Type to replace it" } else { "Password" };
        Self {
            id,
            folder,
            colour,
            name: input(item.map_or("", |item| &item.name), "", false),
            login: input(&login, &login_hint, false),
            port: input(
                &settings.port.map(|port| port.to_string()).unwrap_or_default(),
                &above.port.0.to_string(),
                false,
            ),
            password: input("", password_hint, true),
            sign_in,
            saved_password,
            error: None,
        }
    }

    pub fn title(&self, all: &Connections) -> SharedString {
        match (self.id.and_then(|id| all.item(id)), self.colour) {
            (Some(item), _) => format!("Edit {}", item.name).into(),
            (None, Some(_)) => "New folder".into(),
            (None, None) => "New connection".into(),
        }
    }

    /// Checks the form and works out what to save.
    fn read(&self, cx: &App) -> Result<(String, Kind, Settings), &'static str> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let (name, login, port) = (text(&self.name), text(&self.login), text(&self.port));
        if name.is_empty() {
            return Err("Give it a name.");
        }
        if login.contains(char::is_whitespace) {
            return Err(if self.colour.is_some() {
                "The username can't contain spaces."
            } else {
                "The address can't contain spaces."
            });
        }
        let (kind, username) = match self.colour {
            Some(colour) => (Kind::Folder { colour }, Some(login).filter(|name| !name.is_empty())),
            None => {
                let (username, host) = split_login(&login)?;
                (Kind::Connection { host }, username)
            }
        };
        let port = match port.as_str() {
            "" => None,
            port => Some(port.parse().ok().filter(|&port| port != 0).ok_or("The port is a number from 1 to 65535.")?),
        };
        let typed = Zeroizing::new(self.password.read(cx).value().to_string());
        let sign_in = match self.sign_in {
            None => None,
            Some(Choice::Ask) => Some(SignIn::Ask),
            Some(Choice::Key(key)) => Some(SignIn::Key(key)),
            Some(Choice::Password) if !typed.is_empty() => Some(SignIn::Password(typed)),
            Some(Choice::Password) => match &self.saved_password {
                Some(saved) => Some(SignIn::Password(saved.clone())),
                None => return Err("Type the password, or choose \"Ask me\"."),
            },
        };
        Ok((name, kind, Settings { port, username, sign_in }))
    }
}

impl Main {
    pub fn save_form(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.active_form() else { return };
        let (id, folder) = (form.id, form.folder);
        let (name, kind, settings) = match form.read(cx) {
            Ok(values) => values,
            Err(problem) => {
                form.error = Some(problem.into());
                return cx.notify();
            }
        };
        let is_connection = matches!(kind, Kind::Connection { .. });
        let saved = self.edit(cx, |all| match id.and_then(|id| all.item_mut(id)) {
            Some(item) => {
                (item.name, item.kind, item.settings) = (name, kind, settings);
                item.id
            }
            None => all.add(folder, &name, kind, settings),
        });
        self.close_active(window, cx);
        self.selected = saved;
        if let Some(id) = saved.filter(|_| connect && is_connection) {
            self.connect(id, false, window, cx);
        }
    }

    fn change_form(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Form)) {
        if let Some(form) = self.active_form() {
            form.error = None;
            change(form);
            cx.notify();
        }
    }

    fn colour_from(&self, from: Option<Id>) -> gpui::Rgba {
        rgb(self.all().colour(from).filter(|_| from.is_some()).map_or(DIM, |colour| FOLDERS[colour % FOLDERS.len()]))
    }

    pub fn describe_sign_in(&self, sign_in: &SignIn) -> SharedString {
        match sign_in {
            SignIn::Ask => "Ask me".into(),
            SignIn::Password(_) => "Saved password".into(),
            SignIn::Key(key) => self.all().key(*key).map_or("Missing key".into(), |key| key.name.clone().into()),
        }
    }

    /// What a connection or folder gets from the folders above for the settings it leaves out.
    fn inherited(&self, form: &Form, cx: &App) -> Option<SharedString> {
        let above = self.all().effective(form.folder);
        let source = |from: Option<Id>| from.and_then(|id| self.all().item(id)).map(|folder| folder.name.as_str());
        let login = form.login.read(cx).value();
        let own_username = if form.colour.is_some() { !login.trim().is_empty() } else { login.contains('@') };
        let own_port = !form.port.read(cx).value().trim().is_empty();
        let username = match (above.username.0, source(above.username.1)) {
            _ if own_username => None,
            (Some(username), Some(folder)) => Some(format!("Username {username} from {folder}")),
            _ => Some("Asks for a username".into()),
        };
        let port =
            source(above.port.1).filter(|_| !own_port).map(|folder| format!("Port {} from {folder}", above.port.0));
        let notes: Vec<_> = username.into_iter().chain(port).collect();
        (!notes.is_empty()).then(|| notes.join(". ").into())
    }

    pub fn render_form(&self, form: &Form, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let all = self.all();
        let is_folder = form.colour.is_some();
        let path: Vec<_> = all.lineage(form.folder).map(|folder| folder.name.as_str()).collect();
        let place = path.into_iter().rev().collect::<Vec<_>>().join(" / ");
        let note = match (is_folder, place.is_empty()) {
            (true, _) => "Everything inside uses these settings unless it has its own.".into(),
            (false, false) => format!("In {place}"),
            (false, true) => "Not in a folder".into(),
        };
        let field =
            |state: &Entity<InputState>, label| text_field(Input::new(state).aria_label(label), state, window, cx);
        let login = div()
            .flex()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(field(&form.login, if is_folder { "Username" } else { "Computer name" })),
            )
            .child(div().flex_none().pl(px(16.)).pr(px(10.)).child("Port:"))
            .child(div().w(px(80.)).flex_none().child(field(&form.port, "Port")));
        let (name, password) = (field(&form.name, "Display name"), field(&form.password, "Password"));

        div().size_full().child(
            div()
                .id("form")
                .size_full()
                .px(px(24.))
                .py(px(20.))
                .child(heading(form.title(all), note))
                .child(row("Display name:", true, name))
                .when_some(form.colour, |page, chosen| page.child(self.render_colours(chosen, cx)))
                .child(row(if is_folder { "Username:" } else { "Computer name:" }, !is_folder, login))
                // Always takes up space, so nothing below moves while typing.
                .child(
                    row("", false, div().text_size(px(12.)).text_color(rgb(DIM)).children(self.inherited(form, cx)))
                        .min_h_0()
                        .h(px(18.))
                        .mt(px(-6.))
                        .mb(px(6.)),
                )
                .child(row("Sign in with:", false, self.render_sign_in(form, cx)))
                .when(form.sign_in == Some(Choice::Password), |page| page.child(row("Password:", true, password)))
                .children(form.error.clone().map(|error| row("", false, problem(error))))
                .child(row(
                    "",
                    false,
                    div()
                        .flex()
                        .gap(px(8.))
                        .mt(px(8.))
                        .when(!is_folder, |buttons| {
                            buttons.child(
                                Button::new("save-connect")
                                    .primary()
                                    .label("Save and connect")
                                    .on_click(cx.listener(|this, _, window, cx| this.save_form(true, window, cx))),
                            )
                        })
                        .child(
                            Button::new("save")
                                .map(|button| if is_folder { button.primary() } else { button.outline() })
                                .label("Save")
                                .on_click(cx.listener(|this, _, window, cx| this.save_form(false, window, cx))),
                        )
                        .child(
                            Button::new("cancel")
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| this.close_active(window, cx))),
                        ),
                ))
                .when_some(form.id.filter(|_| is_folder), |page, id| page.child(self.render_uses(id)))
                .overflow_y_scrollbar(),
        )
    }

    fn render_sign_in(&self, form: &Form, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let all = self.all();
        let (above, from) = all.effective(form.folder).sign_in;
        let inherited = match from.and_then(|id| all.item(id)) {
            Some(folder) => format!("{} (from {})", self.describe_sign_in(above), folder.name),
            None => "Ask me".into(),
        };
        let mut choices: Vec<(Option<Choice>, SharedString)> = vec![(None, inherited.into())];
        if from.is_some() || form.sign_in == Some(Choice::Ask) {
            choices.push((Some(Choice::Ask), "Ask me".into()));
        }
        choices.push((Some(Choice::Password), "Password".into()));
        choices.extend(all.keys().iter().map(|key| (Some(Choice::Key(key.id)), format!("Key: {}", key.name).into())));
        let chosen = form.sign_in;
        let label =
            choices.iter().find(|choice| choice.0 == chosen).map_or("Missing key".into(), |choice| choice.1.clone());
        let this = cx.entity();
        Button::new("sign-in")
            .outline()
            .w_full()
            .h(px(32.))
            .bg(rgb(FIELD))
            .border_color(rgb(LINE))
            .label(label)
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                choices
                    .iter()
                    .fold(menu.min_w(px(260.)), |menu, (choice, label)| {
                        let choice = *choice;
                        menu.item(
                            item(label.clone(), &this, move |main, window, cx| {
                                main.change_form(cx, |form| form.sign_in = choice);
                                if let Some(form) = main.active_form().filter(|_| choice == Some(Choice::Password)) {
                                    form.password.clone().update(cx, |input, cx| input.focus(window, cx));
                                }
                            })
                            .checked(choice == chosen),
                        )
                    })
                    .separator()
                    .item(item("Import a key", &this, |main, window, cx| {
                        main.show_settings(window, cx);
                        main.import_key(window, cx);
                    }))
            })
    }

    fn render_colours(&self, chosen: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let names = ["Amber", "Blue", "Pink", "Green", "Purple", "Teal", "Orange", "Olive"];
        let swatches = FOLDERS.iter().enumerate().map(|(i, &colour)| {
            div()
                .id(("colour", i))
                .size(px(24.))
                .rounded(px(5.))
                .border_2()
                .border_color(if i == chosen { rgb(TEXT) } else { rgb(colour) })
                .bg(rgb(colour))
                .cursor_pointer()
                .role(Role::RadioButton)
                .aria_label(names[i])
                .aria_selected(i == chosen)
                .on_click(cx.listener(move |this, _, _, cx| this.change_form(cx, |form| form.colour = Some(i))))
        });
        row("Colour:", false, div().flex().gap(px(6.)).children(swatches.collect::<Vec<_>>()))
    }

    /// What every connection in the folder ends up with.
    fn render_uses(&self, folder: Id) -> impl IntoElement + use<> {
        let all = self.all();
        let cell = |text: String, from: Option<Id>, own: Id| {
            let colour = if from == Some(own) || from.is_none() { rgb(TEXT) } else { self.colour_from(from) };
            div().flex_1().min_w_0().truncate().text_color(colour).child(text)
        };
        let line = || div().flex().gap(px(8.)).py(px(4.)).border_b_1().border_color(rgb(LINE));
        let rows: Vec<_> = all
            .connections_in(folder)
            .into_iter()
            .map(|item| {
                let used = all.effective(item.id);
                let mut path: Vec<_> = all
                    .lineage(item.id)
                    .take_while(|above| above.id != folder)
                    .map(|above| above.name.as_str())
                    .collect();
                path.reverse();
                line()
                    .child(cell(path.join(" / "), None, item.id))
                    .child(cell(used.username.0.unwrap_or("Ask me").into(), used.username.1, item.id))
                    .child(cell(used.port.0.to_string(), used.port.1, item.id))
                    .child(cell(self.describe_sign_in(used.sign_in.0).into(), used.sign_in.1, item.id))
            })
            .collect();
        div().when(!rows.is_empty(), |table| {
            let titles = ["Connection", "Username", "Port", "Sign in with"];
            table
                .child(div().mt(px(20.)).font_weight(FontWeight::SEMIBOLD).child("What each connection uses now"))
                .child(line().text_color(rgb(DIM)).children(titles.map(|title| div().flex_1().child(title))))
                .children(rows)
        })
    }
}

/// Splits `user@address`. The username is optional, and may contain an `@` itself.
fn split_login(login: &str) -> Result<(Option<String>, String), &'static str> {
    let (username, host) = match login.rsplit_once('@') {
        Some(("", _)) => return Err("Add a username before the @, or leave the @ out."),
        Some((username, host)) => (Some(username.to_owned()), host),
        None => (None, login),
    };
    if host.is_empty() { Err("Add an address to connect to.") } else { Ok((username, host.to_owned())) }
}

fn row(label: &'static str, required: bool, field: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .min_h(px(46.))
        .max_w(px(860.))
        .child(
            div()
                .w(px(112.))
                .flex_none()
                .text_right()
                .when(required, |label| label.font_weight(FontWeight::SEMIBOLD))
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(field))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_is_an_address_with_an_optional_username() {
        let split = |login| split_login(login).map(|(username, host)| (username.unwrap_or("-".into()), host));
        let ok = |username: &str, host: &str| Ok((username.to_owned(), host.to_owned()));
        assert_eq!(split("10.0.0.5"), ok("-", "10.0.0.5"));
        assert_eq!(split("root@10.0.0.5"), ok("root", "10.0.0.5"));
        assert_eq!(split("me@example.com@nas"), ok("me@example.com", "nas"));
        for incomplete in ["", "@", "root@", "@nas"] {
            assert!(split(incomplete).is_err(), "{incomplete}");
        }
    }
}
