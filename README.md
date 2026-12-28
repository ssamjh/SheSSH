# <img src="assets/icon.svg" width="32" alt=""> SheSSH

A fast SSH connection manager for Windows. Servers in folders on the left, tabs along the top, and your keys and passwords in an encrypted vault.

![SheSSH with servers in folders](assets/screenshot.png)

## Download

**[Download SheSSH-Setup.exe](../../releases/latest/download/SheSSH-Setup.exe)** for 64-bit Windows 10 or 11 and run it. It doesn't need an administrator.

Windows may warn about an unknown publisher, because the installer isn't signed. Choose **More info**, then **Run anyway**.

## Using it

- **Add a server:** right-click the sidebar. Double-click a server to connect.
- **Folders:** set a port, username or sign-in on a folder, and everything inside uses it, however deep. Any folder or server can set its own instead.
- **Keys:** import PuTTY (`.ppk`) and OpenSSH keys in **Settings**.
- **Terminal:** selecting copies and right-click pastes, like PuTTY.
- **Connection quality:** the bars on a connected server show its latency. Hover for the exact time.
- **Dropped connections** come back by themselves for about 8 minutes. After that, press Enter.

There's no file transfer, port forwarding or jump host support yet.

## Security

Everything is in one encrypted file, `%LOCALAPPDATA%\SheSSH\main.vault`, including the server list.

- A random 256-bit key encrypts it with XChaCha20-Poly1305. Your PC's security chip (TPM) locks that key, so a copied file or a stolen disk can't be opened.
- The vault opens by itself while you're signed in to Windows. Turn on **Windows Hello** in Settings to need your PIN, face or fingerprint too.
- The **recovery code** shown at the start is the only other way in. If you lose both the PC and the code, the vault is gone.
- A new server's fingerprint has to be accepted once. If it changes later, the connection is blocked.

**It can't protect you from malware running under your Windows account**, which can ask Windows to unlock the vault just as the app does.

Once a day, and when it starts, the app asks GitHub whether there's a newer version. It sends nothing about you or your servers, and never installs anything by itself.

## Syncing between PCs

In **Settings**, choose a folder that OneDrive, Syncthing or similar already syncs. On the next PC, choose **Use a synced vault**, pick the same folder and enter your recovery code.

Each PC keeps its own vault, puts an encrypted copy in the folder, and merges in the others. The copies only open with the recovery code. Anyone who can see the folder sees PC names, file sizes and times, and nothing else.

- If two PCs change the same server before syncing, the later change wins. Deleting beats changing.
- To remove a PC, replace the recovery code, then enter the new one on the PCs you're keeping. The removed PC still has what it already had, so change any key or password that matters.

## Development

Install [Rust](https://rustup.rs) with the Visual Studio C++ build tools and a Windows SDK, and [NASM](https://nasm.us) (or set `AWS_LC_SYS_PREBUILT_NASM=1`). Then:

```sh
cargo run -- --vault test.vault   # a separate vault, so yours is safe
cargo test                        # one test needs a TPM
```

To release, set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, commit, then push a matching tag such as `v0.1.0`. GitHub builds the installer and publishes it, and everyone's app tells them about it.

| File | Job |
|---|---|
| `src/vault.rs` | The encrypted file and its locks |
| `src/vault/sync.rs` | Syncing through a folder |
| `src/device.rs` | The security chip and Windows Hello |
| `src/connections.rs` | Folders, servers, inheritance and merging. No window or network, so it's easy to test |
| `src/ssh.rs` | Connecting, signing in, reconnecting and latency |
| `src/terminal.rs` | Drawing the terminal, and its keyboard and mouse |
| `src/app.rs` | The window and its tabs |
| `src/sidebar.rs`, `form.rs`, `settings.rs`, `keys.rs`, `unlock.rs` | The rest of the window |
| `src/updates.rs` | Looking for a new version |
| `installer.iss` | The installer, made with [Inno Setup](https://jrsoftware.org/isinfo.php) |
| `assets/make_icon.py` | Makes `icon.ico` from `icon.svg`: `uv run assets/make_icon.py` |

The keys in `tests/keys` were made for the tests and open nothing.

## Licence

[MIT](LICENSE)
