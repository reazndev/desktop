//! GTK inside GPUI, on Linux: the email's web view and the message editor are WebKitGTK
//! views, and GTK needs its own event loop running for them to draw, load and take input.
//! GPUI runs its own loop, so GTK's is driven from it, one round at a time:
//!
//! - On the main thread, GLib says which files it waits on and for how long (`prepare`).
//! - A helper thread waits on those files (`poll`), so nothing spins while the app is idle:
//!   with nothing to do, both loops sleep.
//! - When a file is ready or the time is up, the main thread lets GLib run what is due
//!   (`check`, `dispatch`) and starts the next round.
//!
//! GLib wakes the helper itself when work comes in from another thread. Work the app adds on
//! the main thread (a page to load, a view to move) does not, so every call into a web view
//! ends with `wake`.
//!
//! GPUI draws through X11 on Linux, so GTK is held to X11 too: a web view is an X11 window
//! inside GPUI's (`Parent`).

use std::cell::{Cell, RefCell};
use std::ffi::c_ulong;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::task::{Context, Poll};

use futures::StreamExt as _;
use futures::channel::{mpsc as async_mpsc, oneshot};
use gtk::glib::ffi as glib;
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, WindowHandle, XlibWindowHandle,
};

thread_local! {
    static RUNNING: Cell<bool> = const { Cell::new(false) };
    static SCROLLS: RefCell<Option<async_mpsc::UnboundedSender<Scroll>>> =
        const { RefCell::new(None) };
}

/// Starts GTK and its loop. Main thread, once, when the app has launched. Without a display
/// GTK can use (or with GTK missing), web views are not made and the app keeps its own reader
/// and plain-text editor.
pub fn install(cx: &mut gpui::App) {
    if RUNNING.get() {
        return;
    }
    // GTK's windows are X11 ones, inside GPUI's. Set here rather than with GDK_BACKEND, which
    // the browser a link opens in would inherit.
    gtk::gdk::set_allowed_backends("x11");
    if let Err(error) = gtk::init() {
        eprintln!("nimbra: GTK did not start ({error}); emails show in Nimbra's own reader");
        return;
    }
    // SAFETY: the default context, taken by the main thread for good: only this thread runs
    // GLib's work from here on.
    let context = unsafe { glib::g_main_context_default() };
    if unsafe { glib::g_main_context_acquire(context) } == glib::GFALSE {
        eprintln!("nimbra: GLib's main context is taken; emails show in Nimbra's own reader");
        return;
    }
    RUNNING.set(true);
    let poller = Poller::start();
    cx.spawn(async move |_| {
        let mut fds = Vec::new();
        loop {
            round(&poller, &mut fds).await;
        }
    })
    .detach();
    // Scrolling the page hands over (`scroll`), turned into GPUI's own scroll events.
    let (scrolls, mut received) = async_mpsc::unbounded::<Scroll>();
    SCROLLS.with(|cell| cell.replace(Some(scrolls)));
    cx.spawn(async move |cx| {
        while let Some(scroll) = received.next().await {
            let _ = scroll.window.update(cx, |_, window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                        position: scroll.position,
                        delta: gpui::ScrollDelta::Pixels(scroll.delta),
                        modifiers: window.modifiers(),
                        touch_phase: gpui::TouchPhase::Moved,
                        source: gpui::ScrollSource::Pointer,
                    }),
                    cx,
                );
            });
        }
    })
    .detach();
}

/// Whether GTK is running, so web views can be made.
pub fn running() -> bool {
    RUNNING.get()
}

/// Wakes GTK's loop for work the app has just given it on the main thread. Cheap, and safe
/// to call at any time.
pub fn wake() {
    if RUNNING.get() {
        // SAFETY: wakes the default context; GLib allows it from any thread.
        unsafe { glib::g_main_context_wakeup(glib::g_main_context_default()) };
    }
}

/// Calls `wake` when dropped: the first line of every method that calls into a web view.
pub struct Waker;

impl Drop for Waker {
    fn drop(&mut self) {
        wake();
    }
}

/// A scroll the web view's page hands to the app.
struct Scroll {
    window: gpui::AnyWindowHandle,
    position: gpui::Point<gpui::Pixels>,
    delta: gpui::Point<gpui::Pixels>,
}

/// Scrolls what is under `position` (window points) in `window` by `delta` (points; up and
/// left are positive, as GPUI has them), as if the wheel had turned there. Delivered soon,
/// from GPUI's loop, never inside a call into GTK.
pub fn scroll(
    window: gpui::AnyWindowHandle,
    position: gpui::Point<gpui::Pixels>,
    delta: gpui::Point<gpui::Pixels>,
) {
    SCROLLS.with(|cell| {
        if let Some(scrolls) = cell.borrow().as_ref() {
            let _ = scrolls.unbounded_send(Scroll {
                window,
                position,
                delta,
            });
        }
    });
}

/// One round of GLib's loop: prepare, wait (on the helper thread, or not at all when work is
/// due now), then run what is ready.
async fn round(poller: &Poller, fds: &mut Vec<glib::GPollFD>) {
    // SAFETY: the main thread, which owns the default context (`install`); `fds` is sized to
    // what `g_main_context_query` asks for before it writes.
    let (priority, timeout) = unsafe {
        let context = glib::g_main_context_default();
        let mut priority = 0;
        let ready = glib::g_main_context_prepare(context, &mut priority) != glib::GFALSE;
        let mut timeout = -1;
        loop {
            if fds.len() < 16 {
                fds.resize(16, empty_fd());
            }
            let wanted = glib::g_main_context_query(
                context,
                priority,
                &mut timeout,
                fds.as_mut_ptr(),
                fds.len() as i32,
            )
            .max(0) as usize;
            if wanted <= fds.len() {
                fds.truncate(wanted);
                break;
            }
            fds.resize(wanted, empty_fd());
        }
        (priority, if ready { 0 } else { timeout })
    };
    let mut waiting: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: fd.fd,
            events: fd.events as libc::c_short,
            revents: 0,
        })
        .collect();
    if timeout == 0 {
        // Something is due now: look without waiting, and let GPUI's other work run first.
        // SAFETY: a valid array of `waiting.len()` pollfd structs.
        unsafe { libc::poll(waiting.as_mut_ptr(), waiting.len() as libc::nfds_t, 0) };
        YieldNow(false).await;
    } else {
        waiting = poller.poll(waiting, timeout).await;
    }
    for (fd, polled) in fds.iter_mut().zip(&waiting) {
        fd.revents = polled.revents as u16;
    }
    // SAFETY: as above; `fds` holds what the query gave, with the answers filled in.
    let ready = unsafe {
        glib::g_main_context_check(
            glib::g_main_context_default(),
            priority,
            fds.as_mut_ptr(),
            fds.len() as i32,
        ) != glib::GFALSE
    };
    if ready {
        // GTK's windows are inside GPUI's, which may be gone, or going, by the time GTK
        // acts on an event for one: a web view dropped as its composer moves to a window of
        // its own, say. What GTK runs then may ask X about a window that no longer exists,
        // such as Ubuntu's event sounds module (libcanberra, loaded into every GTK app
        // while GNOME's event sounds are on) asking for the properties of the view's
        // window. GDK ends the app on such an X error: here it is ignored instead.
        // SAFETY: as above.
        ignoring_x_errors(|| unsafe {
            glib::g_main_context_dispatch(glib::g_main_context_default())
        });
    }
}

fn empty_fd() -> glib::GPollFD {
    glib::GPollFD {
        fd: -1,
        events: 0,
        revents: 0,
    }
}

/// The helper thread that waits on GLib's files.
struct Poller {
    requests: mpsc::Sender<(Vec<libc::pollfd>, i32, oneshot::Sender<Vec<libc::pollfd>>)>,
}

impl Poller {
    fn start() -> Self {
        let (requests, received) =
            mpsc::channel::<(Vec<libc::pollfd>, i32, oneshot::Sender<Vec<libc::pollfd>>)>();
        std::thread::Builder::new()
            .name("gtk-poll".into())
            .spawn(move || {
                while let Ok((mut fds, timeout, answer)) = received.recv() {
                    // SAFETY: a valid array of `fds.len()` pollfd structs, owned here.
                    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
                    let _ = answer.send(fds);
                }
            })
            .expect("the GTK poll thread should start");
        Self { requests }
    }

    /// `fds` with their answers, once one is ready or `timeout` milliseconds have passed (-1:
    /// no limit).
    async fn poll(&self, fds: Vec<libc::pollfd>, timeout: i32) -> Vec<libc::pollfd> {
        let (answer, answered) = oneshot::channel();
        let empty: Vec<libc::pollfd> = Vec::new();
        if self.requests.send((fds, timeout, answer)).is_err() {
            return empty;
        }
        answered.await.unwrap_or(empty)
    }
}

/// Returns pending once, so the executor runs what else is waiting before this goes on.
struct YieldNow(bool);

impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// GPUI's window as the X11 window a web view goes into. GPUI names its windows with an XCB
/// handle; wry takes an Xlib one, which is the same window id.
pub struct Parent {
    window: c_ulong,
}

impl Parent {
    pub fn of(window: &gpui::Window) -> Option<Self> {
        if !running() {
            return None;
        }
        let window = match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            RawWindowHandle::Xcb(handle) => c_ulong::from(handle.window.get()),
            RawWindowHandle::Xlib(handle) => handle.window,
            _ => return None,
        };
        Some(Self { window })
    }

    /// The X11 window id.
    pub fn id(&self) -> c_ulong {
        self.window
    }
}

impl HasWindowHandle for Parent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        // SAFETY: GPUI's window, which outlives the web views made in it (they are dropped
        // with the views that own them, before the window closes).
        Ok(unsafe {
            WindowHandle::borrow_raw(RawWindowHandle::Xlib(XlibWindowHandle::new(self.window)))
        })
    }
}

/// The page's zoom for a web view to draw at `zoom` (1 is as made): WebKit already draws at
/// GTK's integer `gtk_scale`, and GPUI's window at `gpui_scale` (from Xft.dpi, which may be
/// 1.5), so the rest is the page's zoom.
pub fn zoom_for_scales(zoom: f32, gpui_scale: f32, gtk_scale: i32) -> f64 {
    let gtk_scale = gtk_scale.max(1) as f32;
    let gpui_scale = if gpui_scale > 0. { gpui_scale } else { 1. };
    f64::from(zoom * gpui_scale / gtk_scale)
}

/// Sizes `webview`'s GTK window to `width` by `height` X11 pixels. wry moves the X11 window,
/// but GTK lays the page out at its window's own idea of its size, which stays at its
/// default (200 by 200) unless told: a hidden view is not laid out when moved, and showing it
/// lays it out at that default.
pub fn fit(webview: &webkit2gtk::WebView, width: i32, height: i32) {
    use gtk::prelude::*;
    let Some(window) = webview
        .toplevel()
        .and_then(|toplevel| toplevel.downcast::<gtk::Window>().ok())
    else {
        return;
    };
    let scale = webview.scale_factor().max(1);
    let (width, height) = ((width / scale).max(1), (height / scale).max(1));
    window.set_default_size(width, height);
    window.resize(width, height);
    window.size_allocate(&gtk::Allocation::new(0, 0, width, height));
    keep_contents(&window);
}

/// No background for the view's X window: wry makes it black, so X wiped what a resize
/// uncovered to black, and GDK doesn't repaint a foreign window when X says so. The page
/// then showed black but for what it drew next, such as the line being typed in a
/// composer.
fn keep_contents(window: &gtk::Window) {
    use gtk::prelude::*;
    let Some(xid) = WidgetExt::window(window)
        .and_then(|window| window.downcast::<gdkx11::X11Window>().ok())
        .map(|window| window.xid())
    else {
        return;
    };
    // Its X window goes with GPUI's, which may already be gone.
    ignoring_x_errors(|| {
        with_xlib(|xlib, display| {
            // SAFETY: GDK's display and a window of it, alive while GTK is. 0 is None: keep
            // what is there.
            unsafe {
                (xlib.XSetWindowBackgroundPixmap)(display, xid, 0);
                (xlib.XFlush)(display);
            }
        })
    });
}

/// Gives the keyboard to `webview` (a click in it, or the app asking): X11 moves it into a
/// window inside another only when asked. A web view just made (a composer opened by Reply
/// all, say) is not on screen yet, and X11 refuses focus for a window that is not: it then
/// takes the keyboard as soon as GTK has mapped it, looked for every few milliseconds for at
/// most a second.
pub fn give_keyboard(webview: &webkit2gtk::WebView) {
    const EVERY: std::time::Duration = std::time::Duration::from_millis(20);
    const TRIES: u32 = 50;
    if focus_when_viewable(webview) {
        return;
    }
    let webview = webview.clone();
    let tries = Cell::new(0);
    gtk::glib::timeout_add_local(EVERY, move || {
        tries.set(tries.get() + 1);
        if focus_when_viewable(&webview) || tries.get() >= TRIES {
            gtk::glib::ControlFlow::Break
        } else {
            gtk::glib::ControlFlow::Continue
        }
    });
    wake();
}

/// Gives the keyboard to `webview` if it and its GTK window are on screen; whether it did.
fn focus_when_viewable(webview: &webkit2gtk::WebView) -> bool {
    use gtk::prelude::*;
    let Some(toplevel) = webview.toplevel() else {
        return true;
    };
    let viewable = |window: Option<gtk::gdk::Window>| window.is_some_and(|w| w.is_viewable());
    if !viewable(WidgetExt::window(&toplevel)) || !viewable(WidgetExt::window(webview)) {
        return false;
    }
    focus_toplevel(&toplevel, webview);
    true
}

/// Moves the keyboard to `webview`, and tells GTK its window has it.
///
/// - X11's focus goes to the web view's own window, inside the GTK window around it. Focus on
///   the outer window would reach the page only while the pointer is over the web view (X11
///   sends keys to the focus window's child under the pointer); elsewhere, as after Reply
///   all, GDK drops them.
/// - The GTK window sits inside GPUI's, so the window manager never makes it the active one,
///   and GTK keeps it inactive whatever X11 says: WebKit then draws no caret. A focus event
///   makes it active, then the web view takes GTK's focus, as a click in it does.
fn focus_toplevel(toplevel: &gtk::Widget, webview: &webkit2gtk::WebView) {
    use gtk::prelude::*;
    let Some(outer) = WidgetExt::window(toplevel) else {
        return;
    };
    let inner = WidgetExt::window(webview)
        .filter(|window| window.has_native())
        .unwrap_or_else(|| outer.clone());
    if let Ok(x11) = inner.downcast::<gdkx11::X11Window>() {
        set_input_focus(x11.xid());
    }
    send_focus_change(toplevel, &outer, true);
    webview.grab_focus();
}

/// Tells GTK the window `window` of `toplevel` gained or lost the keyboard: it is the
/// active window, or no longer.
fn send_focus_change(toplevel: &gtk::Widget, window: &gtk::gdk::Window, gained: bool) {
    // SAFETY: a focus event GDK makes, for this live window (it takes its own reference,
    // given up when the event is freed), handed to GTK on the main thread and then freed.
    unsafe {
        use gtk::glib::translate::ToGlibPtr;
        let event = gtk::gdk::ffi::gdk_event_new(gtk::gdk::ffi::GDK_FOCUS_CHANGE);
        let focus = &mut (*event).focus_change;
        focus.in_ = i16::from(gained);
        focus.send_event = 1;
        focus.window = window.to_glib_full();
        gtk::ffi::gtk_widget_send_focus_change(toplevel.to_glib_none().0, event);
        gtk::gdk::ffi::gdk_event_free(event);
    }
}

/// Gives the keyboard back to GPUI's window `parent` from `webview` inside it, and tells GTK
/// the web view's window lost it (X11 does not, for a window inside another): the page's
/// caret goes, and a click back in it is a new focus. Call only when the keyboard is in that
/// web view: never take it from another app.
pub fn focus_window(parent: c_ulong, webview: &webkit2gtk::WebView) {
    use gtk::prelude::*;
    set_input_focus(parent);
    if let Some(toplevel) = webview.toplevel()
        && let Some(window) = WidgetExt::window(&toplevel)
    {
        send_focus_change(&toplevel, &window, false);
    }
}

/// Runs `f` with X errors it causes ignored, rather than ending the app as GDK does with
/// an X error it did not expect. For a web view dropped after its window: X destroyed the
/// view's own window with it, and destroying it again is an error.
pub(crate) fn ignoring_x_errors<T>(f: impl FnOnce() -> T) -> T {
    let display = gtk::gdk::Display::default()
        .and_then(|display| gtk::prelude::Cast::downcast::<gdkx11::X11Display>(display).ok());
    if let Some(display) = &display {
        display.error_trap_push();
    }
    let result = f();
    if let Some(display) = &display {
        // Waits for the server's answer, so an error from `f` is caught here.
        display.error_trap_pop_ignored();
    }
    result
}

/// Moves X11's keyboard focus to `window` (one of this app's), if it is on screen. X11
/// answers focus for a window that is not viewable with BadMatch, which GDK's handler takes
/// as fatal and aborts the app: the request goes under GDK's error trap, so a window
/// unmapped meanwhile is passed over instead.
fn set_input_focus(window: c_ulong) {
    use x11_dl::xlib::{CurrentTime, IsViewable, RevertToParent, XWindowAttributes};
    let Some(gdk_display) = gtk::gdk::Display::default()
        .and_then(|display| gtk::prelude::Cast::downcast::<gdkx11::X11Display>(display).ok())
    else {
        return;
    };
    gdk_display.error_trap_push();
    with_xlib(|xlib, display| {
        // SAFETY: GDK's live X display and one of this app's window ids; the attributes are
        // a local the call fills in. Errors go to GDK's trap, pushed above.
        unsafe {
            let mut attributes: XWindowAttributes = std::mem::zeroed();
            let found = (xlib.XGetWindowAttributes)(display, window, &mut attributes);
            if found != 0 && attributes.map_state == IsViewable {
                (xlib.XSetInputFocus)(display, window, RevertToParent, CurrentTime);
            }
            (xlib.XSync)(display, 0);
        }
    });
    gdk_display.error_trap_pop_ignored();
}

/// Where the pointer is on the screen (X11 pixels), and whether a button is held down.
pub fn pointer() -> Option<(i32, i32, bool)> {
    use x11_dl::xlib::{Button1Mask, Button2Mask, Button3Mask};
    with_xlib(|xlib, display| {
        let (mut root, mut child) = (0, 0);
        let (mut x, mut y, mut wx, mut wy, mut mask) = (0, 0, 0, 0, 0);
        // SAFETY: GDK's live X display; every out-pointer is a local.
        let found = unsafe {
            let screen = (xlib.XDefaultRootWindow)(display);
            (xlib.XQueryPointer)(
                display, screen, &mut root, &mut child, &mut x, &mut y, &mut wx, &mut wy, &mut mask,
            )
        };
        let down = mask & (Button1Mask | Button2Mask | Button3Mask) != 0;
        (found != 0).then_some((x, y, down))
    })
    .flatten()
}

/// Where `window` is on the screen and how big: left, top, width, height, in X11 pixels.
pub fn frame(window: &gpui::Window) -> Option<(i32, i32, i32, i32)> {
    let id = Parent::of(window)?.id();
    with_xlib(|xlib, display| {
        let (mut root, mut child) = (0, 0);
        let (mut x, mut y, mut width, mut height, mut border, mut depth) = (0, 0, 0, 0, 0, 0);
        let (mut left, mut top) = (0, 0);
        // SAFETY: GDK's live X display and GPUI's live window id; out-pointers are locals.
        let found = unsafe {
            (xlib.XGetGeometry)(
                display,
                id,
                &mut root,
                &mut x,
                &mut y,
                &mut width,
                &mut height,
                &mut border,
                &mut depth,
            ) != 0
                && (xlib.XTranslateCoordinates)(
                    display, id, root, 0, 0, &mut left, &mut top, &mut child,
                ) != 0
        };
        found.then_some((left, top, width as i32, height as i32))
    })
    .flatten()
}

/// Runs `act` with Xlib and GDK's X display (the one GTK and the web views use).
pub(crate) fn with_xlib<T>(
    act: impl FnOnce(&x11_dl::xlib::Xlib, *mut x11_dl::xlib::Display) -> T,
) -> Option<T> {
    use x11_dl::xlib::Xlib;
    static XLIB: std::sync::OnceLock<Option<Xlib>> = std::sync::OnceLock::new();
    let xlib = XLIB.get_or_init(|| Xlib::open().ok()).as_ref()?;
    let display = gtk::gdk::Display::default()?;
    let display = gtk::prelude::Cast::downcast::<gdkx11::X11Display>(display).ok()?;
    // SAFETY: the display GDK opened, alive while GTK is.
    let display = unsafe {
        gdkx11::ffi::gdk_x11_display_get_xdisplay(
            gtk::glib::translate::ToGlibPtr::to_glib_none(&display).0,
        ) as *mut x11_dl::xlib::Display
    };
    Some(act(xlib, display))
}

#[cfg(test)]
mod tests {
    use super::zoom_for_scales;

    #[test]
    fn a_page_is_zoomed_by_what_gtk_does_not_scale() {
        assert_eq!(zoom_for_scales(1., 1., 1), 1.);
        // GPUI at 2 (Xft.dpi 192), GTK at 1: WebKit draws twice as large.
        assert_eq!(zoom_for_scales(1., 2., 1), 2.);
        // Both at 2: nothing more.
        assert_eq!(zoom_for_scales(1.25, 2., 2), 1.25);
        // 150%: GTK can only do 1.
        assert_eq!(zoom_for_scales(1., 1.5, 1), 1.5);
        // A scale GTK never says is held to 1.
        assert_eq!(zoom_for_scales(1., 1., 0), 1.);
    }
}
