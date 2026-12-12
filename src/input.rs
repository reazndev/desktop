//! A single-line text field.
//!
//! Adapted from the `input` example that ships with GPUI (Apache-2.0), which implements
//! typing, selection, clipboard and IME on top of the platform text input handler. Added
//! here: theming, a few public accessors, and events so a parent view can chain fields
//! and build a multi-line editor out of several of them.

use std::ops::Range;
use std::time::Duration;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, Hsla, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div,
    fill, point, prelude::*, px, relative, size,
};
use unicode_segmentation::*;

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        SelectToStart,
        SelectToEnd,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToStart,
        DeleteToEnd,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Enter,
        Up,
        Down,
        Tab,
        BackTab,
    ]
);

/// What a field tells its parent so several fields can act as one form or editor.
pub enum InputEvent {
    Enter,
    /// Backspace pressed with the cursor at the very start.
    BackspaceAtStart,
    Up,
    Down,
    Tab,
    /// Shift-Tab: back to the field before.
    BackTab,
    /// The text was edited by typing, pasting or deleting (not by `set`).
    Changed,
    /// The field lost the keyboard (Tab, a click elsewhere): what was typed is done.
    Blur,
}

impl EventEmitter<InputEvent> for TextInput {}

/// Keys for every text field. They only apply while a field has focus.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(bindings());
}

/// The text fields' keys (`bind_keys`).
pub fn bindings() -> Vec<KeyBinding> {
    let context = Some("TextInput");
    crate::shortcuts::unique(vec![
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("delete", Delete, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("cmd-a", SelectAll, context),
        KeyBinding::new("cmd-v", Paste, context),
        KeyBinding::new("cmd-c", Copy, context),
        KeyBinding::new("cmd-x", Cut, context),
        KeyBinding::new("ctrl-a", SelectAll, context),
        KeyBinding::new("ctrl-v", Paste, context),
        KeyBinding::new("ctrl-c", Copy, context),
        KeyBinding::new("ctrl-x", Cut, context),
        KeyBinding::new("home", Home, context),
        KeyBinding::new("end", End, context),
        KeyBinding::new("cmd-left", Home, context),
        KeyBinding::new("cmd-right", End, context),
        // Emacs' line end, as in every Mac field (⌃A stays Select All).
        KeyBinding::new("ctrl-e", End, context),
        // By word and to either end, as in every Mac field.
        KeyBinding::new("alt-left", WordLeft, context),
        KeyBinding::new("alt-right", WordRight, context),
        KeyBinding::new("alt-shift-left", SelectWordLeft, context),
        KeyBinding::new("alt-shift-right", SelectWordRight, context),
        KeyBinding::new("shift-cmd-left", SelectToStart, context),
        KeyBinding::new("shift-cmd-right", SelectToEnd, context),
        KeyBinding::new("shift-home", SelectToStart, context),
        KeyBinding::new("shift-end", SelectToEnd, context),
        KeyBinding::new("alt-backspace", DeleteWordLeft, context),
        KeyBinding::new("alt-delete", DeleteWordRight, context),
        KeyBinding::new("cmd-backspace", DeleteToStart, context),
        KeyBinding::new("cmd-delete", DeleteToEnd, context),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, context),
        KeyBinding::new("enter", Enter, context),
        KeyBinding::new("up", Up, context),
        KeyBinding::new("down", Down, context),
        KeyBinding::new("tab", Tab, context),
        KeyBinding::new("shift-tab", BackTab, context),
    ])
}

const SECRET_DOT: &str = "•";

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    /// The placeholder in the language shown, for a field that outlives a change of
    /// language (`translated`): looked up as it draws, in place of `placeholder`.
    hint: Option<fn() -> SharedString>,
    /// Colours for the placeholder, the cursor and the selection.
    pub muted: Hsla,
    pub accent: Hsla,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    /// How far the line is scrolled left, so the cursor stays in view in a narrow field.
    scroll_x: Pixels,
    is_selecting: bool,
    /// What a drag with the button held selects by: characters, or after a double-click
    /// whole words from the word it picked (`drag_origin`), or after a triple-click all.
    drag_unit: DragUnit,
    drag_origin: Range<usize>,
    /// A password: drawn as dots, and never copied out.
    secret: bool,
    /// The cursor's blink: whether it shows now, which blink is current (a newer one ends
    /// the one before), whether one is running, and whether the field had focus when last
    /// drawn (a blink ends once it has not).
    cursor_shown: bool,
    blink_epoch: usize,
    blinking: bool,
    focused: bool,
    /// Tab and Shift-Tab move the window's focus on (its next tab stop), the field being
    /// one, instead of telling the parent (`tab_moves_focus`).
    tab_moves_focus: bool,
    /// Tells the parent when the field loses focus (`InputEvent::Blur`); set up on first draw,
    /// which is the first time a window is at hand.
    blur: Option<gpui::Subscription>,
}

/// How long the cursor stays on and off as it blinks, and how long it holds still after
/// typing or moving before it blinks again: as macOS's own fields do.
const BLINK: Duration = Duration::from_millis(530);
const BLINK_PAUSE: Duration = Duration::from_millis(500);

impl TextInput {
    pub fn new(cx: &mut Context<Self>, placeholder: &str, muted: Hsla, accent: Hsla) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.to_string().into(),
            hint: None,
            muted,
            accent,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            scroll_x: px(0.),
            is_selecting: false,
            drag_unit: DragUnit::Character,
            drag_origin: 0..0,
            secret: false,
            cursor_shown: true,
            blink_epoch: 0,
            blinking: false,
            focused: false,
            tab_moves_focus: false,
            blur: None,
        }
    }

    /// Shows the cursor and holds it still for a moment (typing, moving, clicking), then
    /// blinks it for as long as the field has focus.
    fn hold_cursor(&mut self, cx: &mut Context<Self>) {
        self.cursor_shown = true;
        self.blink_epoch += 1;
        self.blinking = true;
        let epoch = self.blink_epoch;
        cx.spawn(async move |this, cx| {
            let mut wait = BLINK_PAUSE;
            loop {
                cx.background_executor().timer(wait).await;
                wait = BLINK;
                let going = this.update(cx, |input, cx| {
                    // A newer blink took over, or the field lost focus: this one ends.
                    if input.blink_epoch != epoch {
                        return false;
                    }
                    if !input.focused {
                        input.blinking = false;
                        input.cursor_shown = true;
                        return false;
                    }
                    input.cursor_shown = !input.cursor_shown;
                    cx.notify();
                    true
                });
                if !matches!(going, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
    }

    /// Makes the field a stop in its window's Tab order: Tab and Shift-Tab move to the
    /// next and previous stop (Settings), rather than being the parent's to handle.
    pub fn tab_moves_focus(&mut self) {
        self.tab_moves_focus = true;
        self.focus_handle = self.focus_handle.clone().tab_stop(true);
    }

    /// Makes the field a stop in its window's Tab order (reached by `Window::focus_next`),
    /// Tab inside it still being the parent's to handle.
    pub fn make_tab_stop(&mut self) {
        self.focus_handle = self.focus_handle.clone().tab_stop(true);
    }

    /// Makes this a password field: dots on screen, nothing to the clipboard.
    pub fn set_secret(&mut self, secret: bool) {
        self.secret = secret;
    }

    /// The text as drawn: itself, or a dot for each character of a password.
    fn shown(&self) -> SharedString {
        if self.secret {
            SECRET_DOT.repeat(self.content.chars().count()).into()
        } else {
            self.content.clone()
        }
    }

    /// An offset in the text, as an offset in the text as drawn.
    fn shown_offset(&self, offset: usize) -> usize {
        if self.secret {
            self.content[..offset.min(self.content.len())]
                .chars()
                .count()
                * SECRET_DOT.len()
        } else {
            offset
        }
    }

    /// An offset in the text as drawn, as one in the text.
    fn text_offset(&self, offset: usize) -> usize {
        if self.secret {
            self.content
                .char_indices()
                .nth(offset / SECRET_DOT.len())
                .map_or(self.content.len(), |(at, _)| at)
        } else {
            offset
        }
    }

    pub fn text(&self) -> String {
        self.content.to_string()
    }

    /// A field whose placeholder is `hint` (a `t!` message) in whichever language is
    /// shown when it draws, so it follows Settings › Language while it stays open.
    pub fn translated(
        cx: &mut Context<Self>,
        hint: fn() -> SharedString,
        muted: Hsla,
        accent: Hsla,
    ) -> Self {
        let mut input = Self::new(cx, &hint(), muted, accent);
        input.hint = Some(hint);
        input
    }

    /// The grey hint shown while the field is empty.
    pub fn set_placeholder(&mut self, text: &str, cx: &mut Context<Self>) {
        self.hint = None;
        if self.placeholder.as_ref() != text {
            self.placeholder = text.to_string().into();
            cx.notify();
        }
    }

    pub fn cursor(&self) -> usize {
        self.cursor_offset()
    }

    /// Replaces the text and puts the cursor at `cursor` (clamped to a character boundary).
    pub fn set(&mut self, text: String, cursor: usize, cx: &mut Context<Self>) {
        let mut cursor = cursor.min(text.len());
        while !text.is_char_boundary(cursor) {
            cursor -= 1;
        }
        self.content = text.into();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.hold_cursor(cx);
        cx.notify();
    }

    fn enter(&mut self, _: &Enter, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Enter);
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Up);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Down);
    }

    fn tab(&mut self, _: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab_moves_focus {
            crate::ui::set_keyboard_focus(true);
            window.focus_next(cx);
        } else {
            cx.emit(InputEvent::Tab);
        }
    }

    fn back_tab(&mut self, _: &BackTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab_moves_focus {
            crate::ui::set_keyboard_focus(true);
            window.focus_prev(cx);
        } else {
            cx.emit(InputEvent::BackTab);
        }
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.select_all_text(cx);
    }

    /// Selects all of the text, to type over.
    pub fn select_all_text(&mut self, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx)
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() && self.cursor_offset() == 0 {
            cx.emit(InputEvent::BackspaceAtStart);
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    /// A word or line key (`Motion`): moves, selects or deletes as a Mac field does.
    fn apply(&mut self, motion: Motion, window: &mut Window, cx: &mut Context<Self>) {
        let caret = Caret {
            text: &self.content,
            selected: self.selected_range.clone(),
            cursor: self.cursor_offset(),
            secret: self.secret,
        };
        match caret.edit(motion) {
            Edit::MoveTo(offset) => self.move_to(offset, cx),
            Edit::SelectTo(offset) => self.select_to(offset, cx),
            Edit::Remove(range) => {
                let range = self.range_to_utf16(&range);
                self.replace_text_in_range(Some(range), "", window, cx)
            }
            Edit::AtStart => cx.emit(InputEvent::BackspaceAtStart),
            Edit::Nothing => {}
        }
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        // A double-click picks the word under the pointer, a triple-click everything, as
        // in a Mac's (and Windows') own fields. A password is one word: it is all picked.
        match event.click_count {
            2 if !self.secret => {
                let word = self.word_under(event.position);
                self.drag_unit = DragUnit::Word;
                self.drag_origin = word.clone();
                self.set_selection(word, false, cx);
            }
            count if count >= 2 => {
                self.drag_unit = DragUnit::All;
                self.set_selection(0..self.content.len(), false, cx);
            }
            _ => {
                self.drag_unit = DragUnit::Character;
                if event.modifiers.shift {
                    self.select_to(self.index_for_mouse_position(event.position), cx);
                } else {
                    self.move_to(self.index_for_mouse_position(event.position), cx)
                }
            }
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_selecting {
            return;
        }
        match self.drag_unit {
            DragUnit::Character => {
                self.select_to(self.index_for_mouse_position(event.position), cx)
            }
            // Grows by whole words from the one double-clicked, either way.
            DragUnit::Word => {
                let word = self.word_under(event.position);
                let (range, reversed) = word_drag(self.drag_origin.clone(), word);
                self.set_selection(range, reversed, cx);
            }
            DragUnit::All => {}
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace("\n", " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() && !self.secret {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }
    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() && !self.secret {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.hold_cursor(cx);
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }

        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        self.text_offset(line.closest_index_for_x(position.x - bounds.left() + self.scroll_x))
    }

    /// The word (or run of spaces, or punctuation mark) at the pointer, from the gap a
    /// click there puts the caret in (`word_range_at`).
    fn word_under(&self, position: Point<Pixels>) -> Range<usize> {
        word_range_at(&self.content, self.index_for_mouse_position(position))
    }

    fn set_selection(&mut self, range: Range<usize>, reversed: bool, cx: &mut Context<Self>) {
        self.selected_range = range;
        self.selection_reversed = reversed;
        self.hold_cursor(cx);
        cx.notify()
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        (self.selected_range, self.selection_reversed) =
            extend(self.selected_range.clone(), self.selection_reversed, offset);
        self.hold_cursor(cx);
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        utf8_offset(&self.content, offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;

        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }

        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.marked_range.take();
        self.hold_cursor(cx);
        cx.notify();
        cx.emit(InputEvent::Changed);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        // The input method counts the selection within the text it is composing.
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|sel| {
                range.start + utf8_offset(new_text, sel.start)
                    ..range.start + utf8_offset(new_text, sel.end)
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());

        self.hold_cursor(cx);
        cx.notify();
        cx.emit(InputEvent::Changed);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(self.shown_offset(range.start))
                    - self.scroll_x,
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(self.shown_offset(range.end))
                    - self.scroll_x,
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;

        // Laid out before a change, or the placeholder: nothing of the text there.
        if last_layout.text != self.shown() {
            return None;
        }
        let utf8_index = self.text_offset(last_layout.index_for_x(line_point.x + self.scroll_x)?);
        Some(self.offset_to_utf16(utf8_index))
    }
}

/// The UTF-8 offset in `text` of `utf16` UTF-16 code units, held to `text`'s end.
fn utf8_offset(text: &str, utf16: usize) -> usize {
    let mut counted = 0;
    text.char_indices()
        .find(|(_, ch)| {
            let past = counted >= utf16;
            counted += ch.len_utf16();
            past
        })
        .map_or(text.len(), |(at, _)| at)
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    scroll_x: Pixels,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.shown();
        let selected_range = input.shown_offset(input.selected_range.start)
            ..input.shown_offset(input.selected_range.end);
        let cursor = input.shown_offset(input.cursor_offset());
        let style = window.text_style();

        let content_empty = content.is_empty();
        let (display_text, text_color) = if content.is_empty() {
            (
                input
                    .hint
                    .map_or_else(|| input.placeholder.clone(), |hint| hint()),
                input.muted,
            )
        } else {
            (content, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref().filter(|_| !input.secret)
        {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        // Scroll sideways only as far as needed to keep the cursor in the field, and never
        // past the end of the text.
        let width = bounds.size.width;
        let caret = line.x_for_index(cursor);
        let mut scroll_x = input.scroll_x;
        if content_empty {
            scroll_x = px(0.);
        } else {
            if caret - scroll_x > width - px(2.) {
                scroll_x = caret - width + px(2.);
            }
            if caret < scroll_x {
                scroll_x = caret;
            }
            scroll_x = scroll_x
                .min((line.width - width + px(2.)).max(px(0.)))
                .max(px(0.));
        }
        let left = bounds.left() - scroll_x;
        let cursor_pos = caret;
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(left + cursor_pos, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    input.accent,
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(left + line.x_for_index(selected_range.start), bounds.top()),
                        point(left + line.x_for_index(selected_range.end), bounds.bottom()),
                    ),
                    input.accent.opacity(0.25),
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            scroll_x,
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let line = prepaint.line.take().unwrap();
        let scroll_x = prepaint.scroll_x;
        let focused = focus_handle.is_focused(window);
        let shown = self.input.read(cx).cursor_shown;
        // Everything stays inside the field's own box.
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            if let Some(selection) = prepaint.selection.take() {
                window.paint_quad(selection)
            }
            line.paint(
                point(bounds.left() - scroll_x, bounds.top()),
                window.line_height(),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            )
            .unwrap();
            if focused
                && shown
                && let Some(cursor) = prepaint.cursor.take()
            {
                window.paint_quad(cursor);
            }
        });

        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
            input.scroll_x = scroll_x;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Focus comes in: the cursor shows at once, then blinks.
        self.focused = self.focus_handle.is_focused(window);
        if self.blur.is_none() {
            let focus = self.focus_handle.clone();
            self.blur = Some(cx.on_blur(&focus, window, |_, _, cx| cx.emit(InputEvent::Blur)));
        }
        if self.focused && !self.blinking {
            self.hold_cursor(cx);
        }
        div()
            .flex()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(|this, _: &WordLeft, window, cx| {
                this.apply(Motion::WordLeft, window, cx)
            }))
            .on_action(cx.listener(|this, _: &WordRight, window, cx| {
                this.apply(Motion::WordRight, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, window, cx| {
                this.apply(Motion::SelectWordLeft, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWordRight, window, cx| {
                this.apply(Motion::SelectWordRight, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectToStart, window, cx| {
                this.apply(Motion::SelectToStart, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectToEnd, window, cx| {
                this.apply(Motion::SelectToEnd, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteWordLeft, window, cx| {
                this.apply(Motion::DeleteWordLeft, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteWordRight, window, cx| {
                this.apply(Motion::DeleteWordRight, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteToStart, window, cx| {
                this.apply(Motion::DeleteToStart, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteToEnd, window, cx| {
                this.apply(Motion::DeleteToEnd, window, cx)
            }))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::tab))
            .on_action(cx.listener(Self::back_tab))
            .w_full()
            .line_height(px(24.))
            .child(
                div()
                    .h(px(24.))
                    .w_full()
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Moves the selection's moving end (the caret) to `offset`, keeping the other end where
/// it is: the new range, and whether the caret is now at its start.
fn extend(range: Range<usize>, reversed: bool, offset: usize) -> (Range<usize>, bool) {
    let anchor = if reversed { range.end } else { range.start };
    if offset < anchor {
        (offset..anchor, true)
    } else {
        (anchor..offset, false)
    }
}

/// What a drag selects by (`TextInput::drag_unit`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum DragUnit {
    Character,
    Word,
    All,
}

/// The selection a word-by-word drag makes: from the double-clicked `origin` to the word
/// now under the pointer, and whether the caret is at its start (dragged back).
fn word_drag(origin: Range<usize>, word: Range<usize>) -> (Range<usize>, bool) {
    if word.start < origin.start {
        (word.start..origin.end, true)
    } else {
        (origin.start..word.end.max(origin.end), false)
    }
}

/// What a double-click picks when a click there puts the caret at `at`: the word there,
/// else the run of spaces or the one punctuation mark there, as a Mac field does. At a
/// word's end (a click on its last letter's right half, or on the edge of the space after
/// it) that word: a double-click near a word always gets it. Words are as the word keys
/// have them (`word_map`).
fn word_range_at(text: &str, at: usize) -> Range<usize> {
    let words = word_map(text);
    if words.is_empty() {
        return 0..0;
    }
    #[derive(PartialEq)]
    enum Kind {
        Word,
        Space,
        Mark,
    }
    let kind = |i: usize| {
        let (offset, word) = words[i];
        if word {
            Kind::Word
        } else if text[offset..].starts_with(char::is_whitespace) {
            Kind::Space
        } else {
            Kind::Mark
        }
    };
    let end_of = |i: usize| words.get(i + 1).map_or(text.len(), |(offset, _)| *offset);
    // The character after the caret; at a word's end, or past the text's, the one before.
    let after = words.iter().take_while(|(offset, _)| *offset < at).count();
    let i = if after > 0 && (after == words.len() || (!words[after].1 && words[after - 1].1)) {
        after - 1
    } else {
        after
    };
    let here = kind(i);
    if here == Kind::Mark {
        return words[i].0..end_of(i);
    }
    let mut start = i;
    while start > 0 && kind(start - 1) == here {
        start -= 1;
    }
    let mut end = i;
    while end + 1 < words.len() && kind(end + 1) == here {
        end += 1;
    }
    words[start].0..end_of(end)
}

/// The word and line keys, as `TextInput::apply` takes them.
#[derive(Clone, Copy, Debug)]
enum Motion {
    /// ⌥←: to the start of this word, or the one before.
    WordLeft,
    /// ⌥→: to the end of this word, or the one after.
    WordRight,
    /// ⇧⌥← / ⇧⌥→: the selection grows or shrinks by a word.
    SelectWordLeft,
    SelectWordRight,
    /// ⇧⌘← / ⇧⌘→ (⇧Home / ⇧End): select to the start / the end.
    SelectToStart,
    SelectToEnd,
    /// ⌥⌫ / ⌥⌦: delete the word before / after the caret.
    DeleteWordLeft,
    DeleteWordRight,
    /// ⌘⌫ / ⌘⌦: delete to the start / the end.
    DeleteToStart,
    DeleteToEnd,
}

/// What a `Motion` does to a field.
#[derive(Debug, PartialEq)]
enum Edit {
    /// The caret goes here, with nothing selected.
    MoveTo(usize),
    /// The caret goes here, the selection's other end stays.
    SelectTo(usize),
    /// This text goes.
    Remove(Range<usize>),
    /// A delete back with nothing before the caret: as Backspace there, the parent decides
    /// (a pill comes back as text, a line joins the one above).
    AtStart,
    Nothing,
}

/// A field's text and selection, without the view, to work out what a key does.
struct Caret<'a> {
    text: &'a str,
    selected: Range<usize>,
    cursor: usize,
    /// A password is one word, as on the Mac: word keys never show how it is made up.
    secret: bool,
}

impl Caret<'_> {
    fn edit(&self, motion: Motion) -> Edit {
        let selected = !self.selected.is_empty();
        let len = self.text.len();
        match motion {
            // A selection gives way at the side the key points to, then the caret moves
            // on from there, as on the Mac.
            Motion::WordLeft => {
                let from = if selected {
                    self.selected.start
                } else {
                    self.cursor
                };
                Edit::MoveTo(self.word_start(from))
            }
            Motion::WordRight => {
                let from = if selected {
                    self.selected.end
                } else {
                    self.cursor
                };
                Edit::MoveTo(self.word_end(from))
            }
            Motion::SelectWordLeft => Edit::SelectTo(self.word_start(self.cursor)),
            Motion::SelectWordRight => Edit::SelectTo(self.word_end(self.cursor)),
            Motion::SelectToStart => Edit::SelectTo(0),
            Motion::SelectToEnd => Edit::SelectTo(len),
            // Deleting with a selection takes just the selection.
            _ if selected => Edit::Remove(self.selected.clone()),
            Motion::DeleteWordLeft | Motion::DeleteToStart if self.cursor == 0 => Edit::AtStart,
            Motion::DeleteWordRight | Motion::DeleteToEnd if self.cursor == len => Edit::Nothing,
            Motion::DeleteWordLeft => Edit::Remove(self.word_start(self.cursor)..self.cursor),
            Motion::DeleteWordRight => Edit::Remove(self.cursor..self.word_end(self.cursor)),
            Motion::DeleteToStart => Edit::Remove(0..self.cursor),
            Motion::DeleteToEnd => Edit::Remove(self.cursor..len),
        }
    }

    fn word_start(&self, offset: usize) -> usize {
        if self.secret {
            0
        } else {
            word_start(self.text, offset)
        }
    }

    fn word_end(&self, offset: usize) -> usize {
        if self.secret {
            self.text.len()
        } else {
            word_end(self.text, offset)
        }
    }
}

/// The start of the word at or before `offset`: back over spaces and punctuation, then
/// over the word. Always a grapheme boundary.
fn word_start(text: &str, offset: usize) -> usize {
    let words = word_map(text);
    let mut i = words.iter().take_while(|(at, _)| *at < offset).count();
    while i > 0 && !words[i - 1].1 {
        i -= 1;
    }
    while i > 0 && words[i - 1].1 {
        i -= 1;
    }
    words.get(i).map_or(0, |(at, _)| *at)
}

/// The end of the word at or after `offset`: on over spaces and punctuation, then over
/// the word. Always a grapheme boundary.
fn word_end(text: &str, offset: usize) -> usize {
    let words = word_map(text);
    let mut i = words.iter().take_while(|(at, _)| *at < offset).count();
    while i < words.len() && !words[i].1 {
        i += 1;
    }
    while i < words.len() && words[i].1 {
        i += 1;
    }
    words.get(i).map_or(text.len(), |(at, _)| *at)
}

/// Each grapheme's offset, and whether it is part of a word. Letters, digits and emoji
/// are; spaces and punctuation (`@ . - _ +` in an address too) end one, as on the Mac, so
/// ⌥→ stops at each part of `mira.kovac@northwind.studio`. An apostrophe between letters
/// stays in its word ("don't").
fn word_map(text: &str) -> Vec<(usize, bool)> {
    let graphemes: Vec<(usize, char)> = text
        .grapheme_indices(true)
        .map(|(at, g)| (at, g.chars().next().unwrap_or(' ')))
        .collect();
    let mut words: Vec<(usize, bool)> = graphemes
        .iter()
        .map(|&(at, c)| (at, !c.is_whitespace() && !is_punctuation(c)))
        .collect();
    for i in 1..words.len().saturating_sub(1) {
        if matches!(graphemes[i].1, '\'' | '’') && words[i - 1].1 && words[i + 1].1 {
            words[i].1 = true;
        }
    }
    words
}

/// Punctuation and the like, which ends a word. Letters and digits never are.
fn is_punctuation(c: char) -> bool {
    !c.is_alphanumeric()
        && (c.is_ascii_punctuation()
            || matches!(c,
                // Latin-1: ¡ £ § « ° ± ¶ · » ¿ × ÷ and the like.
                '\u{A1}'..='\u{BF}' | '\u{D7}' | '\u{F7}'
                // Dashes, quotes, ellipsis and the rest of general punctuation.
                | '\u{2010}'..='\u{205E}'
                // Currency, arrows and maths.
                | '\u{20A0}'..='\u{20CF}'
                | '\u{2190}'..='\u{22FF}'
                // CJK punctuation, and the full-width forms of the ASCII punctuation.
                | '\u{3000}'..='\u{303F}'
                | '\u{FF01}'..='\u{FF0F}'
                | '\u{FF1A}'..='\u{FF20}'
                | '\u{FF3B}'..='\u{FF40}'
                | '\u{FF5B}'..='\u{FF65}'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stops ⌥→ makes from the start, and ⌥← from the end.
    fn stops(text: &str) -> (Vec<&str>, Vec<&str>) {
        let mut right = Vec::new();
        let mut at = 0;
        while at < text.len() {
            let next = word_end(text, at);
            assert!(next > at, "⌥→ stuck at {at} in {text:?}");
            right.push(&text[..next]);
            at = next;
        }
        let mut left = Vec::new();
        let mut at = text.len();
        while at > 0 {
            let next = word_start(text, at);
            assert!(next < at, "⌥← stuck at {at} in {text:?}");
            left.push(&text[next..]);
            at = next;
        }
        (right, left)
    }

    #[test]
    fn utf16_offsets_land_on_characters() {
        assert_eq!(utf8_offset("ni", 2), 2);
        // か is one UTF-16 unit and three bytes.
        assert_eq!(utf8_offset("か", 1), 3);
        assert_eq!(utf8_offset("aか", 1), 1);
        // An emoji is two units: a count inside it goes to its end.
        assert_eq!(utf8_offset("😀b", 1), 4);
        assert_eq!(utf8_offset("😀b", 2), 4);
        // Past the end: the end.
        assert_eq!(utf8_offset("ab", 9), 2);
        assert_eq!(utf8_offset("", 0), 0);
    }

    #[test]
    fn a_double_click_picks_the_word_under_the_pointer() {
        let pick = |text: &str, at: usize| {
            let range = word_range_at(text, at);
            text[range].to_string()
        };
        // Anywhere in the word, at its start and at its end too.
        assert_eq!(pick("Signature", 0), "Signature");
        assert_eq!(pick("Signature", 8), "Signature");
        assert_eq!(pick("Signature", 9), "Signature");
        assert_eq!(pick("My work signature", 3), "work");
        assert_eq!(pick("My work signature", 7), "work");
        // A run of spaces, or one punctuation mark, away from a word's end.
        assert_eq!(pick("one   two", 4), "   ");
        assert_eq!(pick("a..b", 2), ".");
        assert_eq!(pick("mira.kovac@northwind.studio", 5), "kovac");
        // An address splits where ⌥→ stops.
        assert_eq!(pick("mira.kovac@northwind.studio", 13), "northwind");
        // An apostrophe stays in its word, and emoji and accents are letters.
        assert_eq!(pick("don't stop", 2), "don't");
        assert_eq!(pick("café ☕", 1), "café");
        assert_eq!(pick("", 0), "");
    }

    #[test]
    fn a_word_drag_grows_by_whole_words_either_way() {
        // Double-clicked "two" in "one two three" (4..7).
        assert_eq!(word_drag(4..7, 8..13), (4..13, false));
        assert_eq!(word_drag(4..7, 0..3), (0..7, true));
        assert_eq!(word_drag(4..7, 4..7), (4..7, false));
    }

    #[test]
    fn words_in_plain_text() {
        let (right, left) = stops("Lunch on Friday");
        assert_eq!(right, ["Lunch", "Lunch on", "Lunch on Friday"]);
        assert_eq!(left, ["Friday", "on Friday", "Lunch on Friday"]);
    }

    #[test]
    fn spaces_between_words_are_skipped_whole() {
        assert_eq!(word_end("one   two", 3), 9);
        assert_eq!(word_start("one   two", 6), 0);
        // Leading and trailing spaces.
        assert_eq!(word_end("  hi  ", 0), 4);
        assert_eq!(word_end("  hi  ", 4), 6);
        assert_eq!(word_start("  hi  ", 6), 2);
        assert_eq!(word_start("  hi  ", 2), 0);
    }

    #[test]
    fn an_address_stops_at_each_part() {
        let (right, left) = stops("mira.kovac@northwind.studio");
        assert_eq!(
            right,
            [
                "mira",
                "mira.kovac",
                "mira.kovac@northwind",
                "mira.kovac@northwind.studio"
            ]
        );
        assert_eq!(
            left,
            [
                "studio",
                "northwind.studio",
                "kovac@northwind.studio",
                "mira.kovac@northwind.studio"
            ]
        );
        assert_eq!(word_end("first_last+tag@x-y.io", 0), 5);
        assert_eq!(word_end("first_last+tag@x-y.io", 5), 10);
        assert_eq!(word_end("first_last+tag@x-y.io", 10), 14);
        assert_eq!(word_end("first_last+tag@x-y.io", 14), 16);
    }

    #[test]
    fn punctuation_ends_a_word_and_is_skipped() {
        let (right, _) = stops("Re: lunch, maybe?");
        assert_eq!(
            right,
            ["Re", "Re: lunch", "Re: lunch, maybe", "Re: lunch, maybe?"]
        );
        assert_eq!(word_start("Re: lunch", 4), 0);
        // Only punctuation: one step to either end.
        assert_eq!(word_end("...", 0), 3);
        assert_eq!(word_start("...", 3), 0);
        // Dashes and quotes beyond ASCII.
        assert_eq!(word_end("yes—no", 0), 3);
        assert_eq!(word_end("«oui»", 0), "«oui".len());
    }

    #[test]
    fn an_apostrophe_inside_a_word_stays_in_it() {
        assert_eq!(word_end("don't go", 0), 5);
        assert_eq!(word_end("it’s late", 0), "it’s".len());
        assert_eq!(word_start("don't", 5), 0);
        // Not between letters: punctuation.
        assert_eq!(word_end("'quoted'", 0), 7);
    }

    #[test]
    fn accents_emoji_and_other_scripts_stay_whole() {
        // Composed and decomposed accents.
        let (right, left) = stops("Café cafe\u{301} Zürich");
        assert_eq!(
            right,
            ["Café", "Café cafe\u{301}", "Café cafe\u{301} Zürich"]
        );
        assert_eq!(
            left,
            ["Zürich", "cafe\u{301} Zürich", "Café cafe\u{301} Zürich"]
        );
        // An emoji (several code points) is a word, never split.
        let text = "hi 👋🏽 there 👨‍👩‍👧";
        let (right, _) = stops(text);
        assert_eq!(right, ["hi", "hi 👋🏽", "hi 👋🏽 there", text]);
        for (at, _) in text.char_indices() {
            assert!(text.is_char_boundary(word_end(text, at)));
            assert!(text.is_char_boundary(word_start(text, at)));
        }
        assert_eq!(stops("Привет мир").0, ["Привет", "Привет мир"]);
        assert_eq!(stops("").0, Vec::<&str>::new());
        assert_eq!(word_start("", 0), 0);
        assert_eq!(word_end("", 0), 0);
    }

    fn caret(text: &str, selected: Range<usize>, cursor: usize) -> Caret<'_> {
        Caret {
            text,
            selected,
            cursor,
            secret: false,
        }
    }

    #[test]
    fn word_keys_move_from_the_caret() {
        let text = "Lunch on Friday";
        let at = |cursor| caret(text, cursor..cursor, cursor);
        assert_eq!(at(7).edit(Motion::WordLeft), Edit::MoveTo(6));
        assert_eq!(at(6).edit(Motion::WordLeft), Edit::MoveTo(0));
        assert_eq!(at(0).edit(Motion::WordLeft), Edit::MoveTo(0));
        assert_eq!(at(7).edit(Motion::WordRight), Edit::MoveTo(8));
        assert_eq!(at(8).edit(Motion::WordRight), Edit::MoveTo(15));
        assert_eq!(at(15).edit(Motion::WordRight), Edit::MoveTo(15));
        assert_eq!(at(7).edit(Motion::SelectWordLeft), Edit::SelectTo(6));
        assert_eq!(at(7).edit(Motion::SelectWordRight), Edit::SelectTo(8));
        assert_eq!(at(7).edit(Motion::SelectToStart), Edit::SelectTo(0));
        assert_eq!(at(7).edit(Motion::SelectToEnd), Edit::SelectTo(15));
    }

    #[test]
    fn a_selection_gives_way_at_the_side_the_key_points_to() {
        // "on" selected, the caret at either end.
        let text = "Lunch on Friday";
        for cursor in [6, 8] {
            let c = caret(text, 6..8, cursor);
            assert_eq!(c.edit(Motion::WordLeft), Edit::MoveTo(0));
            assert_eq!(c.edit(Motion::WordRight), Edit::MoveTo(15));
            // Deleting takes the selection, nothing more.
            for motion in [
                Motion::DeleteWordLeft,
                Motion::DeleteWordRight,
                Motion::DeleteToStart,
                Motion::DeleteToEnd,
            ] {
                assert_eq!(c.edit(motion), Edit::Remove(6..8));
            }
        }
        // Inside a word, ⌥← and ⌥→ go to its own ends.
        let c = caret(text, 1..3, 3);
        assert_eq!(c.edit(Motion::WordLeft), Edit::MoveTo(0));
        assert_eq!(c.edit(Motion::WordRight), Edit::MoveTo(5));
    }

    #[test]
    fn delete_keys_take_a_word_or_the_rest_of_the_line() {
        let text = "mira.kovac@north";
        let at = |cursor| caret(text, cursor..cursor, cursor);
        assert_eq!(at(16).edit(Motion::DeleteWordLeft), Edit::Remove(11..16));
        assert_eq!(at(11).edit(Motion::DeleteWordLeft), Edit::Remove(5..11));
        assert_eq!(at(0).edit(Motion::DeleteWordRight), Edit::Remove(0..4));
        assert_eq!(at(4).edit(Motion::DeleteWordRight), Edit::Remove(4..10));
        assert_eq!(at(10).edit(Motion::DeleteToStart), Edit::Remove(0..10));
        assert_eq!(at(10).edit(Motion::DeleteToEnd), Edit::Remove(10..16));
        // At the end, nothing to delete forward.
        assert_eq!(at(16).edit(Motion::DeleteWordRight), Edit::Nothing);
        assert_eq!(at(16).edit(Motion::DeleteToEnd), Edit::Nothing);
    }

    #[test]
    fn deleting_back_from_the_start_is_left_to_the_parent() {
        // As Backspace there: a recipient field takes its last pill back as text, and
        // never deletes it. With text after the caret, the parent leaves it be.
        for text in ["", "next"] {
            let c = caret(text, 0..0, 0);
            assert_eq!(c.edit(Motion::DeleteWordLeft), Edit::AtStart);
            assert_eq!(c.edit(Motion::DeleteToStart), Edit::AtStart);
        }
        // Not when something is selected: that goes, as typed text.
        assert_eq!(
            caret("next", 0..2, 0).edit(Motion::DeleteWordLeft),
            Edit::Remove(0..2)
        );
    }

    #[test]
    fn a_password_is_one_word() {
        let text = "correct horse.battery";
        let at = |cursor| Caret {
            text,
            selected: cursor..cursor,
            cursor,
            secret: true,
        };
        assert_eq!(at(10).edit(Motion::WordLeft), Edit::MoveTo(0));
        assert_eq!(at(10).edit(Motion::WordRight), Edit::MoveTo(text.len()));
        assert_eq!(at(10).edit(Motion::DeleteWordLeft), Edit::Remove(0..10));
        assert_eq!(
            at(10).edit(Motion::DeleteWordRight),
            Edit::Remove(10..text.len())
        );
        assert_eq!(at(10).edit(Motion::SelectWordLeft), Edit::SelectTo(0));
    }

    #[test]
    fn a_selection_grows_and_shrinks_from_its_anchor() {
        // Caret at 6 going right, then back past the anchor.
        assert_eq!(extend(6..6, false, 8), (6..8, false));
        assert_eq!(extend(6..8, false, 15), (6..15, false));
        assert_eq!(extend(6..15, false, 0), (0..6, true));
        assert_eq!(extend(0..6, true, 3), (3..6, true));
        assert_eq!(extend(3..6, true, 9), (6..9, false));
        assert_eq!(extend(6..9, false, 6), (6..6, false));
    }
}
