//! Dragging files from a server into File Explorer, or anything else that takes files.
//!
//! Nothing is downloaded until they're dropped. File Explorer then reads each one straight from
//! the server, and shows its own progress and questions about replacing files.

#![allow(non_snake_case)] // Windows' names

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use russh_sftp::client::SftpSession;
use russh_sftp::client::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetCursorPos, GetMessageW, GetWindowThreadProcessId, MSG, PostThreadMessageW, WM_NULL,
    WindowFromPoint,
};
use windows::core::{BOOL, HRESULT, Ref, Result, implement};

use crate::explorer::file_time;
use crate::sftp::{self, Entry, Plan, Remote};

/// The files being dragged, and how to get them.
#[derive(Clone)]
pub struct Source {
    pub sftp: Arc<SftpSession>,
    pub runtime: Handle,
    pub folder: Remote,
    pub entries: Vec<Entry>,
}

/// Whether the mouse is over this app, and not past its edge or over something in front of it.
pub fn over_app() -> bool {
    let (mut mouse, mut process) = (POINT::default(), 0);
    unsafe {
        let _ = GetCursorPos(&mut mouse);
        GetWindowThreadProcessId(WindowFromPoint(mouse), Some(&mut process));
    }
    process == std::process::id()
}

/// Hands a drag that has just begun over to Windows. It answers once everything has been copied,
/// with anything the user should know.
pub fn start(source: Source) -> oneshot::Receiver<Option<String>> {
    let window_thread = unsafe {
        // The window would otherwise keep the mouse to itself.
        let _ = ReleaseCapture();
        GetCurrentThreadId()
    };
    let (finished, answer) = oneshot::channel();
    // Waiting for the server happens on this thread, so it can't be the window's.
    std::thread::spawn(move || {
        let missing = Arc::default();
        unsafe {
            if OleInitialize(None).is_ok() {
                drag(source, window_thread, &missing);
                OleUninitialize();
            }
        }
        // Nobody's listening if the tab has closed.
        let _ = finished.send(missing.lock().unwrap().take());
    });
    answer
}

unsafe fn drag(source: Source, window_thread: u32, missing: &Missing) {
    unsafe {
        let this_thread = GetCurrentThreadId();
        let copying = Arc::new(AtomicBool::new(false));
        let files: IDataObject = Files::new(source, copying.clone(), missing.clone(), this_thread).into();
        let mouse: IDropSource = Mouse.into();
        let mut effect = DROPEFFECT_NONE;
        // Lets this thread see the mouse button that the window's thread saw go down.
        let _ = AttachThreadInput(this_thread, window_thread, true);
        let _ = DoDragDrop(&files, &mouse, DROPEFFECT_COPY, &mut effect);
        let _ = AttachThreadInput(this_thread, window_thread, false);
        // File Explorer carries on copying in the background, and asks for the files through here.
        let mut message = MSG::default();
        while copying.load(Ordering::Relaxed) && GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
    }
}

/// What couldn't be copied, to tell the user.
type Missing = Arc<Mutex<Option<String>>>;

#[implement(IDropSource)]
struct Mouse;

impl IDropSource_Impl for Mouse_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        match (escape.as_bool(), keys.contains(MK_LBUTTON)) {
            (true, _) => DRAGDROP_S_CANCEL,
            (false, false) => DRAGDROP_S_DROP,
            (false, true) => S_OK,
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct Files {
    source: Source,
    /// Everything inside the folders too. Found out when they're dropped.
    plan: OnceLock<Option<Plan>>,
    descriptor: u16,
    contents: u16,
    copying: Arc<AtomicBool>,
    missing: Missing,
    thread: u32,
}

impl Files {
    fn new(source: Source, copying: Arc<AtomicBool>, missing: Missing, thread: u32) -> Self {
        let format = |name| unsafe { RegisterClipboardFormatW(name) as u16 };
        Self {
            source,
            plan: OnceLock::new(),
            descriptor: format(CFSTR_FILEDESCRIPTORW),
            contents: format(CFSTR_FILECONTENTS),
            copying,
            missing,
            thread,
        }
    }

    fn formats(&self) -> [FORMATETC; 2] {
        [(self.descriptor, TYMED_HGLOBAL), (self.contents, TYMED_ISTREAM)].map(|(format, medium)| FORMATETC {
            cfFormat: format,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: medium.0 as u32,
        })
    }

    fn plan(&self) -> Result<&Plan> {
        let look = || {
            let Source { sftp, folder, entries, .. } = self.source.clone();
            let plan = self.source.runtime.block_on(sftp::plan_download(sftp, folder, entries, PathBuf::new()));
            *self.missing.lock().unwrap() = plan.as_ref().map_or_else(|why| Some(why.clone()), Plan::missing);
            plan.ok()
        };
        self.plan.get_or_init(look).as_ref().ok_or(STG_E_READFAULT.into())
    }

    fn descriptors(&self) -> Result<HGLOBAL> {
        let mut files = Vec::new();
        for offered in self.plan()?.offered() {
            let name = offered.path.display().to_string();
            // Refusing them all beats leaving a file out without saying so.
            let Some(file) = describe(offered) else {
                *self.missing.lock().unwrap() =
                    Some(format!("Nothing was copied, because this path is too long: {name}"));
                return Err(STG_E_INVALIDNAME.into());
            };
            files.push(file);
        }
        // A count, then the list.
        let start = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, start + size_of_val(&files[..]))?;
            let to = GlobalLock(memory).cast::<u8>();
            to.cast::<u32>().write_unaligned(files.len() as u32);
            files.as_ptr().cast::<u8>().copy_to_nonoverlapping(to.add(start), size_of_val(&files[..]));
            let _ = GlobalUnlock(memory);
            Ok(memory)
        }
    }
}

fn describe(offered: sftp::Offered) -> Option<FILEDESCRIPTORW> {
    let mut description = FILEDESCRIPTORW { dwFlags: (FD_ATTRIBUTES.0 | FD_PROGRESSUI.0) as u32, ..Default::default() };
    let path: Vec<u16> = offered.path.to_str()?.encode_utf16().collect();
    let mut name = [0; 260];
    // Has to end with a zero.
    name[..259].get_mut(..path.len())?.copy_from_slice(&path);
    description.cFileName = name;
    match offered.file {
        None => description.dwFileAttributes = FILE_ATTRIBUTE_DIRECTORY.0,
        Some((_, size, changed)) => {
            description.dwFlags |= (FD_FILESIZE.0 | FD_WRITESTIME.0) as u32;
            description.dwFileAttributes = FILE_ATTRIBUTE_NORMAL.0;
            (description.nFileSizeHigh, description.nFileSizeLow) = ((size >> 32) as u32, size as u32);
            description.ftLastWriteTime = file_time(changed);
        }
    }
    Some(description)
}

impl IDataObject_Impl for Files_Impl {
    fn GetData(&self, wanted: *const FORMATETC) -> Result<STGMEDIUM> {
        let wanted = unsafe { wanted.as_ref() }.ok_or(E_POINTER)?;
        if self.QueryGetData(wanted) != S_OK {
            return Err(DV_E_FORMATETC.into());
        }
        let mut data = STGMEDIUM::default();
        if wanted.cfFormat == self.descriptor {
            data.tymed = TYMED_HGLOBAL.0 as u32;
            data.u.hGlobal = self.descriptors()?;
        } else {
            let mut offered = self.plan()?.offered();
            let offered = usize::try_from(wanted.lindex).ok().and_then(|at| offered.nth(at));
            let (path, size, _) = offered.and_then(|offered| offered.file).ok_or(DV_E_LINDEX)?;
            let stream: IStream = Contents {
                sftp: self.source.sftp.clone(),
                runtime: self.source.runtime.clone(),
                path: path.clone(),
                size,
                reading: Mutex::new((None, 0)),
            }
            .into();
            data.tymed = TYMED_ISTREAM.0 as u32;
            data.u.pstm = std::mem::ManuallyDrop::new(Some(stream));
        }
        Ok(data)
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, wanted: *const FORMATETC) -> HRESULT {
        let Some(wanted) = (unsafe { wanted.as_ref() }) else { return E_POINTER };
        let offered = |ours: &FORMATETC| ours.cfFormat == wanted.cfFormat && ours.tymed & wanted.tymed != 0;
        if self.formats().iter().any(offered) { S_OK } else { DV_E_FORMATETC }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&self.formats()) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Tells File Explorer it may copy in the background instead of freezing until it's done.
impl IDataObjectAsyncCapability_Impl for Files_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Ok(())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(true.into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        self.copying.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.copying.load(Ordering::Relaxed).into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        self.copying.store(false, Ordering::Relaxed);
        // Wakes the thread up to notice.
        unsafe { PostThreadMessageW(self.thread, WM_NULL, WPARAM(0), LPARAM(0)) }
    }
}

/// One file, read from the server as it's asked for.
#[implement(IStream)]
struct Contents {
    sftp: Arc<SftpSession>,
    runtime: Handle,
    path: Remote,
    size: u64,
    /// The open file and how far along it is. Closed again after a jump.
    reading: Mutex<(Option<File>, u64)>,
}

impl Contents {
    fn fill(&self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let (file, at) = &mut *self.reading.lock().unwrap();
        self.runtime.block_on(async {
            if file.is_none() {
                let mut opened = self.sftp.open(self.path.clone()).await?;
                if *at > 0 {
                    opened.seek(std::io::SeekFrom::Start(*at)).await?;
                }
                *file = Some(opened);
            }
            let file = file.as_mut().expect("just opened");
            let mut filled = 0;
            while filled < buffer.len() {
                match file.read(&mut buffer[filled..]).await? {
                    0 => break,
                    length => filled += length,
                }
            }
            *at += filled as u64;
            Ok(filled)
        })
    }
}

impl ISequentialStream_Impl for Contents_Impl {
    fn Read(&self, buffer: *mut c_void, length: u32, read: *mut u32) -> HRESULT {
        if buffer.is_null() {
            return STG_E_INVALIDPOINTER;
        }
        let buffer = unsafe {
            // Reading into memory nobody has written to isn't allowed in Rust.
            buffer.write_bytes(0, length as usize);
            std::slice::from_raw_parts_mut(buffer.cast::<u8>(), length as usize)
        };
        let result = self.fill(buffer);
        if let Some(read) = unsafe { read.as_mut() } {
            *read = *result.as_ref().unwrap_or(&0) as u32;
        }
        if result.is_ok() { S_OK } else { STG_E_READFAULT }
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Contents_Impl {
    fn Seek(&self, by: i64, from: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let (file, at) = &mut *self.reading.lock().unwrap();
        let start = match from {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *at,
            STREAM_SEEK_END => self.size,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let to = start.checked_add_signed(by).ok_or(STG_E_INVALIDFUNCTION)?;
        if to != *at {
            (*file, *at) = (None, to);
        }
        if let Some(position) = unsafe { position.as_mut() } {
            *position = to;
        }
        Ok(())
    }

    fn Stat(&self, about: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        let about = unsafe { about.as_mut() }.ok_or(STG_E_INVALIDPOINTER)?;
        *about = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.size, ..Default::default() };
        Ok(())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, UNIX_EPOCH};

    use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW};
    use windows::core::HSTRING;

    use super::*;
    use crate::sftp::tests::{Folder, connect};

    /// Drops files on a real folder the way File Explorer does, without using the mouse.
    #[test]
    fn windows_copies_what_is_dropped() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let (server, pc) = (Folder::new(), Folder::new());
        let big = "0123456789abcdef".repeat(100_000) + "end";
        server.write("site/index.html", "hello");
        server.write("site/assets/big.bin", &big);
        server.write("kōrero.txt", "kia ora");
        let sftp = runtime.block_on(connect(&server, u64::MAX));
        let entries = runtime.block_on(sftp::list(&sftp, &"/".into())).unwrap();
        let source = Source { sftp, runtime: runtime.handle().clone(), folder: "/".into(), entries };
        unsafe {
            OleInitialize(None).unwrap();
            let copying = Arc::new(AtomicBool::new(false));
            let files: IDataObject = Files::new(source, copying.clone(), Arc::default(), GetCurrentThreadId()).into();
            let folder: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(pc.0.as_path()), None).unwrap();
            let target: IDropTarget = folder.BindToHandler(None, &BHID_SFUIObject).unwrap();
            let mut effect = DROPEFFECT_COPY;
            target.DragEnter(&files, MK_LBUTTON, POINTL::default(), &mut effect).unwrap();
            assert_eq!(effect, DROPEFFECT_COPY);
            target.Drop(&files, MK_LBUTTON, POINTL::default(), &mut effect).unwrap();
            let started = Instant::now();
            let arrived = || std::fs::metadata(pc.0.join("site/assets/big.bin")).is_ok_and(|about| about.len() > 0);
            while copying.load(Ordering::Relaxed) || !arrived() {
                assert!(started.elapsed() < Duration::from_secs(20), "Windows never copied the files");
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            drop((files, target, folder));
            OleUninitialize();
        }
        assert_eq!((pc.read("site/index.html"), pc.read("kōrero.txt")), ("hello".into(), "kia ora".into()));
        assert!(pc.read("site/assets/big.bin") == big);
        let changed = |folder: &Folder| {
            let about = std::fs::metadata(folder.0.join("kōrero.txt")).unwrap();
            about.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs()
        };
        assert_eq!(changed(&pc), changed(&server));
    }
}
