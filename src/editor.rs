//! The message editor: formatted text (bold, italic, lists, links, quotes) with real line
//! wrapping, in a system web view running our own page (`editor.html`).
//!
//! The page is the only script that runs: the Content-Security-Policy allows scripts with a
//! fresh random nonce only, so inline handlers in loaded or pasted markup never run.
//! Everything loaded or pasted is filtered down to plain formatting by the page itself.
//! Nothing remote loads, the view can never navigate, and messages back to the app are
//! checked here before they are used.

use std::path::PathBuf;

use futures::channel::mpsc::UnboundedSender;
use serde::Deserialize;

pub use nimbra_core::rich::text_to_html;

/// What the editor page tells the app.
#[derive(Debug)]
pub enum EditorEvent {
    /// The page has loaded and can take content.
    Ready,
    /// The content of composer `session`, as HTML and as plain text. `edited` is false for
    /// the copy sent right after loading.
    Content {
        session: u64,
        html: String,
        text: String,
        edited: bool,
    },
    /// The formatting at the cursor: bold, italic, underline, bullets, numbers.
    Format {
        session: u64,
        state: [bool; 5],
    },
    /// The loaded content has been drawn: the view can be shown without a blank frame.
    Painted,
    /// The editor got keyboard focus.
    Focused,
    /// Arrow up at the very start, or Shift-Tab (but in a nested list item, which it takes
    /// back out): go to the Subject field.
    Up,
    /// Tab outside a list, when `tab_leaves` asked for it: go to the next control.
    Down,
    /// Escape in the editor.
    Escape,
    /// ⌘↵, ⌘S or ⌘⇧F in the editor (or the keys Settings gives them), and ⇧⌘↵ (Send
    /// later's menu) and ⇧⌘A (Attach files).
    Send,
    SendLater,
    Attach,
    Save,
    ToggleFull,
    /// ⇧⌘V or ⌥⇧⌘V: paste the clipboard's text without formatting (`insert_plain`).
    PastePlain,
    /// Files dropped on the editor, to attach.
    Dropped(Vec<PathBuf>),
    /// The handle above the signature was clicked: `at` is the handle's bottom left in the
    /// view, where the menu of signatures goes.
    SignatureMenu {
        session: u64,
        at: (f32, f32),
    },
    /// The HTML source being edited (`EditorView::source`), as typed.
    Source {
        session: u64,
        text: String,
    },
    /// The signature as edited in this message (`signature::for_display`'s form, its
    /// pictures as the page shows them): it never changes the saved one.
    SignatureEdited {
        session: u64,
        html: String,
    },
    /// The pointer went onto one of the page's buttons (`true`) or off it: the app shows the
    /// pointing hand there, since on the Mac its window sets the cursor over the view too.
    Pointer(bool),
    /// GTK drew the page (Linux, diagnostics): the app draws a frame after it, as XWayland
    /// seems to show the view's drawing only with the app window's next frame.
    Drawn,
}

/// The largest message the page may send back (HTML of what the user wrote).
const MAX_MESSAGE: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Raw {
    Ready,
    Change {
        s: u64,
        html: String,
        text: String,
    },
    Loaded {
        s: u64,
        html: String,
        text: String,
    },
    State {
        s: u64,
        b: bool,
        i: bool,
        u: bool,
        ul: bool,
        ol: bool,
    },
    Painted,
    Focus,
    Key {
        k: String,
    },
    Sig {
        s: u64,
        x: f64,
        y: f64,
    },
    Source {
        s: u64,
        text: String,
    },
    Pointer {
        on: bool,
    },
    Sigedit {
        s: u64,
        html: String,
    },
}

/// Turns a message from the page into an event; anything unexpected is dropped.
fn parse(body: &str) -> Option<EditorEvent> {
    if body.len() > MAX_MESSAGE {
        return None;
    }
    Some(match serde_json::from_str::<Raw>(body).ok()? {
        Raw::Ready => EditorEvent::Ready,
        Raw::Change { s, html, text } => EditorEvent::Content {
            session: s,
            html,
            text,
            edited: true,
        },
        Raw::Loaded { s, html, text } => EditorEvent::Content {
            session: s,
            html,
            text,
            edited: false,
        },
        Raw::State { s, b, i, u, ul, ol } => EditorEvent::Format {
            session: s,
            state: [b, i, u, ul, ol],
        },
        Raw::Painted => EditorEvent::Painted,
        Raw::Focus => EditorEvent::Focused,
        Raw::Key { k } => match k.as_str() {
            "up" => EditorEvent::Up,
            "down" => EditorEvent::Down,
            "esc" => EditorEvent::Escape,
            "send" => EditorEvent::Send,
            "save" => EditorEvent::Save,
            "later" => EditorEvent::SendLater,
            "attach" => EditorEvent::Attach,
            "full" => EditorEvent::ToggleFull,
            "plain" => EditorEvent::PastePlain,
            _ => return None,
        },
        Raw::Sig { s, x, y } => {
            // A place in the view, which is never far from its origin.
            let place =
                |v: f64| (v.is_finite() && (0. ..=100_000.).contains(&v)).then_some(v as f32);
            EditorEvent::SignatureMenu {
                session: s,
                at: (place(x)?, place(y)?),
            }
        }
        Raw::Source { s, text } => EditorEvent::Source { session: s, text },
        Raw::Pointer { on } => EditorEvent::Pointer(on),
        Raw::Sigedit { s, html } => EditorEvent::SignatureEdited { session: s, html },
    })
}

/// `text` safe inside the page's HTML, as an element's text or an attribute's value.
fn html_escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// The editor page with a fresh nonce, the bundled fonts and its words in the language
/// shown.
fn page(nonce: &str) -> String {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    static REGULAR: &[u8] = include_bytes!("../assets/fonts/Geist-Regular.ttf");
    static BOLD: &[u8] = include_bytes!("../assets/fonts/Geist-SemiBold.ttf");
    // Filled in last, so nothing in a translation is taken for one of the page's own marks.
    let words = [
        ("__BODY_PLACEHOLDER__", t!("compose-body-placeholder")),
        (
            "__SOURCE_PLACEHOLDER__",
            t!("compose-editor-source-placeholder"),
        ),
        ("__SIGNATURE_TIP__", t!("compose-editor-signature-tip")),
        ("__SIGNATURE_ADD__", t!("compose-editor-signature-add")),
        (
            "__SIGNATURE_EDITED__",
            t!("compose-editor-signature-edited"),
        ),
        ("__QUOTE_TIP__", t!("compose-editor-quote-tip")),
        (
            "__LINK_PLACEHOLDER__",
            t!("compose-editor-link-placeholder"),
        ),
    ];
    let page = include_str!("editor.html")
        .replace("__NONCE__", nonce)
        .replace("__REGULAR__", &STANDARD.encode(REGULAR))
        .replace("__BOLD__", &STANDARD.encode(BOLD))
        .replace(
            "__MAC__",
            if cfg!(target_os = "macos") {
                "true"
            } else {
                "false"
            },
        );
    words.iter().fold(page, |page, (mark, text)| {
        page.replace(mark, &html_escaped(text))
    })
}

// The HTML part sent and a draft's signature: the engine's (both apps send the same).
pub use nimbra_core::composing::{
    draft_parts, message_html, message_html_quoting, split_signature,
};

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod platform {
    use super::{EditorEvent, UnboundedSender, page, parse};
    #[cfg(not(target_os = "linux"))]
    use wry::dpi::{LogicalPosition, LogicalSize};
    use wry::{DragDropEvent, NewWindowResponse, Rect, WebView, WebViewBuilder};

    /// On Linux, GTK acts on a call once its loop is woken (`gtk_loop`); elsewhere nothing.
    #[cfg(target_os = "linux")]
    use crate::gtk_loop::Waker;
    #[cfg(not(target_os = "linux"))]
    struct Waker;

    pub struct EditorView {
        /// Dropped in `drop`: on Linux, with X errors ignored.
        view: std::mem::ManuallyDrop<WebView>,
        /// GPUI's window and its scale (X11 pixels per point): the view is placed in pixels,
        /// and gives the keyboard back to that window (Linux).
        #[cfg(target_os = "linux")]
        parent: std::ffi::c_ulong,
        #[cfg(target_os = "linux")]
        scale: f32,
        /// Its size as last set, in X11 pixels.
        #[cfg(target_os = "linux")]
        size: std::cell::Cell<(i32, i32)>,
        /// Where it was last put, in X11 pixels: left, top, width, height.
        #[cfg(target_os = "linux")]
        placed: std::cell::Cell<Option<(i32, i32, i32, i32)>>,
        /// Whether it was last shown or hidden.
        #[cfg(target_os = "linux")]
        shown: std::cell::Cell<Option<bool>>,
    }

    impl Drop for EditorView {
        fn drop(&mut self) {
            let _wake = Waker;
            // Its window may have gone first (a message's own window closed), taking the
            // view's X window with it: destroying that again must not end the app.
            // SAFETY: dropped once, here, and never used again.
            #[cfg(target_os = "linux")]
            crate::gtk_loop::ignoring_x_errors(|| unsafe {
                std::mem::ManuallyDrop::drop(&mut self.view)
            });
            // SAFETY: as above.
            #[cfg(not(target_os = "linux"))]
            unsafe {
                std::mem::ManuallyDrop::drop(&mut self.view)
            };
        }
    }

    impl EditorView {
        /// Creates the (hidden) editor as a child of the app window. Events from the page
        /// arrive on `events`.
        pub fn new(window: &gpui::Window, events: UnboundedSender<EditorEvent>) -> Option<Self> {
            let _wake = Waker;
            let mut nonce = [0u8; 18];
            getrandom::getrandom(&mut nonce).ok()?;
            let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
            let drops = events.clone();
            #[cfg(target_os = "linux")]
            let drawn = events.clone();
            // WebView2 starts the page as a data: URL, not about:blank: that first one only.
            #[cfg(target_os = "windows")]
            let first = std::sync::atomic::AtomicBool::new(true);
            let ours = move |link: &str| {
                #[cfg(target_os = "windows")]
                if link.starts_with("data:text/html")
                    && first.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return true;
                }
                link == "about:blank"
            };
            let builder = WebViewBuilder::new()
                .with_html(page(&nonce))
                .with_incognito(true)
                .with_devtools(false)
                .with_visible(false)
                // No page colour of WebKit's own: where the page has not painted yet (the
                // strip a resize uncovers, for a frame) the composer's card shows through,
                // which is the page's colour, instead of a light flash.
                .with_transparent(true)
                .with_ipc_handler(move |request| {
                    if let Some(event) = parse(request.body()) {
                        let _ = events.unbounded_send(event);
                    }
                })
                .with_drag_drop_handler(move |event| match event {
                    // Files become attachments instead of being opened by the page.
                    DragDropEvent::Drop { paths, .. } if !paths.is_empty() => {
                        let _ = drops.unbounded_send(EditorEvent::Dropped(paths));
                        true
                    }
                    DragDropEvent::Enter { paths, .. } => !paths.is_empty(),
                    _ => false,
                })
                // Our page arrives as about:blank; nothing may replace it. Links in a
                // message being written are not followed.
                .with_navigation_handler(move |link| ours(&link))
                .with_new_window_req_handler(|_, _| NewWindowResponse::Deny);
            // WebView2 pumps the window's messages while it is made: the app's own tasks wait
            // (see `webview::HtmlView::with_events`).
            #[cfg(target_os = "windows")]
            let view =
                gpui_platform_windows::hold_main_thread_tasks(|| builder.build_as_child(window))
                    .ok()?;
            #[cfg(target_os = "macos")]
            let view = builder.build_as_child(window).ok()?;
            // An X11 window inside GPUI's (`gtk_loop::Parent`).
            #[cfg(target_os = "linux")]
            let parent = crate::gtk_loop::Parent::of(window)?;
            #[cfg(target_os = "linux")]
            let view = builder
                .build_as_child(&parent)
                .map_err(|e| log::warn!("the editor's web view: {e}"))
                .ok()?;
            #[cfg(target_os = "macos")]
            {
                use wry::WebViewExtMacOS as _;
                let webview = view.webview();
                // SAFETY: main thread, the WKWebView wry has just made.
                unsafe {
                    crate::webkeys::mark_editor(&*webview as *const _ as *mut objc::runtime::Object)
                };
            }
            #[cfg(target_os = "linux")]
            {
                use gtk::prelude::*;
                use webkit2gtk::{SettingsExt as _, WebViewExt as _};
                let webkit = wry::WebViewExtUnix::webview(&view);
                // The editor's page is the only script; nothing it is given runs (the page
                // filters it too), and nothing reaches out or keeps data.
                if let Some(settings) = webkit2gtk::WebViewExt::settings(&webkit) {
                    settings.set_enable_webgl(false);
                    settings.set_enable_webaudio(false);
                    settings.set_enable_html5_local_storage(false);
                    settings.set_enable_html5_database(false);
                    settings.set_javascript_can_open_windows_automatically(false);
                }
                webkit.set_zoom_level(crate::gtk_loop::zoom_for_scales(
                    1.,
                    window.scale_factor(),
                    webkit.scale_factor(),
                ));
                webkit.connect_button_press_event(|webkit, _| {
                    crate::gtk_loop::give_keyboard(webkit);
                    gtk::glib::Propagation::Proceed
                });
                if super::diag::on() {
                    use super::diag::log;
                    log("editor made");
                    webkit.connect_draw(|_, _| {
                        log("gtk draws the editor");
                        gtk::glib::Propagation::Proceed
                    });
                    webkit.connect_map(|_| log("editor mapped"));
                    webkit.connect_unmap(|_| log("editor unmapped"));
                    webkit.connect_focus_in_event(|_, _| {
                        log("editor focus in");
                        gtk::glib::Propagation::Proceed
                    });
                    webkit.connect_focus_out_event(|_, _| {
                        log("editor focus out");
                        gtk::glib::Propagation::Proceed
                    });
                    webkit.connect_size_allocate(|_, a| {
                        log(format!("editor allocated {}x{}", a.width(), a.height()))
                    });
                    webkit.connect_web_process_terminated(|_, reason| {
                        log(format!("web process ended: {reason:?}"))
                    });
                    if let Some(top) = webkit.toplevel() {
                        top.connect_window_state_event(|_, e| {
                            log(format!("gtk window state {:?}", e.new_window_state()));
                            gtk::glib::Propagation::Proceed
                        });
                        top.connect_configure_event(|_, e| {
                            log(format!("gtk window configured {:?}", e.size()));
                            false
                        });
                    }
                }
                if super::diag::app_frame_on_draw() {
                    // Once GTK has finished drawing: one frame of the app per batch of draws.
                    let pending = std::rc::Rc::new(std::cell::Cell::new(false));
                    webkit.connect_draw(move |_, _| {
                        if !pending.replace(true) {
                            let (pending, drawn) = (pending.clone(), drawn.clone());
                            gtk::glib::idle_add_local_once(move || {
                                pending.set(false);
                                super::diag::log("editor drawn: app frame asked");
                                let _ = drawn.unbounded_send(EditorEvent::Drawn);
                            });
                        }
                        gtk::glib::Propagation::Proceed
                    });
                }
                if let Some(ms) = super::diag::redraw_ms() {
                    let weak = webkit.downgrade();
                    gtk::glib::timeout_add_local(std::time::Duration::from_millis(ms), move || {
                        match weak.upgrade() {
                            Some(webkit) => {
                                webkit.queue_draw();
                                gtk::glib::ControlFlow::Continue
                            }
                            None => gtk::glib::ControlFlow::Break,
                        }
                    });
                }
            }
            Some(Self {
                view: std::mem::ManuallyDrop::new(view),
                #[cfg(target_os = "linux")]
                parent: parent.id(),
                #[cfg(target_os = "linux")]
                scale: window.scale_factor(),
                #[cfg(target_os = "linux")]
                size: std::cell::Cell::new((1, 1)),
                #[cfg(target_os = "linux")]
                placed: std::cell::Cell::new(None),
                #[cfg(target_os = "linux")]
                shown: std::cell::Cell::new(None),
            })
        }

        fn call(&self, function: &str, args: &[serde_json::Value]) {
            let _wake = Waker;
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let _ = self.view.evaluate_script(&format!(
                "window.nimbra && window.nimbra.{function}({})",
                args.join(",")
            ));
        }

        /// Shows composer `session`'s content and the quoted message below it.
        pub fn load(&self, session: u64, html: &str, quoted: &str, focus: bool) {
            // The shortcuts in effect, which Settings may have changed since the last load.
            self.call("keys", &[crate::shortcuts::editor_keys()]);
            self.call(
                "load",
                &[session.into(), html.into(), quoted.into(), focus.into()],
            );
            if focus {
                self.take_keyboard();
            }
        }

        /// Puts the keyboard in the editor.
        fn take_keyboard(&self) {
            let _wake = Waker;
            let _ = self.view.focus();
            #[cfg(target_os = "linux")]
            crate::gtk_loop::give_keyboard(&wry::WebViewExtUnix::webview(&*self.view));
        }

        /// Shows `html` (from `signature::for_display`) as the signature, editable for this
        /// message, named `name` on the chip that opens the menu of signatures on hover, and
        /// marked `edited` when it is no longer the saved one. Empty: no signature, only the
        /// handle that adds one.
        pub fn signature(&self, html: &str, name: &str, edited: bool) {
            self.call("signature", &[html.into(), name.into(), edited.into()]);
        }

        /// Shows `html` (from `signature::for_display`) alone and read-only, as it is sent:
        /// Settings' Preview. `load` or `source` goes back to editing.
        pub fn preview(&self, html: &str) {
            self.call("preview", &[html.into()]);
        }

        /// Shows `text` as editable HTML source for `session`, in place of the formatted
        /// text; each change comes back as `EditorEvent::Source`. `load` goes back.
        pub fn source(&self, session: u64, text: &str) {
            self.call("source", &[session.into(), text.into()]);
        }

        /// What the empty editor says.
        pub fn placeholder(&self, text: &str) {
            self.call("placeholder", &[text.into()]);
        }

        /// Inserts `text` at the cursor as plain text, with no formatting.
        pub fn insert_plain(&self, text: &str) {
            self.call("insertPlain", &[text.into()]);
        }

        /// One of the page's formatting commands ("bold", "link", …).
        pub fn exec(&self, command: &str) {
            self.take_keyboard();
            self.call("exec", &[command.into()]);
        }

        /// Tab outside a list leaves the editor (`EditorEvent::Down`) instead of typing a tab.
        pub fn tab_leaves(&self) {
            self.call("tabLeaves", &[true.into()]);
        }

        /// Colours and layout, as CSS custom properties.
        pub fn theme(&self, vars: serde_json::Value) {
            self.call("theme", &[vars]);
        }

        pub fn focus(&self) {
            self.take_keyboard();
            self.call("focus", &[]);
        }

        /// Gives the keyboard back to the app's own view.
        pub fn blur(&self) {
            let _wake = Waker;
            #[cfg(not(target_os = "linux"))]
            let _ = self.view.focus_parent();
            #[cfg(target_os = "linux")]
            crate::gtk_loop::focus_window(self.parent, &wry::WebViewExtUnix::webview(&*self.view));
        }

        pub fn set_bounds(&self, x: f32, y: f32, width: f32, height: f32) {
            let _wake = Waker;
            #[cfg(not(target_os = "linux"))]
            let _ = self.view.set_bounds(Rect {
                position: LogicalPosition::new(x as f64, y as f64).into(),
                size: LogicalSize::new(width.max(1.) as f64, height.max(1.) as f64).into(),
            });
            // In X11 pixels: GTK's own scale may not be GPUI's.
            #[cfg(target_os = "linux")]
            {
                let px = |v: f32| (v * self.scale).round() as i32;
                let size = (px(width).max(1), px(height).max(1));
                self.size.set(size);
                let at = (px(x), px(y), size.0, size.1);
                if self.placed.replace(Some(at)) == Some(at) {
                    return;
                }
                super::diag::log(format!("editor placed at {at:?}"));
                let _ = self.view.set_bounds(Rect {
                    position: wry::dpi::PhysicalPosition::new(at.0, at.1).into(),
                    size: wry::dpi::PhysicalSize::new(size.0 as u32, size.1 as u32).into(),
                });
                self.fit();
                self.repaint();
            }
        }

        pub fn set_visible(&self, visible: bool) {
            // The composer shows it on every frame: shown again each time, the page repainted
            // with its body see-through (`repaint`), which WebKitGTK drew black for as long
            // as the app kept drawing.
            #[cfg(target_os = "linux")]
            if self.shown.replace(Some(visible)) == Some(visible) {
                return;
            }
            let _wake = Waker;
            #[cfg(target_os = "linux")]
            super::diag::log(format!("editor set visible {visible}"));
            let _ = self.view.set_visible(visible);
            #[cfg(target_os = "linux")]
            if visible {
                self.fit();
                self.repaint();
            }
        }

        /// Has the page paint all of itself again. Moved, or shown again, the view window
        /// is wiped by X, and GTK leaves a window inside wry's foreign one unpainted: only
        /// what the page drew next showed (the line being typed), the rest black. A change
        /// to the body's look makes WebKit draw the whole page.
        #[cfg(target_os = "linux")]
        fn repaint(&self) {
            super::diag::log("editor repaint script");
            let _ = self.view.evaluate_script(
                "(()=>{const b=document.body;if(!b)return;b.style.opacity='0.999';\
                 requestAnimationFrame(()=>requestAnimationFrame(()=>{b.style.opacity='';}));})()",
            );
        }

        /// The app drew a frame with the editor shown (diagnostics, `diag`).
        #[cfg(target_os = "linux")]
        pub fn after_frame(&self) {
            super::diag::log("app frame");
            if super::diag::redraw_frames() {
                let _wake = Waker;
                use gtk::prelude::*;
                wry::WebViewExtUnix::webview(&*self.view).queue_draw();
            }
        }

        /// GTK lays the page out at the size it is given (`gtk_loop::fit`).
        #[cfg(target_os = "linux")]
        fn fit(&self) {
            let (width, height) = self.size.get();
            crate::gtk_loop::fit(&wry::WebViewExtUnix::webview(&*self.view), width, height);
        }

        /// See-through (`false`) or not: the view stays on screen and keeps running (a
        /// hidden one stops drawing), but shows nothing until its page has drawn.
        #[allow(unexpected_cfgs)]
        pub fn set_opaque(&self, opaque: bool) {
            #[cfg(target_os = "macos")]
            {
                use objc::{msg_send, sel, sel_impl};
                use wry::WebViewExtMacOS as _;
                let webview = self.view.webview();
                let alpha: f64 = if opaque { 1. } else { 0. };
                // SAFETY: main thread, the live WKWebView wry made (an NSView).
                unsafe {
                    let _: () = msg_send![&*webview as *const _ as *mut objc::runtime::Object,
                        setAlphaValue: alpha];
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = opaque;
        }
    }
}

/// Diagnostics for the editor turning black on Linux (a temporary branch, not for merging).
/// `NIMBRA_EDITOR_DIAG=1` logs to stderr what happens to the editor, with milliseconds since
/// start; `NIMBRA_EDITOR_REDRAW_FRAMES=1` has GTK draw it again after every app frame,
/// `NIMBRA_EDITOR_REDRAW_MS=<n>` every n milliseconds, and `NIMBRA_EDITOR_APP_FRAME=1` has
/// the app draw a frame after each time GTK draws it.
#[cfg(target_os = "linux")]
pub mod diag {
    use std::sync::OnceLock;
    use std::time::Instant;

    fn start() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    pub fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            start();
            std::env::var_os("NIMBRA_EDITOR_DIAG").is_some()
        })
    }

    pub fn log(what: impl std::fmt::Display) {
        if on() {
            eprintln!("[editor-diag {:>9}ms] {what}", start().elapsed().as_millis());
        }
    }

    pub fn redraw_frames() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("NIMBRA_EDITOR_REDRAW_FRAMES").is_some())
    }

    pub fn app_frame_on_draw() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("NIMBRA_EDITOR_APP_FRAME").is_some())
    }

    pub fn redraw_ms() -> Option<u64> {
        std::env::var("NIMBRA_EDITOR_REDRAW_MS")
            .ok()?
            .parse()
            .ok()
            .filter(|&ms| ms > 0)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    use super::{EditorEvent, UnboundedSender};

    /// No web view here; the composer keeps its plain-text editor.
    pub struct EditorView;

    impl EditorView {
        pub fn new(_: &gpui::Window, _: UnboundedSender<EditorEvent>) -> Option<Self> {
            None
        }
        pub fn load(&self, _: u64, _: &str, _: &str, _: bool) {}
        pub fn signature(&self, _: &str, _: &str, _: bool) {}
        pub fn preview(&self, _: &str) {}
        pub fn source(&self, _: u64, _: &str) {}
        pub fn placeholder(&self, _: &str) {}
        pub fn exec(&self, _: &str) {}
        pub fn insert_plain(&self, _: &str) {}
        pub fn theme(&self, _: serde_json::Value) {}
        pub fn tab_leaves(&self) {}
        pub fn focus(&self) {}
        pub fn blur(&self) {}
        pub fn set_bounds(&self, _: f32, _: f32, _: f32, _: f32) {}
        pub fn set_visible(&self, _: bool) {}
        pub fn set_opaque(&self, _: bool) {}
    }
}

pub use platform::EditorView;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_only_runs_its_own_script() {
        let page = page("abc123");
        assert!(page.contains("script-src 'nonce-abc123'"));
        assert!(page.contains("<script nonce=\"abc123\">"));
        assert!(page.contains("default-src 'none'") && page.contains("img-src data:;"));
        assert_eq!(page.matches("<script").count(), 1);
        assert!(!page.contains("__"));
        assert!(page.contains("data-placeholder=\"Write your message…\""));
        assert!(page.contains("signature&#39;s HTML"));
        assert_eq!(
            html_escaped(r#"<a href="x">'&'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
        // Home and End scroll only on a Mac; elsewhere they move the cursor.
        assert!(page.contains(&format!("const MAC = {};", cfg!(target_os = "macos"))));
    }

    #[test]
    fn page_messages_are_checked() {
        assert!(matches!(
            parse(r#"{"t":"ready"}"#),
            Some(EditorEvent::Ready)
        ));
        assert!(matches!(
            parse(r#"{"t":"change","s":3,"html":"<b>x</b>","text":"x"}"#),
            Some(EditorEvent::Content {
                session: 3,
                edited: true,
                ..
            })
        ));
        assert!(matches!(
            parse(r#"{"t":"key","k":"up"}"#),
            Some(EditorEvent::Up)
        ));
        assert!(parse(r#"{"t":"key","k":"rm -rf"}"#).is_none());
        assert!(matches!(
            parse(r#"{"t":"pointer","on":true}"#),
            Some(EditorEvent::Pointer(true))
        ));
        assert!(parse(r#"{"t":"pointer","on":"yes"}"#).is_none());
        assert!(matches!(
            parse(r#"{"t":"sigedit","s":4,"html":"<b>Luan</b>"}"#),
            Some(EditorEvent::SignatureEdited { session: 4, .. })
        ));
        assert!(matches!(
            parse(r#"{"t":"sig","s":2,"x":20.5,"y":180}"#),
            Some(EditorEvent::SignatureMenu {
                session: 2,
                at: (20.5, 180.)
            })
        ));
        assert!(parse(r#"{"t":"sig","s":2,"x":-5,"y":180}"#).is_none());
        assert!(parse(r#"{"t":"sig","s":2,"x":"20","y":180}"#).is_none());
        assert!(parse(r#"{"t":"sig","s":2,"x":1e300,"y":1}"#).is_none());
        assert!(parse(r#"{"t":"sig","s":2}"#).is_none());
        assert!(matches!(
            parse(r#"{"t":"source","s":4,"text":"<b>x</b>"}"#),
            Some(EditorEvent::Source { session: 4, .. })
        ));
        assert!(parse(r#"{"t":"source","s":4}"#).is_none());
        assert!(parse(r#"{"t":"navigate","to":"https://x"}"#).is_none());
        assert!(parse("not json").is_none());
    }
}
