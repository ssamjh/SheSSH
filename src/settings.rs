//! The settings page: keys, syncing between PCs, and how the vault is locked.

use std::path::PathBuf;

use gpui::{Context, FontWeight, PathPromptOptions, SharedString, Window, div, prelude::*, px, rgb};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement;

use crate::app::{DIM, LINE, Main, TEXT, TITLE, confirm, heading, problem, text_field};
use crate::connections::SyncTo;
use crate::unlock::{Stage, THIS_PC};
use crate::updates;
use crate::vault::Vault;
use crate::vault::sync::{Exchange, Listing};

impl Main {
    /// Shares this PC's changes and takes in the others', in the background.
    /// Given what was `seen` last time, does nothing if the folder is still the same.
    pub fn sync(&mut self, seen: Option<Listing>, cx: &mut Context<Self>) {
        if self.syncing {
            self.sync_again |= seen.is_none();
            return;
        }
        let Some(share) = self.vault.as_ref().and_then(Vault::share) else { return };
        self.syncing = true;
        let work = cx.background_executor().spawn(async move { share.exchange(seen) });
        cx.spawn(async move |this, cx| {
            let exchange = work.await;
            let _ = this.update(cx, |this, cx| {
                this.syncing = false;
                if let Some(exchange) = exchange {
                    this.finish_sync(exchange, cx);
                }
                if std::mem::take(&mut this.sync_again) {
                    this.sync(None, cx);
                }
            });
        })
        .detach();
    }

    fn finish_sync(&mut self, mut exchange: Exchange, cx: &mut Context<Self>) {
        let Some(vault) = &mut self.vault else {
            // The locks are being changed right now, so look again later.
            self.synced.seen = None;
            return;
        };
        if vault.connections.local.sync.is_none() {
            return;
        }
        let before = vault.connections.clone();
        for theirs in std::mem::take(&mut exchange.incoming) {
            vault.connections.merge(theirs);
        }
        if vault.connections != before {
            self.save(cx);
        }
        let status = |of: &Exchange| (of.others.clone(), of.problem.clone(), of.needs_code);
        if status(&exchange) != status(&self.synced) {
            cx.notify();
        }
        if exchange.needs_code && !self.synced.needs_code {
            self.error = Some("Syncing needs the other PC's recovery code. Enter it in Settings.".into());
        }
        self.synced = exchange;
    }

    pub fn choose_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Use this folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(folder) = paths.into_iter().next() else { return };
            let _ = this.update_in(cx, |this, window, cx| then(this, folder, window, cx));
        })
        .detach();
    }

    /// `None` stops syncing. This PC keeps everything, and so does the folder.
    fn sync_with(&mut self, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(vault) = &mut self.vault else { return };
        let sync = &mut vault.connections.local.sync;
        *sync = folder.map(|folder| match sync.take() {
            Some(to) => SyncTo { folder, ..to },
            None => SyncTo::new(folder),
        });
        self.synced = Exchange::default();
        self.save(cx);
        self.sync(None, cx);
    }

    pub fn render_settings(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let keys = self.render_keys(window, cx).into_any_element();
        div().size_full().child(
            div()
                .id("settings-page")
                .size_full()
                .px(px(22.))
                .py(px(18.))
                .child(keys)
                .child(self.render_sync(window, cx))
                .child(self.render_locks(cx))
                .child(self.render_version())
                .overflow_y_scrollbar(),
        )
    }

    fn render_sync(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let to = self.vault.as_ref().and_then(|vault| vault.connections.local.sync.as_ref());
        let choose = |id: &'static str, label: &'static str| Button::new(id).outline().label(label);
        let section = div().mt(px(30.)).max_w(px(860.)).child(heading("Sync between PCs", ""));
        let Some(to) = to else {
            return section.child(
                note(
                    "Off",
                    "Choose a folder that OneDrive, Syncthing or similar already syncs. Each PC keeps an encrypted copy of the vault there.",
                )
                .child(choose("choose-folder", "Choose folder").on_click(cx.listener(|this, _, window, cx| {
                    this.choose_folder(window, cx, |this, folder, _, cx| this.sync_with(Some(folder), cx));
                }))),
            );
        };
        let synced = &self.synced;
        let title: SharedString = match &synced.others[..] {
            _ if synced.needs_code => "Paused".into(),
            [] if synced.problem.is_some() => "Not syncing".into(),
            [] => "Ready for your other PCs".into(),
            others => format!("Syncing with {}", others.join(", ")).into(),
        };
        section
            .child(
                note(title, to.folder.display().to_string())
                    .child(choose("change-folder", "Change folder").on_click(cx.listener(|this, _, window, cx| {
                        this.choose_folder(window, cx, |this, folder, _, cx| this.sync_with(Some(folder), cx));
                    })))
                    .child(choose("stop-sync", "Stop syncing").on_click(cx.listener(|this, _, _, cx| this.sync_with(None, cx)))),
            )
            .children(synced.problem.clone().map(|message| div().mt(px(8.)).child(problem(message.into()))))
            .when(!synced.needs_code && synced.others.is_empty() && synced.problem.is_none(), |section| {
                section.child(div().mt(px(8.)).text_color(rgb(DIM)).child(
                    "On the next PC, choose \"Use a synced vault\", pick this folder there, and enter your recovery code.",
                ))
            })
            .when(synced.needs_code, |section| {
                section
                    .child(div().mt(px(10.)).child("The vault in this folder has another recovery code. Enter it to carry on. Nothing on this PC is lost."))
                    .child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .mt(px(8.))
                            .max_w(px(520.))
                            .child(div().flex_1().child(text_field(
                                Input::new(&self.code).aria_label("Recovery code"),
                                &self.code,
                                window,
                                cx,
                            )))
                            .child(Button::new("adopt").primary().label("Sync").on_click(
                                cx.listener(|this, _, window, cx| this.submit_code(window, cx)),
                            )),
                    )
            })
    }

    fn render_version(&self) -> impl IntoElement + use<> {
        let news = match &self.update {
            Some(version) => format!("Version {version} is out."),
            None => "Looks on GitHub for a new version once a day.".into(),
        };
        div().mt(px(30.)).max_w(px(860.)).child(heading("Updates", "")).child(
            note(format!("{TITLE} {}", updates::VERSION), news).when(self.update.is_some(), |note| {
                note.child(
                    Button::new("download")
                        .primary()
                        .label("Download")
                        .on_click(|_, _, cx| cx.open_url(updates::DOWNLOAD)),
                )
            }),
        )
    }

    fn render_locks(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let vault = self.vault.as_ref();
        let (hello, on_this_pc) =
            (vault.is_some_and(|v| v.needs_hello()), vault.is_some_and(|v| v.is_locked_to_a_pc()));
        let syncing = vault.is_some_and(|v| v.connections.local.sync.is_some());
        let hello_note = match (on_this_pc, hello) {
            (false, _) => "Unavailable, because this PC's security chip can't be used.",
            (true, false) => "Off: the vault opens by itself while you're signed in to Windows.",
            (true, true) => "On: the vault opens after your PIN, face or fingerprint.",
        };
        let code_note = if on_this_pc {
            "Opens your vault on another PC, or if this one is reset."
        } else {
            "Needed every time, because this PC's security chip can't be used."
        };
        let warning = if syncing {
            "You'll get a new one to save. Your other PCs stop syncing until you enter it there."
        } else {
            "You'll get a new one to save. The old one stops working."
        };
        div()
            .mt(px(30.))
            .max_w(px(860.))
            .child(heading("Unlocking", ""))
            .child(note("Ask for Windows Hello at launch", hello_note).when(on_this_pc, |note| {
                note.child(Button::new("hello").outline().label(if hello { "Turn off" } else { "Turn on" }).on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.change_vault(
                            if hello { "Turning off Windows Hello…" } else { "Waiting for Windows Hello…" },
                            window,
                            cx,
                            move |vault| vault.lock_to_this_pc(&THIS_PC, !hello),
                            |_, (), _, _| {},
                        );
                    }),
                ))
            }))
            .child(note("Recovery code", code_note).child(
                Button::new("replace-code").outline().label("Replace recovery code").on_click(cx.listener(
                    move |_, _, window, cx| {
                        let this = cx.entity();
                        confirm(
                            "Replace the recovery code?".into(),
                            warning,
                            "Replace",
                            window,
                            cx,
                            move |window, cx| {
                                this.update(cx, |this, cx| {
                                    this.change_vault(
                                        "Making a new recovery code…",
                                        window,
                                        cx,
                                        |vault| vault.replace_shared_code(&THIS_PC),
                                        |this, code, _, _| this.stage = Stage::ShowCode(code),
                                    );
                                });
                            },
                        );
                    },
                )),
            ))
    }
}

fn note(title: impl Into<SharedString>, text: impl Into<SharedString>) -> gpui::Div {
    div().flex().items_center().gap(px(12.)).py(px(12.)).border_t_1().border_color(rgb(LINE)).child(
        div()
            .flex_1()
            .min_w_0()
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(rgb(TEXT)).child(title.into()))
            .child(div().text_color(rgb(DIM)).child(text.into())),
    )
}
