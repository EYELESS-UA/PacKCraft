//! Dragging files *out* of the window into Explorer, the desktop or other apps.
//!
//! Windows: OLE drag-and-drop through the shell (`SHDoDragDrop`) with a shell data
//! object, so Explorer gets real file items (icons, drag image, copy/move/link).
//! Archive entries do not exist on disk yet: the caller creates placeholders in a
//! temporary folder and passes a `prepare` callback that extracts the real data.
//! It runs at the moment the mouse button is released over a drop target (the same
//! trick 7-Zip uses), before the target receives the drop.

#[cfg(not(windows))]
use std::path::PathBuf;

pub struct DragResult {
    /// The data was dropped on a target (with an "optimized move" Explorer moves the
    /// files itself and the reported effect is `None`, so check this instead).
    pub dropped: bool,
    /// Error raised by `prepare` (the drop was cancelled).
    pub error: Option<String>,
}

pub type Prepare = Box<dyn FnOnce() -> Result<(), String>>;

/// Whether dragging out is available on this platform.
pub const SUPPORTED: bool = cfg!(windows);

#[cfg(not(windows))]
pub fn run(_files: &[PathBuf], _allow_move: bool, _prepare: Option<Prepare>) -> Result<DragResult, String> {
    Err(tr!(
        "Перетягування файлів з програми поки підтримується лише у Windows.",
        "Dragging files out of the program is currently supported only on Windows.",
    )
    .into())
}

#[cfg(windows)]
pub use imp::run;

#[cfg(windows)]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use windows::Win32::Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM, POINT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{
        DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropSource,
        IDropSource_Impl, OleInitialize,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFindLastID, ILFree, SHCreateDataObject, SHDoDragDrop};
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetCursorPos, IDC_WAIT, LoadCursorW, PostMessageW, SetCursor, WM_LBUTTONUP, WM_MOUSEMOVE,
        WindowFromPoint,
    };
    use windows::core::{AsImpl, BOOL, HRESULT, PCWSTR, implement};

    use super::{DragResult, Prepare};

    #[implement(IDropSource)]
    struct DropSource {
        own_window: HWND,
        /// Effect the current target reported on the last feedback call.
        last_effect: Cell<DROPEFFECT>,
        prepare: RefCell<Option<Prepare>>,
        error: RefCell<Option<String>>,
        dropped: Cell<bool>,
    }

    impl DropSource {
        fn over_own_window(&self) -> bool {
            if self.own_window.is_invalid() {
                return false;
            }
            let mut pt = POINT::default();
            // SAFETY: plain Win32 calls with valid out-pointers.
            unsafe {
                if GetCursorPos(&mut pt).is_err() {
                    return false;
                }
                GetAncestor(WindowFromPoint(pt), GA_ROOT) == self.own_window
            }
        }
    }

    impl IDropSource_Impl for DropSource_Impl {
        fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            if escape.as_bool() {
                return DRAGDROP_S_CANCEL;
            }
            if keys.0 & MK_LBUTTON.0 != 0 {
                return HRESULT(0); // S_OK: keep dragging
            }
            // Button released: drop, unless there is no target or it is our own window
            // (dropping back into the list would re-add the same files).
            if self.last_effect.get() == DROPEFFECT_NONE || self.over_own_window() {
                return DRAGDROP_S_CANCEL;
            }
            if let Some(prepare) = self.prepare.borrow_mut().take() {
                // SAFETY: loading a system cursor; a null module is valid for IDC_*.
                unsafe {
                    if let Ok(c) = LoadCursorW(None, IDC_WAIT) {
                        SetCursor(Some(c));
                    }
                }
                if let Err(e) = prepare() {
                    *self.error.borrow_mut() = Some(e);
                    return DRAGDROP_S_CANCEL;
                }
            }
            self.dropped.set(true);
            DRAGDROP_S_DROP
        }

        fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
            self.last_effect.set(effect);
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    /// Owned absolute PIDL.
    struct Pidl(*mut ITEMIDLIST);

    impl Pidl {
        fn from_path(path: &Path) -> Result<Pidl, String> {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call.
            let p = unsafe { ILCreateFromPathW(PCWSTR(wide.as_ptr())) };
            if p.is_null() {
                Err(trf!("Не вдалося отримати об'єкт оболонки для {}", "Could not get a shell object for {}", path.display()))
            } else {
                Ok(Pidl(p))
            }
        }
    }

    impl Drop for Pidl {
        fn drop(&mut self) {
            // SAFETY: the pointer came from ILCreateFromPathW and is freed once.
            unsafe { ILFree(Some(self.0)) };
        }
    }

    /// Start a modal drag of `files` (must exist and share one parent folder).
    /// Call it while the left mouse button is held down.
    pub fn run(files: &[PathBuf], allow_move: bool, prepare: Option<Prepare>) -> Result<DragResult, String> {
        let parent = files
            .first()
            .and_then(|p| p.parent())
            .ok_or_else(|| tr!("Немає файлів для перетягування", "No files to drag").to_owned())?
            .to_path_buf();
        if files.iter().any(|p| p.parent() != Some(parent.as_path())) {
            return Err(tr!(
                "Перетягувати можна лише файли з однієї папки",
                "Only files from the same folder can be dragged",
            )
            .into());
        }
        // SAFETY: OLE is (re)initialised on the UI thread; repeated calls are ref-counted.
        let _ = unsafe { OleInitialize(None) };

        let folder = Pidl::from_path(&parent)?;
        let items = files.iter().map(|p| Pidl::from_path(p)).collect::<Result<Vec<_>, _>>()?;
        // SAFETY: each PIDL is valid; ILFindLastID returns a pointer into it (child id).
        let children: Vec<*const ITEMIDLIST> = items.iter().map(|p| unsafe { ILFindLastID(p.0) } as *const _).collect();
        // SAFETY: all PIDLs stay alive until after the call (SHCreateDataObject copies them).
        let data: IDataObject = unsafe { SHCreateDataObject(Some(folder.0), Some(&children), None::<&IDataObject>) }
            .map_err(|e| trf!("Не вдалося підготувати перетягування: {e}", "Could not prepare the drag operation: {e}"))?;

        // SAFETY: called on the UI thread that owns the window.
        let own_window = unsafe { GetActiveWindow() };
        let source: IDropSource = DropSource {
            own_window,
            last_effect: Cell::new(DROPEFFECT_NONE),
            prepare: RefCell::new(prepare),
            error: RefCell::new(None),
            dropped: Cell::new(false),
        }
        .into();
        let mut allowed = DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0;
        if allow_move {
            allowed |= DROPEFFECT_MOVE.0;
        }
        let window = (!own_window.is_invalid()).then_some(own_window);
        // SAFETY: modal OLE loop; `data` and `source` are valid COM objects.
        let result = unsafe { SHDoDragDrop(window, &data, &source, DROPEFFECT(allowed)) };

        // The button-up was swallowed by the OLE loop: tell the window it happened,
        // otherwise the UI keeps thinking the row is still being dragged. The cursor
        // is usually outside the window by now and egui ignores a button event without
        // a pointer position, so a mouse-move with the same coordinates goes first.
        if let Some(hwnd) = window {
            let mut pt = POINT::default();
            // SAFETY: plain Win32 calls with valid pointers.
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(hwnd, &mut pt);
                let lparam = LPARAM(((pt.y as u16 as isize) << 16) | (pt.x as u16 as isize));
                let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), lparam);
                let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), lparam);
            }
        }

        // SAFETY: `source` was created from `DropSource` above.
        let imp: &DropSource = unsafe { source.as_impl() };
        let error = imp.error.borrow_mut().take();
        let dropped = imp.dropped.get() && error.is_none();
        result.map_err(|e| trf!("Помилка перетягування: {e}", "Drag-and-drop error: {e}"))?;
        drop(items);
        Ok(DragResult { dropped, error })
    }
}

