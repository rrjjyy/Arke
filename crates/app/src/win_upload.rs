//! Select files in Arke and return their paths to a browser's open dialog.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GW_OWNER, GetClassNameW, GetDlgCtrlID, GetForegroundWindow, GetMessageW,
    GetWindow, GetWindowThreadProcessId, IsWindowVisible, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WM_HOTKEY, WM_QUIT,
    WM_SETTEXT,
};
use windows::core::BOOL;

const HOTKEY_ID: i32 = 1;
const VK_U: u32 = 0x55;
const FILE_NAME: i32 = 0x047c; // cmb13, from the SDK's dlgs.h

#[derive(Default)]
struct HotkeyThread {
    id: AtomicU32,
    stopped: AtomicBool,
}

pub(crate) struct Hotkey(Arc<HotkeyThread>);

impl Hotkey {
    pub(crate) fn start(targets: flume::Sender<Target>) -> Option<Self> {
        let state = Arc::new(HotkeyThread::default());
        let worker = Arc::clone(&state);
        std::thread::Builder::new()
            .name("upload-hotkey".into())
            .spawn(move || run_hotkey(&worker, &targets))
            .ok()?;
        Some(Self(state))
    }
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        let thread = self.0.id.load(Ordering::SeqCst);
        if thread != 0 {
            // SAFETY: the worker owns this message queue and consumes WM_QUIT.
            let _ = unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }
}

fn run_hotkey(state: &HotkeyThread, targets: &flume::Sender<Target>) {
    let mut message = MSG::default();
    // SAFETY: make the thread's message queue before publishing its id to Hotkey::drop.
    unsafe {
        let _ = PeekMessageW(&raw mut message, None, 0, 0, PM_NOREMOVE);
        state.id.store(GetCurrentThreadId(), Ordering::SeqCst);
    }
    if !state.stopped.load(Ordering::SeqCst) {
        // SAFETY: the shortcut belongs to this thread and is released on this thread.
        match unsafe {
            RegisterHotKey(
                None,
                HOTKEY_ID,
                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                VK_U,
            )
        } {
            Ok(()) => {
                // SAFETY: valid MSG on the current thread; this worker owns no windows.
                while unsafe { GetMessageW(&raw mut message, None, 0, 0) }.0 > 0 {
                    if state.stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    if message.message == WM_HOTKEY
                        && let Some(target) = Target::foreground()
                    {
                        let _ = targets.try_send(target);
                    }
                }
                // SAFETY: unregister the shortcut registered above before leaving.
                let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
            }
            Err(err) => log::warn!("cannot register the upload shortcut: {err}"),
        }
    }
    state.id.store(0, Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    dialog: isize,
    owner: isize,
    dialog_pid: u32,
    owner_pid: u32,
}

impl Target {
    fn foreground() -> Option<Self> {
        // SAFETY: Windows supplies the current foreground window, which may be null.
        let dialog = unsafe { GetForegroundWindow() };
        if !has_class(dialog, "#32770") || file_name_control(dialog).is_none() {
            return None;
        }
        // SAFETY: querying ownership does not change either window.
        let owner = unsafe { GetWindow(dialog, GW_OWNER) }.ok()?;
        let owner_pid = process_id(owner);
        if !crate::instance::process_exe(owner_pid)
            .as_deref()
            .is_some_and(is_browser)
        {
            return None;
        }
        Some(Self {
            dialog: dialog.0 as isize,
            owner: owner.0 as isize,
            dialog_pid: process_id(dialog),
            owner_pid,
        })
    }

    fn live_dialog(self) -> Option<HWND> {
        let dialog = HWND(self.dialog as *mut _);
        let owner = HWND(self.owner as *mut _);
        // SAFETY: queries only, and a handle for a closed window fails the checks.
        let still_owned = unsafe { GetWindow(dialog, GW_OWNER) }.ok()? == owner;
        if !still_owned
            || !has_class(dialog, "#32770")
            || process_id(dialog) != self.dialog_pid
            || process_id(owner) != self.owner_pid
            || !unsafe { IsWindowVisible(dialog) }.as_bool()
        {
            return None;
        }
        Some(dialog)
    }

    pub(crate) fn fill(self, paths: &str) -> bool {
        let Some(dialog) = self.live_dialog() else {
            return false;
        };
        let Some(control) = file_name_control(dialog) else {
            return false;
        };
        let mut edit = if has_class(control, "Edit") {
            control
        } else {
            HWND::default()
        };
        if edit.0.is_null() {
            // SAFETY: the callback writes only to the local HWND during enumeration.
            let _ = unsafe {
                EnumChildWindows(
                    Some(control),
                    Some(find_edit),
                    LPARAM((&raw mut edit) as isize),
                )
            };
        }
        if edit.0.is_null() {
            return false;
        }
        let text: Vec<u16> = paths.encode_utf16().chain([0]).collect();
        let mut result = 0;
        // SAFETY: WM_SETTEXT is a marshalled system message; the text lives through the call.
        // Keep the wait bounded so a hung or unresponsive dialog can fall back to the clipboard.
        let sent = unsafe {
            SendMessageTimeoutW(
                edit,
                WM_SETTEXT,
                WPARAM(0),
                LPARAM(text.as_ptr() as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                400,
                Some(&raw mut result),
            )
        };
        sent.0 != 0 && result != 0
    }

    pub(crate) fn bring_back(self) {
        if self.live_dialog().is_some() {
            crate::win::bring_to_front(self.dialog, None);
        }
    }
}

fn is_browser(exe: &Path) -> bool {
    exe.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("chrome.exe") || name.eq_ignore_ascii_case("msedge.exe")
        })
}

fn process_id(hwnd: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: the output points to a local u32; an invalid window leaves the id at zero.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    pid
}

fn has_class(hwnd: HWND, name: &str) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut class = [0u16; 64];
    // SAFETY: the buffer is writable throughout the call.
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    len > 0
        && class[..len as usize]
            .iter()
            .copied()
            .eq(name.encode_utf16())
}

fn file_name_control(dialog: HWND) -> Option<HWND> {
    let mut control = HWND::default();
    // SAFETY: the callback writes only to this local HWND during enumeration.
    let _ = unsafe {
        EnumChildWindows(
            Some(dialog),
            Some(find_file_name),
            LPARAM((&raw mut control) as isize),
        )
    };
    (!control.0.is_null()).then_some(control)
}

unsafe extern "system" fn find_file_name(hwnd: HWND, out: LPARAM) -> BOOL {
    // SAFETY: the control id is read from a window in the enumeration.
    if unsafe { GetDlgCtrlID(hwnd) } != FILE_NAME {
        return BOOL(1);
    }
    // SAFETY: the caller passes an exclusive pointer to a local HWND.
    unsafe { *(out.0 as *mut HWND) = hwnd };
    BOOL(0)
}

unsafe extern "system" fn find_edit(hwnd: HWND, out: LPARAM) -> BOOL {
    if !has_class(hwnd, "Edit") {
        return BOOL(1);
    }
    // SAFETY: the caller passes an exclusive pointer to a local HWND.
    unsafe { *(out.0 as *mut HWND) = hwnd };
    BOOL(0)
}

pub(crate) fn file_paths(entries: Vec<(PathBuf, bool)>) -> Vec<PathBuf> {
    entries
        .into_iter()
        .filter_map(|(path, directory)| {
            (!directory && path.is_absolute() && !arke_core::remote::is_remote(&path))
                .then_some(path)
        })
        .collect()
}

pub(crate) fn dialog_text(paths: &[PathBuf]) -> Option<String> {
    let mut fields = Vec::with_capacity(paths.len());
    for path in paths {
        let value = path.to_str()?;
        if value.contains(['"', '\r', '\n', '\0']) {
            return None;
        }
        fields.push(format!("\"{value}\""));
    }
    let text = fields.join(" ");
    (!text.is_empty() && text.encode_utf16().count() < 32_767).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_selection_keeps_local_files_and_quotes_each_path() {
        let files = file_paths(vec![
            (PathBuf::from(r"C:\图稿\包装 01.png"), false),
            (PathBuf::from(r"C:\图稿"), true),
            (PathBuf::from(r"relative.png"), false),
            (PathBuf::from(r"D:\稿件\成品.cdr"), false),
        ]);
        assert_eq!(
            dialog_text(&files).as_deref(),
            Some(r#""C:\图稿\包装 01.png" "D:\稿件\成品.cdr""#),
        );
        assert_eq!(dialog_text(&[]), None);
        assert_eq!(dialog_text(&[PathBuf::from("bad\"file")]), None);
    }
}
