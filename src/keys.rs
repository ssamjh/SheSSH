//! Importing keys, and the list of them in the settings.

use gpui::{ClipboardItem, Context, Entity, PathPromptOptions, SharedString, Window, div, prelude::*, px, rgb};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use russh::keys::ssh_key::public::KeyData;
use russh::keys::{Algorithm, decode_secret_key, ssh_key};
use zeroize::Zeroizing;

use crate::app::{DIM, LINE, Main, confirm, heading, problem, text_field};
use crate::connections::{Id, Key};

/// A key file that has been read but not unlocked.
pub struct Locked {
    name: String,
    text: Zeroizing<String>,
    passphrase: Entity<InputState>,
    checking: bool,
    problem: Option<SharedString>,
}

#[derive(Debug, PartialEq)]
enum Refused {
    Locked,
    Unreadable(String),
}

/// Checks that a key works. The caller gives it an ID.
fn read_key(name: &str, text: Zeroizing<String>, passphrase: Option<Zeroizing<String>>) -> Result<Key, Refused> {
    let key = decode_secret_key(&text, passphrase.as_ref().map(|p| p.as_str())).map_err(|e| {
        if passphrase.is_some() || is_locked(&text, &e) { Refused::Locked } else { Refused::Unreadable(e.to_string()) }
    })?;
    let public = key.public_key();
    let algorithm = match (key.algorithm(), public.key_data()) {
        (Algorithm::Ed25519, _) => "Ed25519".into(),
        (_, KeyData::Rsa(rsa)) => format!("RSA {}", rsa.key_size()),
        (Algorithm::Ecdsa { curve }, _) => format!("ECDSA {}", curve.to_string().trim_start_matches("nist")),
        (other, _) => other.to_string(),
    };
    let public = public.to_openssh().map_err(|e| Refused::Unreadable(e.to_string()))?;
    Ok(Key { id: 0, name: name.into(), algorithm, public, text, passphrase })
}

fn is_locked(text: &str, error: &russh::keys::Error) -> bool {
    use russh::keys::Error;
    // The .ppk error type isn't public, so look at the file's own "Encryption" line.
    matches!(error, Error::KeyIsEncrypted | Error::SshKey(ssh_key::Error::Encrypted))
        || text.lines().any(|line| line.strip_prefix("Encryption: ").is_some_and(|kind| kind.trim() != "none"))
}

impl Main {
    pub fn import_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                // Key files are tiny. Anything big was picked by mistake.
                let small = std::fs::metadata(&path).is_ok_and(|file| file.len() < 1 << 20);
                match std::fs::read_to_string(&path) {
                    Ok(text) if small => this.add_key(name, Zeroizing::new(text), None, window, cx),
                    _ => this.not_a_key(cx),
                }
            });
        })
        .detach();
    }

    fn not_a_key(&mut self, cx: &mut Context<Self>) {
        self.error = Some("That isn't a private key this app can read. It takes PuTTY (.ppk) and OpenSSH keys.".into());
        cx.notify();
    }

    /// Unlocking is slow by design, so it happens in the background.
    fn add_key(
        &mut self,
        name: String,
        text: Zeroizing<String>,
        passphrase: Option<Zeroizing<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        let retry = passphrase.is_some();
        let work = cx.background_executor().spawn({
            let (name, text) = (name.clone(), text.clone());
            async move { read_key(&name, text, passphrase) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(key) => {
                    this.locked_key = None;
                    if let Some(old) = this.all().keys().iter().find(|old| old.public == key.public) {
                        this.error = Some(format!("That key is already here, as {}.", old.name).into());
                        return cx.notify();
                    }
                    this.edit(cx, |all| all.add_key(key));
                }
                Err(Refused::Locked) if retry => {
                    if let Some(locked) = &mut this.locked_key {
                        locked.checking = false;
                        locked.problem = Some("That passphrase didn't unlock the key.".into());
                        locked.passphrase.update(cx, |input, cx| input.set_value("", window, cx));
                    }
                    cx.notify();
                }
                Err(Refused::Locked) => {
                    let passphrase = cx.new(|cx| InputState::new(window, cx).placeholder("Passphrase").masked(true));
                    cx.subscribe_in(&passphrase, window, |this, _, event, window, cx| {
                        if let InputEvent::PressEnter { .. } = event {
                            this.unlock_key(window, cx);
                        }
                    })
                    .detach();
                    passphrase.update(cx, |input, cx| input.focus(window, cx));
                    this.locked_key = Some(Locked { name, text, passphrase, checking: false, problem: None });
                    cx.notify();
                }
                Err(Refused::Unreadable(_)) => this.not_a_key(cx),
            });
        })
        .detach();
    }

    fn unlock_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(locked) = self.locked_key.as_mut().filter(|locked| !locked.checking) else { return };
        let passphrase = Zeroizing::new(locked.passphrase.read(cx).value().to_string());
        if passphrase.is_empty() {
            return;
        }
        (locked.checking, locked.problem) = (true, None);
        let (name, text) = (locked.name.clone(), locked.text.clone());
        self.add_key(name, text, Some(passphrase), window, cx);
        cx.notify();
    }

    fn delete_key(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.all().key(id) else { return };
        let this = cx.entity();
        let title = format!("Delete the key {}?", key.name);
        confirm(title, "Make sure you have another copy if you still need it.", "Delete", window, cx, move |_, cx| {
            this.update(cx, |this, cx| {
                // Checked again, because the dialog stays open while other things can change.
                if this.all().key_users(id).next().is_none() {
                    this.edit(cx, |all| all.remove_key(id));
                }
            });
        });
    }

    fn render_key(&self, key: &Key, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = key.id;
        let users: Vec<_> = self.all().key_users(id).map(|item| item.name.as_str()).collect();
        let public = key.public.clone();
        let cell = |text: SharedString| div().flex_1().min_w_0().truncate().child(text);
        line()
            .child(cell(key.name.clone().into()))
            .child(cell(key.algorithm.clone().into()))
            .child(cell(if key.passphrase.is_some() { "Saved" } else { "None" }.into()))
            .child(cell(if users.is_empty() { "Nothing".into() } else { users.join(", ").into() }))
            .child(
                div()
                    .w(px(200.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .gap(px(4.))
                    .child(
                        Button::new(("copy", id as usize))
                            .ghost()
                            .label("Copy public key")
                            .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(public.clone()))),
                    )
                    // A key in use has to be swapped out first, so nothing silently loses its sign-in.
                    .when(users.is_empty(), |buttons| {
                        buttons.child(
                            Button::new(("delete", id as usize))
                                .ghost()
                                .label("Delete")
                                .on_click(cx.listener(move |this, _, window, cx| this.delete_key(id, window, cx))),
                        )
                    }),
            )
    }

    pub fn render_keys(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let keys: Vec<_> = self.all().keys().iter().map(|key| self.render_key(key, cx).into_any_element()).collect();
        let titles = ["Name", "Type", "Passphrase", "Used by"];
        let header = line()
            .text_color(rgb(DIM))
            .children(titles.map(|title| div().flex_1().child(title)))
            .child(div().w(px(200.)).flex_none());
        div()
            .child(heading("SSH keys", "PuTTY (.ppk) and OpenSSH keys both work"))
            .when(!keys.is_empty(), |page| page.child(header).children(keys))
            .children(self.locked_key.as_ref().map(|locked| self.render_locked(locked, window, cx)))
            .when(self.locked_key.is_none(), |page| {
                page.child(
                    div().flex().mt(px(16.)).child(
                        Button::new("import-key")
                            .primary()
                            .label("Import key")
                            .on_click(cx.listener(|this, _, window, cx| this.import_key(window, cx))),
                    ),
                )
            })
    }

    fn render_locked(&self, locked: &Locked, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .mt(px(16.))
            .max_w(px(520.))
            .child(format!(
                "{} is protected by a passphrase. It's saved with the key and never shown again.",
                locked.name
            ))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .mt(px(8.))
                    .child(div().flex_1().child(text_field(
                        Input::new(&locked.passphrase).aria_label("Passphrase"),
                        &locked.passphrase,
                        window,
                        cx,
                    )))
                    .child(
                        Button::new("unlock-key")
                            .primary()
                            .label("Import")
                            .loading(locked.checking)
                            .on_click(cx.listener(|this, _, window, cx| this.unlock_key(window, cx))),
                    )
                    .child(Button::new("cancel-key").ghost().label("Cancel").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.locked_key = None;
                            cx.notify();
                        },
                    ))),
            )
            .children(locked.problem.clone().map(|message| div().mt(px(6.)).child(problem(message))))
    }
}

fn line() -> gpui::Div {
    div().flex().items_center().gap(px(8.)).py(px(3.)).border_b_1().border_color(rgb(LINE))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSPHRASE: &str = "correct horse";

    fn read(name: &str, passphrase: Option<&str>) -> Result<Key, Refused> {
        let text = std::fs::read_to_string(format!("{}/tests/keys/{name}.ppk", env!("CARGO_MANIFEST_DIR"))).unwrap();
        read_key(name, Zeroizing::new(text), passphrase.map(|p| Zeroizing::new(p.into())))
    }

    #[test]
    fn putty_keys_unlock() {
        for (name, algorithm) in [
            ("ed25519-v3-locked", "Ed25519"),
            ("ed25519-v2-locked", "Ed25519"),
            ("rsa-v3-locked", "RSA "),
            ("rsa-v2-locked", "RSA "),
            ("ecdsa-v3-locked", "ECDSA p"),
        ] {
            let key = read(name, Some(PASSPHRASE)).ok().unwrap();
            assert!(key.algorithm.starts_with(algorithm), "{name}: {}", key.algorithm);
            assert!(key.public.starts_with("ssh-") || key.public.starts_with("ecdsa-"), "{name}");
            assert!(read(name, Some("wrong")).err() == Some(Refused::Locked), "{name}");
            assert!(read(name, None).err() == Some(Refused::Locked), "{name}");
        }
        assert!(read("ed25519-v3-open", None).ok().unwrap().passphrase.is_none());
        let junk = read_key("junk", Zeroizing::new("hello".into()), None);
        assert!(matches!(junk, Err(Refused::Unreadable(_))));
    }
}
