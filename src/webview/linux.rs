//! The email's web view on Linux: WebKitGTK through wry, with what wry does not offer done
//! through WebKitGTK and GDK themselves. See `super` for what every platform's view must do.
//!
//! The view is an X11 window inside GPUI's (`gtk_loop::Parent`), so the Mac's means are
//! matched with a window's, as on Windows:
//! - What of the email shows (the column, short of the sidebar, around a hole for what the
//!   app draws on top) is the view window's shape (`shape::set`), for drawing and for clicks.
//!   Outside it the app shows and takes the clicks.
//! - The view is never taller than `TALLEST`: a taller email is shown through a view that
//!   tall, its page scrolled to the part on screen (`anchor_for`).
//! - Up and down scrolling over the email scrolls the conversation: the page hands it to the
//!   app (`PAGE_SCRIPT`, `wheel`), which gets it as GPUI's own scroll event.
//! - The page's own scripts never run: WebKit drops them as it reads the page
//!   (`enable-javascript-markup` off). Nimbra's run: the scroll hand-off and `dark_mail.js`,
//!   which works only in a page carrying this view's own mark (`mark`).
//! - GPUI and GTK may scale differently (GPUI follows Xft.dpi, GTK an integer scale), so the
//!   view is placed in X11 pixels and its page zoomed by the difference (`zoom_for_scales`).
//! - X11 moves the keyboard into the view only when asked: a click asks
//!   (`gtk_loop::give_keyboard`), and `blur` gives it back to GPUI's window.
//!
//! Every method ends with `gtk_loop::wake`, so GTK acts on it at once.

use std::cell::{Cell, RefCell};
use std::ffi::c_ulong;
use std::rc::Rc;

use gtk::prelude::*;
use webkit2gtk::{
    HitTestResultExt as _, NavigationType, PolicyDecisionType, PrintOperationExt as _,
    SettingsExt as _, SnapshotOptions, SnapshotRegion, WebViewExt as _,
};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{
    NewWindowResponse, Rect, WebView, WebViewBuilder, WebViewBuilderExtUnix as _,
    WebViewExtUnix as _,
};

use super::{
    Bounds, Navigation, anchor_for, dark_script, document_with, follow_link, head, mark,
    navigation, peeked, visible_part,
};
use crate::gtk_loop::{self, Parent, Waker, zoom_for_scales};

thread_local! {
    /// The view made last, while it lives: the next one shares its web process.
    static RELATED: RefCell<gtk::glib::WeakRef<webkit2gtk::WebView>> = RefCell::default();
}

/// What `snapshot` answers in.
pub const SNAPSHOT_FORMAT: image::ImageFormat = image::ImageFormat::Png;

/// The tallest the view is made (points): taller emails are shown through it, scrolled.
/// As tall as `mail_views` takes pictures of, so a picture is always of the whole email.
const TALLEST: f32 = 4000.;

const WHITE: wry::RGBA = (255, 255, 255, 255);

/// The page under a darkened email before it is recoloured: the app's dark surface, which
/// is what shows under a Mac's see-through view (`Theme::dark().surface`, as `dark_mail.js`).
fn dark_surface() -> wry::RGBA {
    let [r, g, b] = crate::theme::Theme::dark_surface();
    (r, g, b, 255)
}

/// The corner radius of a hole (points), as the Mac's.
const HOLE_RADIUS: f32 = 18.;

/// Nimbra's script in every page, before the mail: up and down scrolling goes to the app
/// (the email is as tall as its page, so it has nothing to scroll), sideways scrolling stays
/// with the email. Says how far and where; the app checks what it is told (`wheel`).
const PAGE_SCRIPT: &str = "(()=>{'use strict';const i=window.ipc;if(!i)return;\
const post=i.postMessage.bind(i);\
window.addEventListener('wheel',(e)=>{if(Math.abs(e.deltaY)<Math.abs(e.deltaX))return;\
e.preventDefault();post('wheel '+e.deltaY+' '+e.deltaMode+' '+e.clientX+' '+e.clientY);},\
{capture:true,passive:false});})();";

/// A scroll the page hands over (`PAGE_SCRIPT`): where the pointer is in the page (CSS
/// pixels) and how far to scroll (points, up positive, as GPUI has it). `None` for anything
/// else.
fn wheel_points(message: &str, zoom: f32) -> Option<((f32, f32), f32)> {
    let mut words = message.split(' ');
    if words.next() != Some("wheel") {
        return None;
    }
    let mut number = || -> Option<f32> {
        words
            .next()?
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())
    };
    let delta = number()?;
    let mode = number()?;
    let (x, y) = (number()?, number()?);
    if words.next().is_some() {
        return None;
    }
    let points = match mode as u32 {
        // CSS pixels (at the page's zoom), lines, pages.
        0 if mode == 0. => delta * zoom,
        1 if mode == 1. => delta * 40.,
        2 if mode == 2. => delta * 400.,
        _ => return None,
    };
    (points != 0.).then(|| ((x, y), -points.clamp(-100_000., 100_000.)))
}

/// The view window's frame and shape, as last set (X11 pixels).
type Applied = (Px, Option<Px>, Option<Px>);
/// Left, top, right and bottom.
type Px = (i32, i32, i32, i32);

pub struct HtmlView {
    /// Dropped in `drop`, with X errors ignored.
    view: std::mem::ManuallyDrop<WebView>,
    /// GPUI's window, which the view sits in.
    parent: c_ulong,
    /// GPUI's scale (X11 pixels per point), read when the view is made.
    scale: f32,
    /// Documents handed over that have not started loading (see `navigation`).
    loads: Rc<Cell<u32>>,
    /// The account of the mail shown, for the `mailto:` links in it.
    account: Rc<RefCell<Option<String>>>,
    /// Whether the keyboard is in the view (GTK says when it comes and goes).
    keyboard: Rc<Cell<bool>>,
    /// The zoom last asked for (`set_zoom`), shared with the scroll handler.
    zoom: Rc<Cell<f32>>,
    /// Where the view is (window points), for the scroll handler to say where the pointer is.
    frame: Rc<Cell<Bounds>>,
    /// This view's mark, for the pages it darkens (`mark`).
    mark: String,
    darkened: Cell<bool>,
    /// Whether the view is on screen (`set_visible`), so Ctrl+C goes to it only then.
    shown: Cell<bool>,
    /// Whether its column has put it in place (`place`). Until then it sits where wry
    /// made it, at the window's top-left corner, so it is not put on screen.
    placed: Cell<bool>,
    /// Whether the view window was last put on screen (`shown` and `placed`).
    mapped: Cell<Option<bool>>,
    /// The hole cut in it, and how far from the window's left edge the app draws over it
    /// (window points), with where it was last placed (full, clip), to place it again when
    /// either changes.
    hole: Cell<Option<Bounds>>,
    left: Cell<f32>,
    last: Cell<Option<(Bounds, Bounds)>>,
    /// How far down the email its page is scrolled (points; `anchor_for`).
    anchor: Cell<f32>,
    applied: Cell<Option<Applied>>,
}

impl HtmlView {
    /// Creates the (hidden) web view inside the app window, with `loaded` called each time
    /// a page has loaded (its images too).
    pub fn with_loaded(window: &gpui::Window, loaded: impl Fn() + 'static) -> Option<Self> {
        Self::with_events(window, loaded, || {}, |_| {})
    }

    /// As `with_loaded`, with `ended` called when the process drawing the page has gone:
    /// the view is blank from then on, until a page is loaded in it again. `hovered` gets
    /// the link under the pointer each time that changes.
    pub fn with_events(
        window: &gpui::Window,
        loaded: impl Fn() + 'static,
        ended: impl Fn() + 'static,
        hovered: impl Fn(Option<String>) + 'static,
    ) -> Option<Self> {
        let _wake = Waker;
        let parent = Parent::of(window)?;
        let host = window.window_handle();
        let mark = mark();
        let account = Rc::new(RefCell::new(None::<String>));
        let keyboard = Rc::new(Cell::new(false));
        let zoom = Rc::new(Cell::new(1f32));
        let frame = Rc::new(Cell::new((0., 0., 0., 0.)));
        let loads = Rc::new(Cell::new(0u32));
        // None of wry's navigation handlers, as they are not told whether it was a click:
        // `decide-policy` below is the only one. Nothing a mail points at is downloaded,
        // no pop-up opens, and the view does not take the keyboard when made.
        let builder = WebViewBuilder::new()
            .with_incognito(true)
            .with_devtools(false)
            .with_visible(false)
            .with_focused(false)
            .with_download_started_handler(|_, _| false)
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_initialization_script(PAGE_SCRIPT)
            .with_initialization_script(dark_script(&mark))
            .with_ipc_handler({
                let (zoom, frame) = (zoom.clone(), frame.clone());
                move |request| wheel(request.body(), zoom.get(), frame.get(), host)
            })
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, wry::PageLoadEvent::Finished) {
                    loaded();
                }
            });
        // In the process of a view already open, if any: one process draws every email.
        let builder = match RELATED.with(|related| related.borrow().upgrade()) {
            Some(related) => builder.with_related_view(related),
            None => builder,
        };
        let view = builder.build_as_child(&parent).ok()?;
        let webkit = view.webview();
        RELATED.with(|related| related.replace(webkit.downgrade()));
        // The mail's own scripts are dropped as the page is read; Nimbra's run. Nothing that
        // could reach out or keep data is on.
        let settings = webkit2gtk::WebViewExt::settings(&webkit)?;
        settings.set_enable_javascript_markup(false);
        settings.set_enable_webgl(false);
        settings.set_enable_webaudio(false);
        settings.set_enable_page_cache(false);
        settings.set_enable_html5_local_storage(false);
        settings.set_enable_html5_database(false);
        settings.set_allow_file_access_from_file_urls(false);
        settings.set_allow_universal_access_from_file_urls(false);
        settings.set_javascript_can_open_windows_automatically(false);
        // Without the check there is no view at all (the reader shows the mail instead).
        click::watch(&webkit, loads.clone(), account.clone(), host);
        webkit.connect_web_process_terminated(move |_, _| ended());
        webkit.connect_mouse_target_changed(move |_, hit, _| {
            hovered(peeked(hit.link_uri().as_deref()));
        });
        let (got, lost) = (keyboard.clone(), keyboard.clone());
        webkit.connect_focus_in_event(move |_, _| {
            got.set(true);
            gtk::glib::Propagation::Proceed
        });
        webkit.connect_focus_out_event(move |_, _| {
            lost.set(false);
            gtk::glib::Propagation::Proceed
        });
        webkit.connect_button_press_event(|webkit, _| {
            gtk_loop::give_keyboard(webkit);
            gtk::glib::Propagation::Proceed
        });
        let scale = window.scale_factor();
        webkit.set_zoom_level(zoom_for_scales(1., scale, webkit.scale_factor()));
        Some(Self {
            view: std::mem::ManuallyDrop::new(view),
            parent: parent.id(),
            scale,
            loads,
            account,
            keyboard,
            zoom,
            frame,
            mark,
            darkened: Cell::new(false),
            shown: Cell::new(false),
            placed: Cell::new(false),
            mapped: Cell::new(None),
            hole: Cell::new(None),
            left: Cell::new(0.),
            last: Cell::new(None),
            anchor: Cell::new(0.),
            applied: Cell::new(None),
        })
    }

    /// Leaves a rounded hole in the view (window points) where something of the app's
    /// own sits on top of the email, such as a floating reply: the app shows through it
    /// and clicks there reach the app. `None` closes it.
    pub fn set_hole(&self, hole: Option<Bounds>) {
        let _wake = Waker;
        if self.hole.replace(hole) != hole {
            self.place_again();
        }
    }

    /// Something of the app's own floats over the window from its left edge to `left`
    /// (window points; 0 for nothing), such as the hidden sidebar sliding in: the view is
    /// cut short of it, so the app shows there in full and takes the clicks. Only the
    /// shape moves, never the page, so the email is not laid out again.
    pub fn set_left(&self, left: f32) {
        let _wake = Waker;
        if (self.left.replace(left) - left).abs() >= 0.01 {
            self.place_again();
        }
    }

    fn place_again(&self) {
        if let Some((full, clip)) = self.last.get() {
            self.place(full, clip);
        }
    }

    /// Loads a mail of `account` (its id; `None` for a page that is not one).
    pub fn show(&self, body: &str, images: bool, account: Option<&str>) {
        self.account.replace(account.map(str::to_string));
        self.load(&document_with(
            body,
            images,
            &head(&self.mark, self.darkened.get()),
        ));
    }

    /// Loads a whole page made by the app as it is, with its own policy: the print
    /// page (`print::document`).
    pub fn show_page(&self, page: &str) {
        self.account.replace(None);
        self.load(page);
    }

    fn load(&self, html: &str) {
        let _wake = Waker;
        // A new page starts at its top.
        self.anchor.set(0.);
        self.applied.set(None);
        self.loads.set(self.loads.get() + 1);
        if self.view.load_html(html).is_err() {
            self.loads.set(self.loads.get().saturating_sub(1));
        }
        self.place_again();
    }

    /// Asks the print page whether it is ready (`print::READY`); `answer` gets what
    /// it says.
    pub fn when_ready(&self, answer: impl Fn(String) + Send + 'static) {
        let _wake = Waker;
        let _ = self
            .view
            .evaluate_script_with_callback(crate::print::READY, answer);
    }

    /// Position and size in window points, all of it shown.
    pub fn set_bounds(&self, x: f32, y: f32, width: f32, height: f32) {
        let _wake = Waker;
        self.apply((x, y, width, height), None, None);
    }

    /// Places the whole email at `full` (window points) and shows only the part of it
    /// inside `clip`, such as the scrolling column it is in: nothing outside `clip` is
    /// drawn or takes a click.
    pub fn place(&self, full: Bounds, clip: Bounds) {
        let _wake = Waker;
        self.last.set(Some((full, clip)));
        let seen = visible_part(full, clip, self.left.get());
        let height = full.3.clamp(1., TALLEST);
        let anchor = anchor_for(self.anchor.get(), seen, full, height);
        if (anchor - self.anchor.get()).abs() > 0.25 {
            self.anchor.set(anchor);
            self.scroll_to(anchor);
        }
        let frame = (full.0, full.1 + anchor, full.2, height);
        self.apply(frame, Some(seen), self.hole.get());
        // The first time it is in place: shown now if it was asked to be meanwhile.
        if !self.placed.replace(true) && self.shown.get() {
            self.set_visible(true);
        }
    }

    /// Scrolls the page to `anchor` points down the email (sideways it stays).
    fn scroll_to(&self, anchor: f32) {
        let css = anchor / self.zoom.get().max(0.01);
        let _ = self
            .view
            .evaluate_script(&format!("window.scrollTo(window.scrollX,{css})"));
    }

    /// Puts the view window at `frame` (window points) with only `seen` of it showing,
    /// less `hole`; all of it with `seen` `None`.
    fn apply(&self, frame: Bounds, seen: Option<Bounds>, hole: Option<Bounds>) {
        self.frame.set(frame);
        let scale = if self.scale > 0. { self.scale } else { 1. };
        let px = |v: f32| (v * scale).round() as i32;
        let (left, top) = (px(frame.0), px(frame.1));
        let at = (
            left,
            top,
            px(frame.0 + frame.2).max(left + 1),
            px(frame.1 + frame.3).max(top + 1),
        );
        let local = |b: Bounds| {
            (
                px(b.0) - left,
                px(b.1) - top,
                px(b.0 + b.2) - left,
                px(b.1 + b.3) - top,
            )
        };
        let seen = seen.map(local);
        let hole = hole.filter(|h| h.2 > 0. && h.3 > 0.).map(local);
        let state = (at, seen, hole);
        let before = self.applied.replace(Some(state));
        if before == Some(state) {
            return;
        }
        if before.map(|(at, _, _)| at) != Some(at) {
            let _ = self.view.set_bounds(Rect {
                position: PhysicalPosition::new(at.0, at.1).into(),
                size: PhysicalSize::new((at.2 - at.0) as u32, (at.3 - at.1) as u32).into(),
            });
            gtk_loop::fit(&self.view.webview(), at.2 - at.0, at.3 - at.1);
        }
        shape::set(
            &self.view.webview(),
            seen,
            hole,
            px(HOLE_RADIUS),
            at.2 - at.0,
            at.3 - at.1,
        );
    }

    /// Clear or as it is: only the Mac's web view can be drawn clear while it paints, to
    /// show the picture under it (`mail_views`). Here it always shows.
    pub fn set_opaque(&self, _opaque: bool) {}

    /// A picture of the page's top `height` points: only the Mac's web view makes one
    /// (the picture an email opens with at the next launch). Here none, so an email opens
    /// as it did before.
    pub fn snapshot_top(&self, _height: f32, answer: impl Fn(Option<Vec<u8>>) + 'static) {
        answer(None);
    }

    /// A picture of the whole email as it is drawn now (PNG), for `answer`; `None` when
    /// WebKit made none. The app draws it in the email's place while things move
    /// (`reading::email_frame`), as the app's drawing and the web view's reach the screen
    /// at different times. Only asked of emails no taller than the view (`TALLEST`).
    pub fn snapshot(&self, answer: impl Fn(Option<Vec<u8>>) + 'static) {
        let _wake = Waker;
        self.view.webview().snapshot(
            SnapshotRegion::Visible,
            SnapshotOptions::NONE,
            None::<&gtk::gio::Cancellable>,
            move |surface| {
                answer(surface.ok().and_then(|surface| png(&surface)));
            },
        );
    }

    /// Asks how tall the email is (points, at the current zoom); `answer` gets it once
    /// the page has worked it out.
    pub fn measure(&self, answer: impl Fn(f32) + Send + 'static) {
        let _wake = Waker;
        let zoom = self.zoom.get();
        let _ = self
            .view
            .evaluate_script_with_callback(super::MEASURE, move |result| {
                if let Some(height) = super::measured(&result, zoom) {
                    answer(height);
                }
            });
    }

    /// Whether the keyboard is in the email (it was clicked last), for Ctrl+C.
    pub fn focused(&self) -> bool {
        self.shown.get() && self.keyboard.get()
    }

    /// Sizes the email up or down with the mail text size (1 is as the sender made it).
    pub fn set_zoom(&self, zoom: f32) {
        let _wake = Waker;
        if self.zoom.replace(zoom) != zoom {
            let webkit = self.view.webview();
            webkit.set_zoom_level(zoom_for_scales(zoom, self.scale, webkit.scale_factor()));
        }
    }

    /// Gives the keyboard back to the app's own view. A click in the email gives it to
    /// the web view, and hiding the view (a panel opening over it) does not take it back.
    pub fn blur(&self) {
        let _wake = Waker;
        if self.keyboard.get() {
            gtk_loop::focus_window(self.parent, &self.view.webview());
        }
    }

    pub fn set_visible(&self, visible: bool) {
        let _wake = Waker;
        if !visible && self.keyboard.get() {
            self.blur();
        }
        self.shown.set(visible);
        let show = visible && self.placed.get();
        // Asked on every frame (`mail_views::sync`): the window is mapped and laid out again
        // only when that changes.
        if self.mapped.replace(Some(show)) == Some(show) {
            return;
        }
        let _ = self.view.set_visible(show);
        // Shown, GTK lays it out again: at the size it was given.
        if let Some(((left, top, right, bottom), _, _)) = self.applied.get().filter(|_| show) {
            gtk_loop::fit(&self.view.webview(), right - left, bottom - top);
        }
    }

    /// Ctrl+C: copies what is selected in the email, as WebKit does itself (text with its
    /// formatting). Typed in the email, the key goes to WebKit directly; this is for the
    /// app's own copy while the email has the keyboard. False when it isn't on screen.
    pub fn copy(&self) -> bool {
        let _wake = Waker;
        if !self.shown.get() {
            return false;
        }
        self.view.webview().execute_editing_command("Copy");
        true
    }

    /// Opens the system print dialog for what the view shows; the page sets the paper's
    /// margins itself (`print::document`).
    pub fn print(&self) {
        let _wake = Waker;
        let webkit = self.view.webview();
        let operation = webkit2gtk::PrintOperation::new(&webkit);
        let window = webkit
            .toplevel()
            .and_then(|w| w.downcast::<gtk::Window>().ok());
        operation.run_dialog(window.as_ref());
    }

    /// Makes the page see a light or dark colour scheme, following the app's theme rather
    /// than the system's. Emails that ship dark-mode styles then use them; with `darken`,
    /// light emails get a dark page too. Takes effect at the next `show`.
    pub fn set_dark(&self, dark: bool, darken: bool) {
        let _wake = Waker;
        let darkened = dark && darken;
        self.darkened.set(darkened);
        let _ = self
            .view
            .set_background_color(if darkened { dark_surface() } else { WHITE });
        // WebKitGTK answers `prefers-color-scheme` from GTK's dark preference, which only
        // its own web views read.
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_application_prefer_dark_theme(dark);
        }
    }
}

impl Drop for HtmlView {
    fn drop(&mut self) {
        let _wake = Waker;
        // A view dropped while it has the keyboard would keep it.
        if self.keyboard.get() {
            self.blur();
        }
        // Its window may have gone first (a message window closed), taking the view's X
        // window with it: destroying that again must not end the app.
        // SAFETY: dropped once, here, and never used again.
        crate::gtk_loop::ignoring_x_errors(|| unsafe {
            std::mem::ManuallyDrop::drop(&mut self.view)
        });
    }
}

/// A cairo surface as PNG bytes.
fn png(surface: &gtk::cairo::Surface) -> Option<Vec<u8>> {
    let image = gtk::cairo::ImageSurface::try_from(surface.clone()).ok()?;
    let mut out = Vec::new();
    image.write_to_png(&mut out).ok()?;
    (!out.is_empty()).then_some(out)
}

/// The page's scrolling (`PAGE_SCRIPT`), handed to the app's window `host` as the wheel
/// turning where the pointer is, so what is under it scrolls as anywhere else in the app.
fn wheel(message: &str, zoom: f32, frame: Bounds, host: gpui::AnyWindowHandle) {
    let Some(((x, y), delta)) = wheel_points(message, zoom) else {
        return;
    };
    let position = gpui::point(gpui::px(frame.0 + x * zoom), gpui::px(frame.1 + y * zoom));
    gtk_loop::scroll(host, position, gpui::point(gpui::px(0.), gpui::px(delta)));
}

/// What of the view window shows and takes clicks.
mod shape {
    use gtk::cairo::{RectangleInt, Region};
    use gtk::prelude::*;

    use super::Px;

    /// Only `seen` (the window's own pixels), less a hole with rounded corners of `radius`;
    /// all of the window (`width` by `height`) with `seen` `None`.
    pub(super) fn set(
        webview: &webkit2gtk::WebView,
        seen: Option<Px>,
        hole: Option<Px>,
        radius: i32,
        width: i32,
        height: i32,
    ) {
        let Some(window) = webview
            .toplevel()
            .and_then(|toplevel| WidgetExt::window(&toplevel))
        else {
            return;
        };
        let (left, top, right, bottom) = seen.unwrap_or((0, 0, width, height));
        let shown = Region::create_rectangle(&RectangleInt::new(
            left,
            top,
            (right - left).max(0),
            (bottom - top).max(0),
        ));
        if let Some(hole) = hole {
            for band in rounded(hole, radius) {
                let _ = shown.subtract_rectangle(&band);
            }
        }
        // On the X window itself: GDK leaves a foreign window's drawn shape alone (wry's
        // view window is one), so through GDK only clicks went through the hole while the
        // email still drew over what the app put there (a floating reply, issue #373).
        if !on_x_window(&window, &shown) {
            window.shape_combine_region(Some(&shown), 0, 0);
            window.input_shape_combine_region(&shown, 0, 0);
        }
    }

    /// Sets `shown` as the X window's drawn and input shape, in its own pixels; false when
    /// it can't (no XFixes, or not an X window).
    fn on_x_window(window: &gtk::gdk::Window, shown: &Region) -> bool {
        use x11_dl::xfixes;
        use x11_dl::xlib::XRectangle;
        // The Shape extension's kinds.
        const BOUNDING: i32 = 0;
        const INPUT: i32 = 2;
        static XFIXES: std::sync::OnceLock<Option<xfixes::Xlib>> = std::sync::OnceLock::new();
        let Some(fixes) = XFIXES.get_or_init(|| xfixes::Xlib::open().ok()).as_ref() else {
            return false;
        };
        let Ok(x11) = window.clone().downcast::<gdkx11::X11Window>() else {
            return false;
        };
        let xid = x11.xid();
        let mut rects: Vec<XRectangle> = (0..shown.num_rectangles())
            .map(|i| {
                let r = shown.rectangle(i);
                XRectangle {
                    x: r.x() as i16,
                    y: r.y() as i16,
                    width: r.width().max(0) as u16,
                    height: r.height().max(0) as u16,
                }
            })
            .collect();
        crate::gtk_loop::with_xlib(|xlib, display| {
            // SAFETY: GDK's display and a window of it, alive while GTK is; the region is
            // made, used and destroyed here.
            unsafe {
                // XFixes answers version 2's requests only once the client has said it
                // knows them.
                static VERSIONED: std::sync::Once = std::sync::Once::new();
                VERSIONED.call_once(|| {
                    let (mut major, minor) = (5, 0);
                    (fixes.XFixesQueryVersion)(display, &mut major, &minor);
                });
                let region =
                    (fixes.XFixesCreateRegion)(display, rects.as_mut_ptr(), rects.len() as i32);
                (fixes.XFixesSetWindowShapeRegion)(display, xid, BOUNDING, 0, 0, region);
                (fixes.XFixesSetWindowShapeRegion)(display, xid, INPUT, 0, 0, region);
                (fixes.XFixesDestroyRegion)(display, region);
                (xlib.XFlush)(display);
            }
        })
        .is_some()
    }

    /// A rounded rectangle as rows of plain ones: one per pixel row along the corners, one
    /// for the straight middle.
    pub(super) fn rounded((left, top, right, bottom): Px, radius: i32) -> Vec<RectangleInt> {
        let (width, height) = (right - left, bottom - top);
        if width <= 0 || height <= 0 {
            return Vec::new();
        }
        let radius = radius.clamp(0, width.min(height) / 2);
        let inset = |row: i32| -> i32 {
            // How far in the edge is on pixel row `row` of a corner (0 is the outermost).
            let r = radius as f32;
            let dy = r - row as f32 - 0.5;
            (r - (r * r - dy * dy).max(0.).sqrt()).round() as i32
        };
        let mut rows = Vec::with_capacity(2 * radius as usize + 1);
        for row in 0..radius {
            let x = inset(row);
            rows.push(RectangleInt::new(left + x, top + row, width - 2 * x, 1));
            rows.push(RectangleInt::new(
                left + x,
                bottom - 1 - row,
                width - 2 * x,
                1,
            ));
        }
        rows.push(RectangleInt::new(
            left,
            top + radius,
            width,
            height - 2 * radius,
        ));
        rows
    }
}

/// WebKitGTK says whether a navigation was a click; wry does not pass that on. So this is
/// the view's only navigation handler. Each one is refused until shown to be a load of
/// ours.
mod click {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use gtk::prelude::*;
    use webkit2gtk::{
        NavigationPolicyDecision, NavigationPolicyDecisionExt as _, PolicyDecisionExt as _,
    };

    use super::{Navigation, NavigationType, PolicyDecisionType, follow_link, navigation};

    pub(super) fn watch(
        webview: &webkit2gtk::WebView,
        loads: Rc<Cell<u32>>,
        account: Rc<RefCell<Option<String>>>,
        window: gpui::AnyWindowHandle,
    ) {
        use webkit2gtk::WebViewExt as _;
        webview.connect_decide_policy(move |_, decision, kind| {
            let new_window = match kind {
                PolicyDecisionType::NavigationAction => false,
                PolicyDecisionType::NewWindowAction => true,
                // Responses: what is loaded is ours, or was refused here.
                _ => return false,
            };
            let action = decision
                .downcast_ref::<NavigationPolicyDecision>()
                .and_then(|decision| decision.navigation_action());
            let Some(mut action) = action else {
                decision.ignore();
                return true;
            };
            let link = action
                .request()
                .and_then(|request| webkit2gtk::URIRequestExt::uri(&request))
                .map(|uri| uri.to_string())
                .unwrap_or_default();
            let clicked = action.navigation_type() == NavigationType::LinkClicked
                && action.is_user_gesture()
                && !action.is_redirect();
            // Only about:blank, as WebKitGTK starts each document Nimbra hands it, may be one
            // of ours; never a data: URL, which a mail's refresh could point at.
            let due = if !new_window && link == "about:blank" {
                loads.get()
            } else {
                0
            };
            match navigation(&link, clicked, due) {
                Navigation::Load => {
                    loads.set(loads.get().saturating_sub(1));
                    decision.use_();
                }
                Navigation::Open => {
                    decision.ignore();
                    follow_link(&link, account.borrow().clone(), window);
                }
                Navigation::Stop => decision.ignore(),
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_scroll_becomes_points() {
        // Down 100 CSS pixels at zoom 1, with the pointer 10, 20 into the page.
        assert_eq!(
            wheel_points("wheel 100 0 10 20", 1.),
            Some(((10., 20.), -100.))
        );
        assert_eq!(wheel_points("wheel -50 0 0 0", 2.), Some(((0., 0.), 100.)));
        // Lines and pages.
        assert_eq!(wheel_points("wheel 3 1 0 0", 1.), Some(((0., 0.), -120.)));
        assert_eq!(wheel_points("wheel 1 2 0 0", 1.), Some(((0., 0.), -400.)));
        for message in [
            "wheel 0 0 0 0",
            "wheel NaN 0 0 0",
            "wheel inf 0 0 0",
            "wheel 1 3 0 0",
            "wheel 1 0.5 0 0",
            "wheel 1 0 0",
            "wheel 1 0 0 0 0",
            "scroll 1 0 0 0",
            "",
        ] {
            assert_eq!(wheel_points(message, 1.), None, "{message}");
        }
        // Huge ones are held.
        assert_eq!(
            wheel_points("wheel -1e12 0 0 0", 1.),
            Some(((0., 0.), 100_000.))
        );
    }

    #[test]
    fn a_hole_has_rounded_corners() {
        let rows = shape::rounded((10, 20, 110, 70), 8);
        // A row per corner line, top and bottom, and the middle.
        assert_eq!(rows.len(), 2 * 8 + 1);
        let top = rows[0];
        assert_eq!((top.y(), top.height()), (20, 1));
        assert!(top.x() > 10 && top.x() + top.width() < 110);
        let middle = rows.last().unwrap();
        assert_eq!(
            (middle.x(), middle.y(), middle.width(), middle.height()),
            (10, 28, 100, 34)
        );
        // Every row inside the hole.
        assert!(
            rows.iter()
                .all(|r| r.x() >= 10 && r.x() + r.width() <= 110 && r.y() >= 20)
        );
        assert!(shape::rounded((0, 0, 0, 10), 8).is_empty());
    }
}
