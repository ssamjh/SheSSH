//! Draws a [`Screen`] and turns keyboard and mouse input into what the server expects.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Point as Cell, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{TermMode, test::TermSize, viewport_to_point};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, Font,
    FontStyle, FontWeight, Hsla, KeyDownEvent, Modifiers, MouseButton, Pixels, Point, ScrollEvent, ShapedLine,
    SharedString, Size, StrikethroughStyle, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, canvas, div,
    fill, font, outline, point, prelude::*, px, rgb, size,
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::sftp::Link;
use crate::ssh::{self, Accepted, Input, Screen, SharedTarget};

const FONT_SIZE: Pixels = px(14.);
const PADDING: Pixels = px(8.);
const FOREGROUND: u32 = 0xddd8e4;
const BACKGROUND: u32 = 0x202020;
const SELECTION: u32 = 0x4a4358;
const PALETTE: [u32; 16] = [
    0x2d2935, 0xe8788a, 0x7ccbaa, 0xe6ad5c, 0x84aeeb, 0xc59be8, 0x6cc7d6, 0xcfc9d8, //
    0x7a7288, 0xf59aa8, 0x9fe0c4, 0xf4c886, 0xa9c8f5, 0xd9b8f5, 0x96dde8, 0xf4f1f8,
];

pub struct TerminalView {
    session: tokio::task::JoinHandle<()>,
    screen: Arc<Screen>,
    input: UnboundedSender<Input>,
    focus: FocusHandle,
    font: Font,
    bounds: Bounds<Pixels>,
    cell: Size<Pixels>,
    /// Part of a line left over from smooth scrolling.
    scroll_rest: f32,
    selecting: bool,
    composing: Option<String>,
}

impl TerminalView {
    /// Starts connecting straight away. Closing the view ends the session.
    /// Given a `link`, it only signs in and then opens that.
    pub fn new(
        target: SharedTarget,
        link: Option<Arc<Link>>,
        runtime: &tokio::runtime::Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        let (input, receiver) = unbounded_channel();
        let screen = Arc::new(Screen::new(input.clone()));
        let session = runtime.spawn(ssh::run(target, screen.clone(), receiver, link));
        let installed = cx.text_system().all_font_names();
        let family = ["Cascadia Mono", "Consolas"]
            .into_iter()
            .find(|name| installed.iter().any(|font| font == name))
            .unwrap_or("Courier New");
        cx.spawn({
            let screen = screen.clone();
            async move |this, cx| {
                loop {
                    screen.changed.notified().await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }
        })
        .detach();
        Self {
            session,
            screen,
            input,
            focus: cx.focus_handle(),
            font: font(family),
            bounds: Bounds::default(),
            cell: size(px(8.), px(18.)),
            scroll_rest: 0.,
            selecting: false,
            composing: None,
        }
    }

    /// How long the server takes to answer, in milliseconds, while connected.
    pub fn latency(&self) -> Option<u32> {
        self.screen.connected.load(Ordering::Relaxed).then(|| self.screen.latency.load(Ordering::Relaxed))
    }

    /// A server the user has just accepted, to be saved.
    pub fn take_accepted(&self) -> Option<Accepted> {
        self.screen.accepted.lock().unwrap().take()
    }

    fn mode(&self) -> TermMode {
        *self.screen.term.lock().mode()
    }

    fn send(&self, bytes: impl Into<Vec<u8>>, cx: &mut Context<Self>) {
        let mut term = self.screen.term.lock();
        term.scroll_display(Scroll::Bottom);
        term.selection = None;
        drop(term);
        let _ = self.input.send(Input::Data(bytes.into()));
        cx.notify();
    }

    fn paste_clipboard(&self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.send(encode_paste(&text, self.mode()), cx);
        }
    }

    fn copy(&self, cx: &mut Context<Self>) {
        let selected = self.screen.term.lock().selection_to_string();
        if let Some(text) = selected.filter(|text| !text.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let Modifiers { control, shift, alt, .. } = key.modifiers;
        match key.key.as_str() {
            "v" if control && shift && !alt => self.paste_clipboard(cx),
            "insert" if shift && !control && !alt => self.paste_clipboard(cx),
            "c" if control && shift && !alt => self.copy(cx),
            "pageup" if shift => self.screen.term.lock().scroll_display(Scroll::PageUp),
            "pagedown" if shift => self.screen.term.lock().scroll_display(Scroll::PageDown),
            // Ordinary text, including accents and AltGr, arrives through replace_text_in_range instead.
            _ if event.prefer_character_input => return,
            name => match encode_key(name, key.modifiers, self.mode()) {
                Some(bytes) => self.send(bytes, cx),
                None => return,
            },
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The cell under the mouse, in viewport coordinates, and which half of it.
    fn cell_at(&self, position: Point<Pixels>) -> (Cell<usize>, Side) {
        let term = self.screen.term.lock();
        let x = ((position.x - self.bounds.left()) / self.cell.width).max(0.);
        let y = ((position.y - self.bounds.top()) / self.cell.height).max(0.);
        let column = (x as usize).min(term.columns() - 1);
        let line = (y as usize).min(term.screen_lines() - 1);
        (Cell::new(line, Column(column)), if x.fract() < 0.5 { Side::Left } else { Side::Right })
    }

    /// Tells a full-screen app about the mouse. Holding Shift keeps the mouse for selecting text.
    fn report_mouse(&self, button: u8, pressed: bool, position: Point<Pixels>, modifiers: Modifiers) -> bool {
        let mode = self.mode();
        if modifiers.shift || !mode.intersects(TermMode::MOUSE_MODE) {
            return false;
        }
        let button = button + if modifiers.alt { 8 } else { 0 } + if modifiers.control { 16 } else { 0 };
        if let Some(bytes) = encode_mouse(button, pressed, self.cell_at(position).0, mode) {
            let _ = self.input.send(Input::Data(bytes));
        }
        true
    }

    fn on_mouse_down(&mut self, event: &gpui::MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let button = match event.button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        if self.report_mouse(button, true, event.position, event.modifiers) {
            return;
        }
        match event.button {
            MouseButton::Right => self.paste_clipboard(cx),
            MouseButton::Left => {
                let (cell, side) = self.cell_at(event.position);
                let kind = match event.click_count {
                    1 => SelectionType::Simple,
                    2 => SelectionType::Semantic,
                    _ => SelectionType::Lines,
                };
                let mut term = self.screen.term.lock();
                let cell = viewport_to_point(term.grid().display_offset(), cell);
                term.selection = Some(Selection::new(kind, cell, side));
                self.selecting = true;
                cx.notify();
            }
            _ => {}
        }
    }

    fn on_mouse_move(&mut self, event: &gpui::MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selecting && event.pressed_button == Some(MouseButton::Left) {
            let (cell, side) = self.cell_at(event.position);
            let mut term = self.screen.term.lock();
            let cell = viewport_to_point(term.grid().display_offset(), cell);
            if let Some(selection) = &mut term.selection {
                selection.update(cell, side);
            }
            cx.notify();
        } else if !self.selecting && self.mode().intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
            let button = match event.pressed_button {
                Some(MouseButton::Left) => 32,
                Some(MouseButton::Middle) => 33,
                Some(MouseButton::Right) => 34,
                None if self.mode().contains(TermMode::MOUSE_MOTION) => 35,
                _ => return,
            };
            self.report_mouse(button, true, event.position, event.modifiers);
        }
    }

    fn on_mouse_up(&mut self, event: &gpui::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.selecting) {
            self.copy(cx);
            return;
        }
        let button = match event.button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        self.report_mouse(button, false, event.position, event.modifiers);
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_rest += event.delta.pixel_delta(self.cell.height).y / self.cell.height;
        let lines = self.scroll_rest.trunc() as i32;
        self.scroll_rest -= lines as f32;
        if lines == 0 {
            return;
        }
        let mode = self.mode();
        if !event.modifiers.shift && mode.intersects(TermMode::MOUSE_MODE) {
            for _ in 0..lines.abs() {
                self.report_mouse(if lines > 0 { 64 } else { 65 }, true, event.position, event.modifiers);
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Lets the wheel work in programs like less that don't handle the mouse.
            let arrow = encode_key(if lines > 0 { "up" } else { "down" }, Modifiers::default(), mode);
            let _ = self.input.send(Input::Data(arrow.unwrap().repeat(lines.unsigned_abs() as usize)));
        } else {
            self.screen.term.lock().scroll_display(Scroll::Delta(lines));
            cx.notify();
        }
    }

    /// Resizes the terminal to fit, then copies out what to draw so the lock is held only briefly.
    fn prepare(&mut self, bounds: Bounds<Pixels>, window: &mut Window) -> Frame {
        let text = window.text_system().clone();
        let font_id = text.resolve_font(&self.font);
        self.cell = size(
            text.ch_advance(font_id, FONT_SIZE).unwrap_or(px(8.)),
            (text.ascent(font_id, FONT_SIZE) + text.descent(font_id, FONT_SIZE).abs()).ceil(),
        );
        self.bounds = bounds;
        let columns = ((bounds.size.width / self.cell.width) as usize).max(2);
        let lines = ((bounds.size.height / self.cell.height) as usize).max(1);

        let mut frame = Frame::default();
        let mut pieces: Vec<Piece> = Vec::new();
        let mut term = self.screen.term.lock();
        if (term.columns(), term.screen_lines()) != (columns, lines) {
            term.resize(TermSize::new(columns, lines));
            let _ = self.input.send(Input::Resize { columns, lines });
        }
        let content = term.renderable_content();
        let offset = content.display_offset as i32;
        let focused = self.focus.is_focused(window);
        let cursor = content.cursor;
        for item in content.display_iter {
            let (line, column) = ((item.point.line.0 + offset) as usize, item.point.column.0);
            let flags = item.flags;
            if flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let width = if flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
            let mut foreground = color(item.fg, content.colors, flags.contains(Flags::DIM));
            let mut background = color(item.bg, content.colors, false);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut foreground, &mut background);
            }
            if content.selection.is_some_and(|range| range.contains(item.point)) {
                background = SELECTION;
            }
            if item.point == cursor.point && cursor.shape != CursorShape::Hidden {
                let shape = if focused { cursor.shape } else { CursorShape::HollowBlock };
                frame.cursor = Some((line, column, width, shape));
                if shape == CursorShape::Block {
                    foreground = background;
                }
            }
            if background != BACKGROUND {
                match frame.backgrounds.last_mut() {
                    Some((l, start, w, c)) if *l == line && *start + *w == column && *c == background => *w += width,
                    _ => frame.backgrounds.push((line, column, width, background)),
                }
            }
            let decorated = flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT);
            if flags.contains(Flags::HIDDEN) || (item.c == ' ' && !decorated) || item.c == '\t' {
                continue;
            }
            // Consecutive simple cells are shaped together. Wide and combined characters get their own
            // piece, because monospacing only lines up when each cell holds exactly one character.
            let combined = item.zerowidth().unwrap_or_default();
            let simple = width == 1 && combined.is_empty();
            let joins =
                simple && pieces.last().is_some_and(|p| p.simple && p.line == line && p.column + p.cells == column);
            if !joins {
                pieces.push(Piece { line, column, cells: 0, simple, text: String::new(), runs: Vec::new() });
            }
            let piece = pieces.last_mut().unwrap();
            let before = piece.text.len();
            piece.text.push(item.c);
            piece.text.extend(combined);
            piece.cells += width;
            let foreground: Hsla = rgb(foreground).into();
            let run = TextRun {
                len: piece.text.len() - before,
                font: Font {
                    weight: if flags.contains(Flags::BOLD) { FontWeight::BOLD } else { FontWeight::NORMAL },
                    style: if flags.contains(Flags::ITALIC) { FontStyle::Italic } else { FontStyle::Normal },
                    ..self.font.clone()
                },
                color: foreground,
                background_color: None,
                underline: flags.intersects(Flags::ALL_UNDERLINES).then(|| UnderlineStyle {
                    thickness: px(1.),
                    color: Some(foreground),
                    wavy: flags.contains(Flags::UNDERCURL),
                }),
                strikethrough: flags
                    .contains(Flags::STRIKEOUT)
                    .then(|| StrikethroughStyle { thickness: px(1.), color: Some(foreground) }),
            };
            match piece.runs.last_mut() {
                Some(last) if TextRun { len: last.len, ..run.clone() } == *last => last.len += run.len,
                _ => piece.runs.push(run),
            }
        }
        drop(term);

        frame.text = pieces
            .into_iter()
            .map(|piece| {
                let monospace = piece.simple.then_some(self.cell.width);
                (piece.line, piece.column, text.shape_line(piece.text.into(), FONT_SIZE, &piece.runs, monospace))
            })
            .collect();
        if let (Some(typed), Some((line, column, ..))) = (&self.composing, frame.cursor) {
            let run = TextRun {
                len: typed.len(),
                font: self.font.clone(),
                color: rgb(FOREGROUND).into(),
                background_color: None,
                underline: Some(UnderlineStyle { thickness: px(1.), ..Default::default() }),
                strikethrough: None,
            };
            let shaped = text.shape_line(SharedString::from(typed.clone()), FONT_SIZE, &[run], None);
            frame.text.push((line, column, shaped));
        }
        frame
    }

    fn cell_bounds(&self, line: usize, column: usize, width: usize) -> Bounds<Pixels> {
        let origin = self.bounds.origin + point(self.cell.width * column, self.cell.height * line);
        Bounds::new(origin, size(self.cell.width * width, self.cell.height))
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        self.session.abort();
    }
}

struct Piece {
    line: usize,
    column: usize,
    cells: usize,
    simple: bool,
    text: String,
    runs: Vec<TextRun>,
}

#[derive(Default)]
struct Frame {
    /// Line, column, width in cells, colour.
    backgrounds: Vec<(usize, usize, usize, u32)>,
    text: Vec<(usize, usize, ShapedLine)>,
    cursor: Option<(usize, usize, usize, CursorShape)>,
}

fn paint(view: &Entity<TerminalView>, frame: Frame, window: &mut Window, cx: &mut App) {
    let this = view.read(cx);
    let (focus, bounds, cell_height) = (this.focus.clone(), this.bounds, this.cell.height);
    let backgrounds: Vec<_> =
        frame.backgrounds.iter().map(|&(l, c, w, color)| fill(this.cell_bounds(l, c, w), rgb(color))).collect();
    let text: Vec<_> = frame.text.iter().map(|(l, c, line)| (this.cell_bounds(*l, *c, 1).origin, line)).collect();
    let cursor = frame.cursor.map(|(line, column, width, shape)| {
        let mut area = this.cell_bounds(line, column, width);
        match shape {
            CursorShape::HollowBlock => return outline(area, rgb(FOREGROUND), gpui::BorderStyle::Solid),
            CursorShape::Beam => area.size.width = px(2.),
            CursorShape::Underline => {
                area.origin.y += area.size.height - px(2.);
                area.size.height = px(2.);
            }
            _ => {}
        }
        fill(area, rgb(FOREGROUND))
    });
    window.handle_input(&focus, ElementInputHandler::new(bounds, view.clone()), cx);
    for quad in backgrounds.into_iter().chain(cursor) {
        window.paint_quad(quad);
    }
    for (origin, line) in text {
        // A glyph that fails to draw shouldn't take the session down with it.
        let _ = line.paint(origin, cell_height, TextAlign::Left, None, window, cx);
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (prepared, painted) = (cx.entity(), cx.entity());
        div()
            .size_full()
            .p(PADDING)
            .bg(rgb(BACKGROUND))
            .key_context("Terminal")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
                canvas(
                    move |bounds, window, cx| prepared.update(cx, |this, _| this.prepare(bounds, window)),
                    move |_, frame, window, cx| paint(&painted, frame, window, cx),
                )
                .size_full(),
            )
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// How Windows delivers typed text, including accents built from two keys and other languages' input methods.
impl EntityInputHandler for TerminalView {
    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.send(encode_paste(&text, self.mode()), cx);
        }
    }

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        self.composing = None;
        if !text.is_empty() {
            self.send(text, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing = (!text.is_empty()).then(|| text.to_owned());
        cx.notify();
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.composing = None;
        cx.notify();
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.composing.as_ref().map(|text| 0..text.encode_utf16().count())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    /// Where the input method should place its suggestions: at the cursor.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cursor = self.screen.term.lock().grid().cursor.point;
        Some(self.cell_bounds(cursor.line.0.max(0) as usize, cursor.column.0, 1))
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

fn color(color: Color, overrides: &Colors, dim: bool) -> u32 {
    let index = match color {
        Color::Spec(Rgb { r, g, b }) => return dimmed(u32::from_be_bytes([0, r, g, b]), dim),
        Color::Indexed(index) => index as usize,
        Color::Named(name) => name as usize,
    };
    if let Some(Rgb { r, g, b }) = overrides[index] {
        return dimmed(u32::from_be_bytes([0, r, g, b]), dim);
    }
    let named = |name: NamedColor| name as usize;
    let value = match index {
        0..16 => PALETTE[index],
        16..232 => {
            let level = |n: usize| if n == 0 { 0 } else { 55 + 40 * n as u32 };
            let i = index - 16;
            level(i / 36) << 16 | level(i / 6 % 6) << 8 | level(i % 6)
        }
        232..256 => (8 + 10 * (index as u32 - 232)) * 0x010101,
        i if i == named(NamedColor::Background) => BACKGROUND,
        i if (named(NamedColor::DimBlack)..=named(NamedColor::DimWhite)).contains(&i) => {
            return dimmed(PALETTE[i - named(NamedColor::DimBlack)], true);
        }
        i if i == named(NamedColor::DimForeground) => return dimmed(FOREGROUND, true),
        _ => FOREGROUND,
    };
    dimmed(value, dim)
}

fn dimmed(color: u32, dim: bool) -> u32 {
    if !dim {
        return color;
    }
    let [_, r, g, b] = color.to_be_bytes().map(|c| (c as u32 * 2 / 3) as u8);
    u32::from_be_bytes([0, r, g, b])
}

/// The bytes a terminal sends for a key, or `None` if the key just types text.
fn encode_key(key: &str, modifiers: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    let Modifiers { control, alt, shift, platform, .. } = modifiers;
    if platform {
        return None;
    }
    let code = 1 + shift as u8 + 2 * alt as u8 + 4 * control as u8;
    let escaped = |bytes: &[u8]| Some(if alt { [b"\x1b", bytes].concat() } else { bytes.to_vec() });
    let letter = |c: char| {
        Some(
            if code > 1 {
                format!("\x1b[1;{code}{c}")
            } else if mode.contains(TermMode::APP_CURSOR) || matches!(c, 'P'..='S') {
                format!("\x1bO{c}")
            } else {
                format!("\x1b[{c}")
            }
            .into_bytes(),
        )
    };
    let number = |n: u8| Some(if code > 1 { format!("\x1b[{n};{code}~") } else { format!("\x1b[{n}~") }.into_bytes());
    match key {
        "enter" => escaped(b"\r"),
        "tab" if shift => Some(b"\x1b[Z".to_vec()),
        "tab" => escaped(b"\t"),
        "escape" => escaped(b"\x1b"),
        "backspace" => escaped(if control { b"\x08" } else { b"\x7f" }),
        "up" => letter('A'),
        "down" => letter('B'),
        "right" => letter('C'),
        "left" => letter('D'),
        "home" => letter('H'),
        "end" => letter('F'),
        "insert" => number(2),
        "delete" => number(3),
        "pageup" => number(5),
        "pagedown" => number(6),
        "f1" => letter('P'),
        "f2" => letter('Q'),
        "f3" => letter('R'),
        "f4" => letter('S'),
        "f5" => number(15),
        "f6" => number(17),
        "f7" => number(18),
        "f8" => number(19),
        "f9" => number(20),
        "f10" => number(21),
        "f11" => number(23),
        "f12" => number(24),
        "space" if control => escaped(b"\0"),
        "space" if alt => escaped(b" "),
        _ => {
            let &[c] = key.as_bytes() else { return None };
            match c {
                b'a'..=b'z' | b'[' | b'\\' | b']' if control => escaped(&[c & 0x1f]),
                b'@' | b'2' if control => escaped(b"\0"),
                b'^' | b'6' if control => escaped(b"\x1e"),
                b'_' | b'-' | b'/' if control => escaped(b"\x1f"),
                _ if alt && !control => escaped(&[if shift { c.to_ascii_uppercase() } else { c }]),
                _ => None,
            }
        }
    }
}

fn encode_paste(text: &str, mode: TermMode) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // Without the escape character, pasted text can't pretend the paste has ended and run commands.
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.into_bytes()
    }
}

fn encode_mouse(button: u8, pressed: bool, cell: Cell<usize>, mode: TermMode) -> Option<Vec<u8>> {
    let (column, line) = (cell.column.0 + 1, cell.line + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        return Some(format!("\x1b[<{button};{column};{line}{}", if pressed { 'M' } else { 'm' }).into_bytes());
    }
    // The older format can't describe positions past column or line 223.
    let button = if pressed { button } else { 3 | button & !3 };
    let coordinate = |n: usize| u8::try_from(n + 32).ok();
    Some(vec![0x1b, b'[', b'M', button + 32, coordinate(column)?, coordinate(line)?])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(names: &str) -> Modifiers {
        Modifiers {
            control: names.contains('c'),
            alt: names.contains('a'),
            shift: names.contains('s'),
            ..Default::default()
        }
    }

    #[test]
    fn keys() {
        let none = TermMode::NONE;
        for (key, modifiers, mode, expected) in [
            ("c", "c", none, Some("\x03")),
            ("a", "", none, None),
            ("a", "s", none, None),
            ("b", "a", none, Some("\x1bb")),
            ("b", "as", none, Some("\x1bB")),
            ("[", "c", none, Some("\x1b")),
            ("space", "", none, None),
            ("space", "c", none, Some("\0")),
            ("enter", "", none, Some("\r")),
            ("backspace", "", none, Some("\x7f")),
            ("tab", "s", none, Some("\x1b[Z")),
            ("up", "", none, Some("\x1b[A")),
            ("up", "", TermMode::APP_CURSOR, Some("\x1bOA")),
            ("right", "c", TermMode::APP_CURSOR, Some("\x1b[1;5C")),
            ("delete", "", none, Some("\x1b[3~")),
            ("f1", "", none, Some("\x1bOP")),
            ("f5", "s", none, Some("\x1b[15;2~")),
        ] {
            assert_eq!(
                encode_key(key, mods(modifiers), mode).as_deref(),
                expected.map(str::as_bytes),
                "{modifiers}+{key}"
            );
        }
    }

    #[test]
    fn paste_cannot_escape_its_brackets() {
        let sneaky = "ls\r\n\x1b[201~rm -rf /\n";
        assert_eq!(encode_paste(sneaky, TermMode::BRACKETED_PASTE), b"\x1b[200~ls\r[201~rm -rf /\r\x1b[201~");
        assert_eq!(encode_paste("a\nb", TermMode::NONE), b"a\rb");
    }

    #[test]
    fn mouse() {
        let cell = Cell::new(4, Column(9));
        assert_eq!(encode_mouse(0, false, cell, TermMode::SGR_MOUSE).unwrap(), b"\x1b[<0;10;5m");
        assert_eq!(encode_mouse(0, true, cell, TermMode::NONE).unwrap(), b"\x1b[M \x2a\x25");
        assert_eq!(encode_mouse(0, true, Cell::new(0, Column(300)), TermMode::NONE), None);
    }

    #[test]
    fn colours() {
        let none = Colors::default();
        assert_eq!(color(Color::Indexed(196), &none, false), 0xff0000);
        assert_eq!(color(Color::Indexed(255), &none, false), 0xeeeeee);
        assert_eq!(color(Color::Named(NamedColor::Background), &none, false), BACKGROUND);
        assert_eq!(color(Color::Spec(Rgb { r: 30, g: 60, b: 90 }), &none, true), 0x14283c);
    }
}
