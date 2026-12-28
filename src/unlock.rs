//! What the window shows until the vault is open.

use std::path::PathBuf;

use gpui::{ClipboardItem, Context, Role, SharedString, Window, WindowControlArea, div, prelude::*, px, rgb};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement;
use zeroize::Zeroizing;

use crate::app::{
    DIM, EDGE, FIELD, FRAME, LINE, Main, PANE, TITLE, app_icon, heading, problem, text_field, window_buttons,
};
use crate::device::ThisPc;
use crate::vault::{Error, RecoveryCode, Vault};

/// The app's first name. Changing it would make every vault ask for its recovery code once.
pub const THIS_PC: ThisPc = ThisPc("ssh-manager");

pub enum Stage {
    Working(&'static str),
    /// There's no vault yet.
    Welcome,
    ShowCode(RecoveryCode),
    /// `broken` means this PC's lock doesn't work any more and needs replacing.
    NeedsCode {
        reason: SharedString,
        broken: bool,
    },
    /// Setting this PC up from the vault in a synced folder.
    Join {
        folder: PathBuf,
        problem: Option<SharedString>,
    },
    /// Nothing the user can do in the app would help.
    Failed(SharedString),
    Open,
}

impl Main {
    pub fn unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        self.in_background("Opening…", window, cx, move || Vault::open(&path, &THIS_PC), Self::opened);
    }

    fn opened(&mut self, result: Result<Vault, Error>, window: &mut Window, cx: &mut Context<Self>) {
        self.stage = match result {
            Ok(vault) => {
                self.vault = Some(vault);
                self.tree_focus.focus(window, cx);
                self.sync(None, cx);
                Stage::Open
            }
            Err(Error::Missing) => Stage::Welcome,
            Err(Error::InUse) if crate::show_other_window() => return cx.quit(),
            Err(e @ (Error::NeedsCode(_) | Error::Cancelled)) => {
                self.code.update(cx, |input, cx| input.focus(window, cx));
                Stage::NeedsCode { reason: e.to_string().into(), broken: !matches!(e, Error::Cancelled) }
            }
            Err(e @ Error::Damaged) => {
                let backup = self.path.with_extension("bak");
                let hint = if backup.exists() {
                    format!(" The previous version is {}.", backup.display())
                } else {
                    String::new()
                };
                Stage::Failed(format!("{e}{hint}").into())
            }
            Err(e) => Stage::Failed(e.to_string().into()),
        };
    }

    fn create_vault(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        let work = move || {
            let (mut vault, code) = Vault::create(&path)?;
            // Without a usable TPM the vault still works, but asks for the code every time.
            let locked = vault.lock_to_this_pc(&THIS_PC, false);
            Ok((vault, code, locked))
        };
        self.in_background("Making your vault…", window, cx, work, |this, result: Result<_, Error>, _, _| {
            this.stage = match result {
                Ok((vault, code, locked)) => {
                    this.vault = Some(vault);
                    this.error = locked.err().map(|e| e.to_string().into());
                    Stage::ShowCode(code)
                }
                Err(e) => Stage::Failed(e.to_string().into()),
            };
        });
    }

    fn ask_to_join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_folder(window, cx, |this, folder, window, cx| {
            this.stage = Stage::Join { folder, problem: None };
            this.code.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        });
    }

    fn join(&mut self, folder: PathBuf, code: Zeroizing<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (path, from) = (self.path.clone(), folder.clone());
        let work = move || {
            let mut vault = Vault::join(&path, &from, &code)?;
            let locked = vault.lock_to_this_pc(&THIS_PC, false);
            Ok((vault, locked))
        };
        self.in_background("Opening…", window, cx, work, move |this, result: Result<_, Error>, window, cx| {
            match result {
                Ok((vault, locked)) => {
                    this.code.update(cx, |input, cx| input.set_value("", window, cx));
                    this.error = locked.err().map(|e| e.to_string().into());
                    this.opened(Ok(vault), window, cx);
                }
                Err(e) => {
                    let problem = match e {
                        Error::Missing => "There's no vault in that folder. It may still be syncing.".into(),
                        e => e.to_string().into(),
                    };
                    this.stage = Stage::Join { folder, problem: Some(problem) };
                    this.code.update(cx, |input, cx| input.focus(window, cx));
                }
            }
        });
    }

    pub fn submit_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let code = Zeroizing::new(self.code.read(cx).value().to_string());
        let broken = match &self.stage {
            Stage::NeedsCode { broken, .. } => *broken,
            Stage::Join { folder, .. } => return self.join(folder.clone(), code, window, cx),
            // Asked for in the settings.
            Stage::Open if self.synced.needs_code => {
                let adopt = move |vault: &mut Vault| vault.adopt(&code, &THIS_PC);
                return self.change_vault("Opening…", window, cx, adopt, |this, (), window, cx| {
                    this.error = None;
                    this.code.update(cx, |input, cx| input.set_value("", window, cx));
                });
            }
            _ => return,
        };
        let path = self.path.clone();
        let work = move || {
            let mut vault = Vault::open_with_code(&path, &code)?;
            // Saves needing the code next time. Keeps Windows Hello on if it was.
            let relocked = if broken { vault.lock_to_this_pc(&THIS_PC, vault.needs_hello()) } else { Ok(()) };
            Ok((vault, relocked))
        };
        self.in_background("Opening…", window, cx, work, move |this, result, window, cx| match result {
            Ok((vault, relocked)) => {
                this.code.update(cx, |input, cx| input.set_value("", window, cx));
                this.error = relocked.err().map(|e| e.to_string().into());
                this.opened(Ok(vault), window, cx);
            }
            Err(e @ Error::WrongCode) => {
                this.stage = Stage::NeedsCode { reason: e.to_string().into(), broken };
                this.code.update(cx, |input, cx| input.focus(window, cx));
            }
            Err(e) => this.opened(Err(e), window, cx),
        });
    }

    pub fn render_unlock(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let page = match &self.stage {
            Stage::Working(doing) => div().text_center().text_color(rgb(DIM)).child(*doing),
            Stage::Welcome => div()
                .child(heading("Create your vault", "Keep your servers, SSH keys and passwords together in one encrypted file."))
                .child("Your vault opens automatically on this PC when you’re signed in to Windows.")
                .child(div().mt(px(10.)).child("Next, you’ll get a recovery code. Save it somewhere safe so you can open your vault on another PC."))
                .child(
                    buttons()
                        .child(Button::new("create").primary().label("Create my vault").on_click(
                            cx.listener(|this, _, window, cx| this.create_vault(window, cx)),
                        ))
                        .child(Button::new("join").outline().label("Use a synced vault").on_click(
                            cx.listener(|this, _, window, cx| this.ask_to_join(window, cx)),
                        )),
                ),
            Stage::Join { folder, problem: wrong } => div()
                .child(heading("Use a synced vault", folder.display().to_string()))
                .child("Enter the recovery code you saved when you made the vault. After this, it opens by itself on this PC.")
                .child(div().my(px(14.)).child(text_field(Input::new(&self.code).aria_label("Recovery code"), &self.code, window, cx)))
                .children(wrong.clone().map(problem))
                .child(
                    buttons()
                        .child(Button::new("join-now").primary().label("Open vault").on_click(
                            cx.listener(|this, _, window, cx| this.submit_code(window, cx)),
                        ))
                        .child(Button::new("other-folder").outline().label("Choose another folder").on_click(
                            cx.listener(|this, _, window, cx| this.ask_to_join(window, cx)),
                        ))
                        .child(Button::new("back").ghost().label("Back").on_click(cx.listener(|this, _, _, cx| {
                            this.stage = Stage::Welcome;
                            cx.notify();
                        }))),
                ),
            Stage::ShowCode(code) => {
                let (shown, copied) = (code.0.to_string(), code.0.clone());
                div()
                    .child(heading("Save your recovery code", "This is the only time it's shown."))
                    .child("Print this code or store it away from this PC. If you replace this PC, reinstall Windows or reset the security chip, you’ll need the code to open your vault.")
                    .child(
                        div()
                            .id("code")
                            .my(px(16.))
                            .px(px(16.))
                            .py(px(14.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(EDGE))
                            .bg(rgb(FIELD))
                            .font_family("Consolas")
                            .text_size(px(20.))
                            .role(Role::Label)
                            .aria_label(shown.clone())
                            .child(shown),
                    )
                    .child(
                        buttons()
                            .child(Button::new("saved").primary().label("I've saved it").on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.stage = Stage::Open;
                                    this.tree_focus.focus(window, cx);
                                    cx.notify();
                                },
                            )))
                            .child(Button::new("copy-code").outline().label("Copy").on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copied.to_string()));
                            })),
                    )
            }
            Stage::NeedsCode { reason, broken } => div()
                .child(heading("Enter your recovery code", ""))
                .child(problem(reason.clone()))
                .child(div().my(px(14.)).child(text_field(Input::new(&self.code).aria_label("Recovery code"), &self.code, window, cx)))
                .child(
                    buttons()
                        .child(Button::new("unlock").primary().label("Open vault").on_click(
                            cx.listener(|this, _, window, cx| this.submit_code(window, cx)),
                        ))
                        .when(!broken, |buttons| {
                            buttons.child(Button::new("retry").outline().label("Try Windows Hello again").on_click(
                                cx.listener(|this, _, window, cx| this.unlock(window, cx)),
                            ))
                        }),
                ),
            Stage::Failed(message) => div()
                .child(heading("The vault can't be opened", ""))
                .child(message.clone())
                .child(div().mt(px(8.)).text_color(rgb(DIM)).child(self.path.display().to_string()))
                .child(buttons().child(Button::new("again").outline().label("Try again").on_click(
                    cx.listener(|this, _, window, cx| this.unlock(window, cx)),
                ))),
            Stage::Open => div(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .h(px(42.))
                    .bg(rgb(FRAME))
                    .child(
                        div()
                            .id("drag")
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_center()
                            .px(px(14.))
                            .gap(px(9.))
                            .window_control_area(WindowControlArea::Drag)
                            .child(app_icon(18.))
                            .child(TITLE),
                    )
                    .child(window_buttons(window)),
            )
            .child(
                div().id("vault-page").flex_1().min_h_0().overflow_y_scrollbar().child(
                    div().min_h_full().flex().items_center().justify_center().p(px(16.)).child(
                        page.w_full()
                            .max_w(px(500.))
                            .p(px(26.))
                            .text_size(px(14.))
                            .when(!matches!(self.stage, Stage::Working(_)), |panel| {
                                panel.bg(rgb(PANE)).border_1().border_color(rgb(LINE)).rounded(px(6.))
                            }),
                    ),
                ),
            )
    }
}

fn buttons() -> gpui::Div {
    div().flex().gap(px(8.)).mt(px(16.))
}
