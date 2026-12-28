// Without this, opening the app would also open a console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod connections;
mod device;
mod dragout;
mod explorer;
mod files;
mod form;
mod keys;
mod settings;
mod sftp;
mod sidebar;
mod ssh;
mod terminal;
mod unlock;
mod updates;
mod vault;

use std::path::PathBuf;

use gpui::{App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_component::Root;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, PCWSTR};

/// `--vault FILE` opens a different vault, mostly for testing.
fn vault_path() -> PathBuf {
    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next()) {
        (Some(flag), Some(path)) if flag == "--vault" => path.into(),
        _ => PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join(app::TITLE).join("main.vault"),
    }
}

/// Starting the app twice should bring up the window that's already open.
fn show_other_window() -> bool {
    let title = HSTRING::from(app::TITLE);
    let mut previous = None;
    unsafe {
        while let Ok(window) = FindWindowExW(None, previous, PCWSTR::null(), &title) {
            let mut process = 0;
            GetWindowThreadProcessId(window, Some(&mut process));
            if process != std::process::id() {
                if IsIconic(window).as_bool() {
                    let _ = ShowWindow(window, SW_RESTORE);
                }
                // Windows may refuse and flash its taskbar button instead. Either way it's been found.
                let _ = SetForegroundWindow(window);
                return true;
            }
            previous = Some(window);
        }
    }
    false
}

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("couldn't start the network threads");
    let path = vault_path();

    gpui_platform::application().with_assets(gpui_kit_assets::Assets).run(move |cx: &mut App| {
        app::init(cx);
        let handle = runtime.handle().clone();
        // Keeps the network threads alive for as long as the app runs.
        cx.on_app_quit(move |_| {
            let _runtime = &runtime;
            async {}
        })
        .detach();
        cx.on_window_closed(|cx, _| cx.quit()).detach();

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1100.), px(700.)), cx))),
            window_min_size: Some(size(px(640.), px(400.))),
            titlebar: Some(TitlebarOptions {
                title: Some(app::TITLE.into()),
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let window = cx.open_window(options, move |window, cx| {
            let main = cx.new(|cx| app::Main::new(path, handle, window, cx));
            cx.new(|cx| Root::new(main, window, cx))
        });
        cx.spawn(async move |cx| {
            window.await.expect("couldn't open the window");
            cx.update(|cx| cx.activate(true));
        })
        .detach();
    });
}
