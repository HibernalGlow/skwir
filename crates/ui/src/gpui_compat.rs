//! Compatibility shim for Skwir's vendored Zed GPUI patch APIs when compiling
//! `skwir-ui` against upstream `gpui-fast 0.1.25`.
//!
//! Keeps `skwir-ui` building on a single unmodified `gpui-fast` instance across
//! NSH and Skwir (`NSH-90`). Platform-native clipboard files and idle inhibit
//! already live in `skwir-platform`.

use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Action, AnyView, App, Application, Bounds, DefiniteLength, ElementId, FillOptions, FillRule,
    Font, FontId, Hsla, Hitbox, IntoElement, KeyBinding, KeyDownEvent, Length, ListState, Menu,
    Pixels, RenderGlyphParams, RenderImage, ScrollHandle, ShapedLine, ShapedRun, SharedString,
    Size, Stateful, Styled, StyledText, TextLayout, TextSystem, Tiling, Window, point, px, size,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Live {
    #[default]
    Off,
    Polite,
    Assertive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayoutDirection {
    #[default]
    LeftToRight,
    RightToLeft,
}

impl LayoutDirection {
    pub fn is_rtl(self) -> bool {
        matches!(self, Self::RightToLeft)
    }
    pub fn of_text(_text: &str) -> Option<Self> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextDirection {
    #[default]
    Auto,
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InlineBox {
    pub width: Pixels,
    pub ascent: Pixels,
    pub descent: Pixels,
}

impl InlineBox {
    pub fn new(width: Pixels, ascent: Pixels, descent: Pixels) -> Self {
        Self {
            width,
            ascent,
            descent,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RunPosition {
    #[default]
    Baseline,
    Superscript,
    Subscript,
    Reduced,
    Inline(InlineBox),
}

#[derive(Clone, Debug, Default)]
pub struct ExternalDragIcon {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub scale: f32,
    pub rgba: Vec<u8>,
}

pub type NameFor = Arc<dyn Fn(&Path, &OsStr) -> PathBuf + Send + Sync + 'static>;

#[derive(Debug, Default)]
pub struct WriteOutcome {
    pub written: Vec<PathBuf>,
    pub failed: Vec<anyhow::Error>,
}

#[derive(Clone, Debug, Default)]
pub struct PromisedFiles;

impl PromisedFiles {
    pub fn keeper(&self) -> PromiseKeeper {
        PromiseKeeper::Platform(self.clone())
    }

    pub fn write_into(
        &self,
        _dest: PathBuf,
        _name_for: NameFor,
    ) -> impl std::future::Future<Output = WriteOutcome> + Send + 'static {
        async { WriteOutcome::default() }
    }
}

#[derive(Clone, Debug)]
pub enum PromiseKeeper {
    Ark { service: String, path: String },
    Platform(PromisedFiles),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowTag {
    pub tag: SharedString,
    pub description: SharedString,
}

pub fn fit_content(limit: impl Into<DefiniteLength>) -> Length {
    Length::Definite(limit.into())
}

pub trait WindowCompatExt {
    fn layout_direction(&self) -> LayoutDirection {
        LayoutDirection::LeftToRight
    }
    fn snap_to_device_pixels(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        bounds
    }
    fn tiling(&self) -> Tiling {
        Tiling::default()
    }
    fn element_ink(&self) -> Option<Hsla> {
        None
    }
    fn with_element_ink<R>(&mut self, _ink: Option<Hsla>, f: impl FnOnce(&mut Self) -> R) -> R {
        f(self)
    }
    fn activate_window_with_token(&mut self, _token: Option<&str>) {}
    fn key_down_event(&self) -> Option<KeyDownEvent> {
        None
    }
    fn paint_around(
        &mut self,
        _square: Bounds<Pixels>,
        _bounds: Bounds<Pixels>,
        _corners: gpui::Corners<Pixels>,
        _color: Hsla,
        _under: f32,
    ) {
    }
    fn is_being_resized(&self) -> bool {
        false
    }
    fn set_a11y_language(&mut self, _language: Option<String>) {}
    fn tag(&self) -> Option<WindowTag> {
        None
    }
    fn set_tag(&mut self, _tag: WindowTag) {}
}

impl WindowCompatExt for Window {
    fn activate_window_with_token(&mut self, _token: Option<&str>) {
        self.activate_window();
    }
}

pub trait AppCompatExt {
    fn has_active_drag_of<T: 'static>(&self) -> bool {
        false
    }
    fn on_validate_menu_action(&mut self, _f: fn(&dyn Action, &mut App) -> Option<bool>) {}
    fn menu_action_by_key(&self) -> bool {
        false
    }
    fn set_key_sequence_timeout(&mut self, _timeout: Option<Duration>) {}
    fn drop_svg(&mut self, _path: &str, _window: Option<&mut Window>) {}
    fn hide_cursor_until_mouse_moves(&mut self) {}
}

impl AppCompatExt for App {}

pub trait ApplicationCompatExt {
    fn on_should_quit(&self, _f: impl Fn(&mut App) -> bool + 'static) {}
}

impl ApplicationCompatExt for Application {}

pub trait ScrollHandleCompatExt {
    fn direction(&self) -> LayoutDirection {
        LayoutDirection::LeftToRight
    }
}

impl ScrollHandleCompatExt for ScrollHandle {}

pub trait StatefulCompatExt: Sized {
    fn aria_live(self, _live: Live) -> Self {
        self
    }
    fn aria_modal(self) -> Self {
        self
    }
    fn aria_active_descendant_for(self, _id: impl Into<ElementId>) -> Self {
        self
    }
    fn aria_multiselectable(self) -> Self {
        self
    }
    fn optional_tooltip(
        self,
        _build: impl Fn(&mut Window, &mut App) -> Option<AnyView> + 'static,
    ) -> Self {
        self
    }
}

impl<E> StatefulCompatExt for Stateful<E> where E: IntoElement {}

pub trait StyledCompatExt: Sized {
    fn ground(self, _bg: Hsla, _ink: Hsla) -> Self {
        self
    }
    fn layout_direction(self, _direction: LayoutDirection) -> Self {
        self
    }
    fn text_direction(self, _direction: TextDirection) -> Self {
        self
    }
}

impl<E: Styled> StyledCompatExt for E {}

pub trait StyledTextCompatExt: Sized {
    fn with_said(self, _said: impl Into<SharedString>) -> Self {
        self
    }
}

impl StyledTextCompatExt for StyledText {}

pub trait MenuCompatExt: Sized {
    fn window_menu(self, _enabled: bool) -> Self {
        self
    }
}

impl MenuCompatExt for Menu {}

pub trait ListStateCompatExt {
    fn set_overdraw(&self, _overdraw: Pixels) {}
}

impl ListStateCompatExt for ListState {}

pub trait HitboxCompatExt {
    fn is_frontmost(&self, _window: &Window) -> bool {
        true
    }
}

impl HitboxCompatExt for Hitbox {}

pub trait FillOptionsCompatExt: Sized {
    fn with_fill_rule(self, _rule: FillRule) -> Self {
        self
    }
}

impl FillOptionsCompatExt for FillOptions {}

pub trait TextSystemCompatExt {
    fn font_id(&self, font: &Font) -> anyhow::Result<FontId>;
    fn raster_bounds(
        &self,
        _params: &RenderGlyphParams,
    ) -> anyhow::Result<Bounds<gpui::DevicePixels>> {
        Ok(Bounds::new(
            point(gpui::DevicePixels(0), gpui::DevicePixels(0)),
            size(gpui::DevicePixels(0), gpui::DevicePixels(0)),
        ))
    }
    fn rasterize_glyph(
        &self,
        _params: &RenderGlyphParams,
    ) -> anyhow::Result<(Size<gpui::DevicePixels>, Vec<u8>)> {
        Ok((size(gpui::DevicePixels(0), gpui::DevicePixels(0)), Vec::new()))
    }
    fn set_language(&self, _language: Option<&str>) {}
}

impl TextSystemCompatExt for TextSystem {
    fn font_id(&self, font: &Font) -> anyhow::Result<FontId> {
        Ok(self.resolve_font(font))
    }
}

pub trait TextLayoutCompatExt {
    fn inline_boxes(&self) -> Vec<(usize, Bounds<Pixels>)> {
        Vec::new()
    }
    fn row_bounds_for_index(&self, index: usize) -> Option<Bounds<Pixels>> {
        let _ = index;
        None
    }
    fn row_edges(&self) -> Vec<Pixels> {
        Vec::new()
    }
}

impl TextLayoutCompatExt for TextLayout {}

pub trait ShapedLineCompatExt {
    fn has_right_to_left(&self) -> bool {
        false
    }
    fn is_right_to_left(&self) -> bool {
        false
    }
    fn index_left_of(&self, index: usize) -> Option<usize> {
        index.checked_sub(1)
    }
    fn index_right_of(&self, index: usize) -> Option<usize> {
        Some(index.saturating_add(1))
    }
    fn selection_ranges(&self, range: Range<usize>) -> Vec<Range<Pixels>> {
        let _ = range;
        Vec::new()
    }
}

impl ShapedLineCompatExt for ShapedLine {}

pub trait ShapedRunCompatExt {
    fn font_size(&self, fallback: Pixels) -> Pixels {
        fallback
    }
}

impl ShapedRunCompatExt for ShapedRun {}

pub trait RenderImageCompatExt: Sized {
    fn into_frames(self) -> Vec<image::Frame> {
        Vec::new()
    }
}

impl RenderImageCompatExt for RenderImage {}

pub trait FileDragPathsCompatExt: Sized {
    fn with_icon(self, _icon: Arc<ExternalDragIcon>) -> Self {
        self
    }
}

impl FileDragPathsCompatExt for gpui::FileDragPaths {}

fn intern_keystrokes(keystrokes: String) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashSet::new()));
    let mut set = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = set.get(keystrokes.as_str()) {
        return existing;
    }
    let leaked: &'static str = Box::leak(keystrokes.into_boxed_str());
    set.insert(leaked);
    leaked
}

pub trait KeyBindingCompatExt: Sized {
    fn new_for_os(
        keystroke: impl Into<String>,
        action: impl Action,
        context: Option<&str>,
        os: gpui::OperatingSystem,
    ) -> Result<KeyBinding, anyhow::Error> {
        let keystroke = keystroke.into();
        if let Some(context) = context {
            gpui::KeyBindingContextPredicate::parse(context).map_err(|_| {
                anyhow::Error::from(gpui::InvalidKeystrokeError {
                    keystroke: keystroke.clone(),
                })
            })?;
        }
        let mut normalized = Vec::new();
        for source in keystroke.split_whitespace() {
            let parsed = gpui::Keystroke::parse_with_os(source, os)?;
            let static_chord = intern_keystrokes(parsed.unparse(os));
            // Verify static parse succeeds before calling `KeyBinding::new`, which unwraps.
            gpui::Keystroke::parse(static_chord)?;
            normalized.push(static_chord);
        }
        let static_keystrokes = if normalized.len() == 1 {
            normalized[0]
        } else {
            intern_keystrokes(normalized.join(" "))
        };
        Ok(KeyBinding::new(static_keystrokes, action, context))
    }
}

impl KeyBindingCompatExt for KeyBinding {}

#[cfg(test)]
mod tests {
    use super::KeyBindingCompatExt;
    use gpui::{KeyBinding, NoAction, OperatingSystem};

    #[test]
    fn new_for_os_resolves_secondary_for_each_os() {
        let mac = KeyBinding::new_for_os("secondary-z", NoAction, Some("TextInput"), OperatingSystem::Mac)
            .expect("mac secondary-z parses");
        assert_eq!(mac.keystrokes()[0].unparse(OperatingSystem::Mac), "cmd-z");

        let linux = KeyBinding::new_for_os("secondary-z", NoAction, Some("TextInput"), OperatingSystem::Linux)
            .expect("linux secondary-z parses");
        assert_eq!(linux.keystrokes()[0].unparse(OperatingSystem::Linux), "ctrl-z");

        let win = KeyBinding::new_for_os("secondary-shift-z", NoAction, None, OperatingSystem::Windows)
            .expect("windows secondary-shift-z parses");
        assert_eq!(win.keystrokes()[0].unparse(OperatingSystem::Windows), "ctrl-shift-z");
    }

    #[test]
    fn new_for_os_handles_dash_key_and_chords() {
        let dash = KeyBinding::new_for_os("secondary--", NoAction, None, OperatingSystem::Mac)
            .expect("secondary-- parses");
        assert_eq!(dash.keystrokes()[0].unparse(OperatingSystem::Mac), "cmd--");

        let chord = KeyBinding::new_for_os("secondary-c g", NoAction, None, OperatingSystem::Mac)
            .expect("chord parses");
        assert_eq!(chord.keystrokes().len(), 2);
        assert_eq!(chord.keystrokes()[0].unparse(OperatingSystem::Mac), "cmd-c");
        assert_eq!(chord.keystrokes()[1].unparse(OperatingSystem::Mac), "g");
    }

    #[test]
    fn new_for_os_returns_err_instead_of_panicking() {
        assert!(KeyBinding::new_for_os("bad-key-combo", NoAction, None, OperatingSystem::Mac).is_err());
    }
}
