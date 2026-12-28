//! Icons, dates and sizes the way File Explorer shows them, and opening files in the text editor.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::{HSTRING, PWSTR, w};

/// The icon Windows has for this kind of file. `large` is for screens that are scaled up.
pub fn icon(name: &str, folder: bool, large: bool) -> Option<Arc<RenderImage>> {
    type Icons = HashMap<(String, bool), Option<Arc<RenderImage>>>;
    thread_local! {
        static FOUND: RefCell<Icons> = RefCell::default();
    }
    // A slash can't be in an extension, so it stands for a folder.
    let extension = match name.rsplit_once('.') {
        _ if folder => "/".into(),
        // Real ones are short, and a server can send any number of made-up ones.
        Some((_, extension)) if extension.len() <= 12 => extension.to_lowercase(),
        _ => String::new(),
    };
    FOUND.with_borrow_mut(|found| {
        found.entry((extension, large)).or_insert_with_key(|(extension, _)| look_up(extension, folder, large)).clone()
    })
}

fn look_up(extension: &str, folder: bool, large: bool) -> Option<Arc<RenderImage>> {
    // Going by the attributes given means the file doesn't have to exist.
    let flags = SHGFI_ICON | SHGFI_USEFILEATTRIBUTES | if large { SHGFI_LARGEICON } else { SHGFI_SMALLICON };
    let (name, attributes) = match folder {
        true => ("folder".into(), FILE_ATTRIBUTE_DIRECTORY),
        false => (format!("file.{extension}"), FILE_ATTRIBUTE_NORMAL),
    };
    let mut info = SHFILEINFOW::default();
    unsafe {
        SHGetFileInfoW(&HSTRING::from(name), attributes, Some(&mut info), size_of::<SHFILEINFOW>() as u32, flags);
        if info.hIcon.is_invalid() {
            return None;
        }
        let pixels = pixels(info.hIcon);
        let _ = DestroyIcon(info.hIcon);
        Some(Arc::new(RenderImage::new(vec![Frame::new(pixels?)])))
    }
}

/// In the order blue, green, red, which is what gets drawn.
unsafe fn pixels(icon: HICON) -> Option<RgbaImage> {
    unsafe {
        let mut parts = ICONINFO::default();
        GetIconInfo(icon, &mut parts).ok()?;
        let mut about = BITMAP::default();
        GetObjectW(parts.hbmColor.into(), size_of::<BITMAP>() as i32, Some((&raw mut about).cast()));
        let (width, height) = (about.bmWidth, about.bmHeight);
        let mut data = vec![0; (width * height * 4) as usize];
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // from the top down
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        };
        let mut layout = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let screen = GetDC(None);
        let to = Some(data.as_mut_ptr().cast());
        GetDIBits(screen, parts.hbmColor, 0, height as u32, to, &mut layout, DIB_RGB_COLORS);
        ReleaseDC(None, screen);
        let _ = DeleteObject(parts.hbmColor.into());
        let _ = DeleteObject(parts.hbmMask.into());
        // Very old icons keep what's see-through elsewhere, and would come out blank.
        let visible = data.chunks(4).any(|pixel| pixel[3] > 0);
        RgbaImage::from_raw(width as u32, height as u32, data).filter(|_| visible)
    }
}

/// Opens any file in the program Windows opens `.txt` files with. It has to be started directly:
/// asking Windows to open the file could run it instead, if it's a script or a program.
// shortcut: editors from the Store that can't be started this way become Notepad. Use
// IApplicationActivationManager if anyone has one.
pub fn edit(path: &Path) -> std::io::Result<()> {
    let start = |editor: &Path| Command::new(editor).arg(path).spawn().map(drop);
    text_editor()
        .map_or(Err(std::io::ErrorKind::NotFound.into()), |editor| start(&editor))
        .or_else(|_| start(Path::new("notepad.exe")))
}

fn text_editor() -> Option<PathBuf> {
    let (mut program, mut length) = ([0; 1024], 1024);
    let to = Some(PWSTR(program.as_mut_ptr()));
    let found = unsafe {
        AssocQueryStringW(ASSOCF_INIT_IGNOREUNKNOWN, ASSOCSTR_EXECUTABLE, w!(".txt"), w!("open"), to, &mut length)
    };
    // The length counts the zero at the end.
    found.is_ok().then(|| String::from_utf16_lossy(&program[..length as usize - 1]).into())
}

/// Counts from 1601, in tenths of a microsecond.
pub fn file_time(seconds: u32) -> FILETIME {
    let ticks = (u64::from(seconds) + 11_644_473_600) * 10_000_000;
    FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 }
}

pub fn show_time(seconds: u32) -> String {
    let mut text = [0; 64];
    let mut style = FDTF_SHORTDATE | FDTF_SHORTTIME;
    unsafe { SHFormatDateTimeW(&file_time(seconds), Some(&mut style), &mut text) };
    // It adds invisible marks for right-to-left languages, and zeros fill the rest.
    String::from_utf16_lossy(&text).replace(['\u{200e}', '\u{200f}', '\0'], "")
}

pub fn show_size(bytes: u64) -> String {
    let (mut size, mut unit) = (bytes as f64, "bytes");
    for larger in ["KB", "MB", "GB", "TB"] {
        if size < 1000. {
            break;
        }
        (size, unit) = (size / 1024., larger);
    }
    if bytes == 1 {
        return "1 byte".into();
    }
    if unit == "bytes" || size >= 9.95 { format!("{size:.0} {unit}") } else { format!("{size:.1} {unit}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        for (bytes, shown) in [
            (0, "0 bytes"),
            (999, "999 bytes"),
            (1000, "1.0 KB"),
            (1536, "1.5 KB"),
            (10_200, "10 KB"),
            (1_048_576, "1.0 MB"),
            (5_000_000_000, "4.7 GB"),
        ] {
            assert_eq!(show_size(bytes), shown);
        }
    }

    #[test]
    fn windows_has_icons_and_dates() {
        assert!(show_time(1_798_416_000).contains("26"), "{}", show_time(1_798_416_000));
        assert!(icon("notes.txt", false, false).is_some() && icon("site", true, true).is_some());
        assert!(icon("strange.zzzz", false, false).is_some());
    }
}
