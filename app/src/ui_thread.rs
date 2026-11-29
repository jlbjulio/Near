//! The UI thread: one Win32 message loop that owns every window, with `post` to run work on it from any thread
//! and `set_timer` for UI-thread timers.
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::atomic::{AtomicIsize, Ordering},
};
use windows::{
    Win32::{Foundation::*, System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*},
    core::w,
};

const WM_RUN: u32 = WM_APP + 0x3F0;
static WINDOW: AtomicIsize = AtomicIsize::new(0);

type Work = Box<dyn FnOnce() + Send>;
type Timer = Rc<RefCell<dyn FnMut()>>;

thread_local! {
    static TIMERS: RefCell<HashMap<usize, Timer>> = RefCell::new(HashMap::new());
    static NEXT_TIMER: RefCell<usize> = const { RefCell::new(1) };
}

/// Creates the dispatcher window. Call once, on the thread that will run `run`.
pub fn init() -> windows::core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("Near.UiThread"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("Near.UiThread"),
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )?;
        WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
    }
    Ok(())
}

/// Runs `f` on the UI thread, after the messages already queued. Any thread; dropped if the loop has ended.
pub fn post(f: impl FnOnce() + Send + 'static) {
    let work: Box<Work> = Box::new(Box::new(f));
    let raw = Box::into_raw(work);
    let hwnd = HWND(WINDOW.load(Ordering::SeqCst) as *mut _);
    unsafe {
        if hwnd.is_invalid() || PostMessageW(Some(hwnd), WM_RUN, WPARAM(0), LPARAM(raw as isize)).is_err() {
            drop(Box::from_raw(raw));
        }
    }
}

/// A repeating UI-thread timer; returns its id for `kill_timer`. UI thread only.
pub fn set_timer(interval_ms: u32, f: impl FnMut() + 'static) -> usize {
    let id = NEXT_TIMER.with(|n| {
        let mut n = n.borrow_mut();
        *n += 1;
        *n
    });
    TIMERS.with(|t| t.borrow_mut().insert(id, Rc::new(RefCell::new(f))));
    unsafe {
        SetTimer(Some(HWND(WINDOW.load(Ordering::SeqCst) as *mut _)), id, interval_ms, None);
    }
    id
}

/// Stops a timer from `set_timer`; unknown or already stopped ids are ignored. UI thread only.
pub fn kill_timer(id: usize) {
    unsafe {
        let _ = KillTimer(Some(HWND(WINDOW.load(Ordering::SeqCst) as *mut _)), id);
    }
    TIMERS.with(|t| t.borrow_mut().remove(&id));
}

/// The message loop; returns when `quit` is called.
pub fn run() {
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Ends `run`. UI thread only.
pub fn quit() {
    unsafe { PostQuitMessage(0) };
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_RUN => {
            let work = unsafe { Box::from_raw(lparam.0 as *mut Work) };
            work();
            LRESULT(0)
        }
        WM_TIMER => {
            // Cloned out of the map while it runs, so the callback may set or kill timers (itself included).
            if let Some(f) = TIMERS.with(|t| t.borrow().get(&wparam.0).cloned()) {
                (f.borrow_mut())();
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
