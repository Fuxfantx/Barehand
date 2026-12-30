use alloc::sync::Arc;

use emath::{GuiRounding as _, Rect, TSTransform};
use epaint::text::{Galley, LayoutJob, TextWrapMode, cursor::CCursor};

use crate::{
    Align, Align2, AsIdSalt, AtomExt as _, AtomKind, Atoms, Color32, Context, CursorIcon,
    DragAndDrop, Event, EventFilter, FontId, FontSelection, Frame, IMEPurpose, Id, IdSalt,
    ImeEvent, IntoAtoms, IntoSizedResult, Key, KeyboardShortcut, Margin, Modifiers, NumExt as _,
    Painter, Pos2, Response, Sense, SizedAtomKind, TextBuffer, TextFormat, TextStyle, Ui, Vec2,
    Widget, WidgetAtom, WidgetInfo, WidgetWithState,
    class::{ClassName, Classes, HasClasses},
    epaint,
    os::OperatingSystem,
    output::OutputEvent,
    response,
    text_edit::state::TextEditCursorPurpose,
    text_selection::{
        self, CCursorRange, DraggedText, TextDragSource,
        text_cursor_state::cursor_rect,
        visuals::{
            SELECTION_PAD_X, append_selection_mesh, paint_selection_bands, row_at_y,
            selection_bands,
        },
    },
    vec2,
    widget_style::TextEditStyle,
};

use super::{TextEditOutput, TextEditState};

type LayouterFn<'t> = &'t mut dyn FnMut(&Ui, &dyn TextBuffer, f32) -> Arc<Galley>;

/// A text region that the user can edit the contents of.
///
/// See also [`Ui::text_edit_singleline`] and [`Ui::text_edit_multiline`].
///
/// Example:
///
/// ```
/// # egui::__run_test_ui(|ui| {
/// # let mut my_string = String::new();
/// let response = ui.add(egui::TextEdit::singleline(&mut my_string));
/// if response.changed() {
///     // …
/// }
/// if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
///     // …
/// }
/// # });
/// ```
///
/// To fill an [`Ui`] with a [`TextEdit`] use [`Ui::add_sized`]:
///
/// ```
/// # egui::__run_test_ui(|ui| {
/// # let mut my_string = String::new();
/// ui.add_sized(ui.available_size(), egui::TextEdit::multiline(&mut my_string));
/// # });
/// ```
///
///
/// You can also use [`TextEdit`] to show text that can be selected, but not edited.
/// To do so, pass in a `&mut` reference to a `&str`, for instance:
///
/// ```
/// fn selectable_text(ui: &mut egui::Ui, mut text: &str) {
///     ui.add(egui::TextEdit::multiline(&mut text));
/// }
/// ```
///
/// ## Advanced usage
/// See [`TextEdit::show`].
///
/// ## Other
/// The background color of a [`crate::TextEdit`] is [`crate::Visuals::text_edit_bg_color`] or can be set with [`crate::TextEdit::background_color`].
#[must_use = "You should put this widget in a ui with `ui.add(widget);`"]
pub struct TextEdit<'t> {
    text: &'t mut dyn TextBuffer,
    prefix: Atoms<'static>,
    suffix: Atoms<'static>,
    hint_text: Atoms<'static>,
    id: Option<Id>,
    id_salt: Option<IdSalt>,
    font_selection: FontSelection,
    text_color: Option<Color32>,
    layouter: Option<LayouterFn<'t>>,
    password: bool,
    frame: Option<Frame>,
    margin: Option<Margin>,
    multiline: bool,
    interactive: bool,
    desired_width: Option<f32>,
    desired_height_rows: usize,
    event_filter: EventFilter,
    cursor_at_end: bool,
    min_size: Vec2,
    align: Option<Align2>,
    text_center_y: Option<fn(&Galley) -> f32>,
    clip_text: bool,
    char_limit: usize,
    return_key: Option<KeyboardShortcut>,
    background_color: Option<Color32>,
    classes: Classes,
}

impl WidgetWithState for TextEdit<'_> {
    type State = TextEditState;
}

impl TextEdit<'_> {
    /// Present on a text edit whose buffer can't be edited.
    pub const CLASS_READ_ONLY: ClassName = ClassName::from_static("egui::text_edit::read_only");

    pub fn load_state(ctx: &Context, id: Id) -> Option<TextEditState> {
        TextEditState::load(ctx, id)
    }

    pub fn store_state(ctx: &Context, id: Id, state: TextEditState) {
        state.store(ctx, id);
    }
}

impl<'t> TextEdit<'t> {
    /// No newlines (`\n`) allowed. Pressing enter key will result in the [`TextEdit`] losing focus (`response.lost_focus`).
    pub fn singleline(text: &'t mut dyn TextBuffer) -> Self {
        Self {
            desired_height_rows: 1,
            multiline: false,
            clip_text: true,
            ..Self::multiline(text)
        }
    }

    /// A [`TextEdit`] for multiple lines. Pressing enter key will create a new line by default (can be changed with [`return_key`](TextEdit::return_key)).
    pub fn multiline(text: &'t mut dyn TextBuffer) -> Self {
        Self {
            text,
            prefix: Default::default(),
            suffix: Default::default(),
            hint_text: Default::default(),
            id: None,
            id_salt: None,
            font_selection: Default::default(),
            text_color: None,
            layouter: None,
            password: false,
            frame: None,
            margin: None,
            multiline: true,
            interactive: true,
            desired_width: None,
            desired_height_rows: 4,
            event_filter: EventFilter {
                // moving the cursor is really important
                horizontal_arrows: true,
                vertical_arrows: true,
                tab: false, // tab is used to change focus, not to insert a tab character
                ..Default::default()
            },
            cursor_at_end: true,
            min_size: Vec2::ZERO,
            align: None,
            text_center_y: None,
            clip_text: false,
            char_limit: usize::MAX,
            return_key: Some(KeyboardShortcut::new(Modifiers::NONE, Key::Enter)),
            background_color: None,
            classes: Classes::default(),
        }
    }

    /// Build a [`TextEdit`] focused on code editing.
    /// By default it comes with:
    /// - monospaced font
    /// - focus lock (tab will insert a tab character instead of moving focus)
    pub fn code_editor(self) -> Self {
        self.font(TextStyle::Monospace).lock_focus(true)
    }

    /// Use if you want to set an explicit [`Id`] for this widget.
    #[inline]
    pub fn id(mut self, id: Id) -> Self {
        self.id = Some(id);
        self
    }

    /// A source for the unique [`Id`], e.g. `.id_source("second_text_edit_field")` or `.id_source(loop_index)`.
    #[inline]
    pub fn id_source(self, id_salt: impl AsIdSalt) -> Self {
        self.id_salt(id_salt)
    }

    /// A source for the unique [`Id`], e.g. `.id_salt("second_text_edit_field")` or `.id_salt(loop_index)`.
    #[inline]
    pub fn id_salt(mut self, id_salt: impl AsIdSalt) -> Self {
        self.id_salt = Some(IdSalt::new(id_salt));
        self
    }

    /// Show a faint hint text when the text field is empty.
    ///
    /// If the hint text needs to be persisted even when the text field has input,
    /// the following workaround can be used:
    /// ```
    /// # egui::__run_test_ui(|ui| {
    /// # let mut my_string = String::new();
    /// # use egui::{ Color32, FontId };
    /// let text_edit = egui::TextEdit::multiline(&mut my_string)
    ///     .desired_width(f32::INFINITY);
    /// let output = text_edit.show(ui);
    /// let painter = ui.painter_at(output.response.rect);
    /// let text_color = Color32::from_rgba_premultiplied(100, 100, 100, 100);
    /// let galley = painter.layout(
    ///     String::from("Enter text"),
    ///     FontId::default(),
    ///     text_color,
    ///     f32::INFINITY
    /// );
    /// painter.galley(output.galley_pos, galley, text_color);
    /// # });
    /// ```
    #[inline]
    pub fn hint_text(mut self, hint_text: impl IntoAtoms<'static>) -> Self {
        self.hint_text = hint_text.into_atoms();
        self
    }

    /// Add a prefix to the text edit. This will always be shown before the editable text.
    ///
    /// Goes in front of any prefix already set, so `.prefix("b").prefix("a")` shows `ab`.
    #[inline]
    pub fn prefix(mut self, prefix: impl IntoAtoms<'static>) -> Self {
        self.prefix.extend_left(prefix.into_atoms());
        self
    }

    /// Add a suffix to the text edit. This will always be shown after the editable text.
    ///
    /// Goes after any suffix already set, so `.suffix("a").suffix("b")` shows `ab`.
    #[inline]
    pub fn suffix(mut self, suffix: impl IntoAtoms<'static>) -> Self {
        self.suffix.extend_right(suffix.into_atoms());
        self
    }

    /// Set the background color of the [`TextEdit`]. The default is [`crate::Visuals::text_edit_bg_color`].
    // TODO(bircni): remove this once #3284 is implemented
    #[inline]
    pub fn background_color(mut self, color: Color32) -> Self {
        self.background_color = Some(color);
        self
    }

    /// If true, hide the letters from view and prevent copying from the field.
    #[inline]
    pub fn password(mut self, password: bool) -> Self {
        self.password = password;
        self
    }

    /// Pick a [`crate::FontId`] or [`TextStyle`].
    #[inline]
    pub fn font(mut self, font_selection: impl Into<FontSelection>) -> Self {
        self.font_selection = font_selection.into();
        self
    }

    #[inline]
    pub fn text_color(mut self, text_color: Color32) -> Self {
        self.text_color = Some(text_color);
        self
    }

    #[inline]
    pub fn text_color_opt(mut self, text_color: Option<Color32>) -> Self {
        self.text_color = text_color;
        self
    }

    /// Override how text is being shown inside the [`TextEdit`].
    ///
    /// This can be used to implement things like syntax highlighting.
    ///
    /// This function will be called at least once per frame,
    /// so it is strongly suggested that you cache the results of any syntax highlighter
    /// so as not to waste CPU highlighting the same string every frame.
    ///
    /// The arguments is the enclosing [`Ui`] (so you can access e.g. [`Context::fonts`]),
    /// the text and the wrap width.
    ///
    /// ```
    /// # egui::__run_test_ui(|ui| {
    /// # let mut my_code = String::new();
    /// # fn my_memoized_highlighter(s: &str) -> egui::text::LayoutJob { Default::default() }
    /// let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
    ///     let mut layout_job: egui::text::LayoutJob = my_memoized_highlighter(buf.as_str());
    ///     layout_job.wrap.max_width = wrap_width;
    ///     ui.fonts_mut(|f| f.layout_job(layout_job))
    /// };
    /// ui.add(egui::TextEdit::multiline(&mut my_code).layouter(&mut layouter));
    /// # });
    /// ```
    #[inline]
    pub fn layouter(
        mut self,
        layouter: &'t mut dyn FnMut(&Ui, &dyn TextBuffer, f32) -> Arc<Galley>,
    ) -> Self {
        self.layouter = Some(layouter);

        self
    }

    /// Default is `true`. If set to `false` then you cannot interact with the text (neither edit or select it).
    ///
    /// Consider using [`Ui::add_enabled`] instead to also give the [`TextEdit`] a greyed out look.
    #[inline]
    pub fn interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    /// Customize the [`Frame`] around the text edit.
    #[inline]
    pub fn frame(mut self, frame: Frame) -> Self {
        self.frame = Some(frame);
        self
    }

    /// Override the padding around the text, which otherwise comes from the theme.
    #[inline]
    pub fn margin(mut self, margin: impl Into<Margin>) -> Self {
        self.margin = Some(margin.into());
        self
    }

    /// Set to 0.0 to keep as small as possible.
    /// Set to [`f32::INFINITY`] to take up all available space (i.e. disable automatic word wrap).
    #[inline]
    pub fn desired_width(mut self, desired_width: f32) -> Self {
        self.desired_width = Some(desired_width);
        self
    }

    /// Set the number of rows to show by default.
    /// The default for singleline text is `1`.
    /// The default for multiline text is `4`.
    #[inline]
    pub fn desired_rows(mut self, desired_height_rows: usize) -> Self {
        self.desired_height_rows = desired_height_rows;
        self
    }

    /// When `false` (default), pressing TAB will move focus
    /// to the next widget.
    ///
    /// When `true`, the widget will keep the focus and pressing TAB
    /// will insert the `'\t'` character.
    #[inline]
    pub fn lock_focus(mut self, tab_will_indent: bool) -> Self {
        self.event_filter.tab = tab_will_indent;
        self
    }

    /// Set which key presses this [`TextEdit`] captures while it has focus.
    ///
    /// Keys not captured by the filter are instead used by egui for
    /// keyboard navigation (tab and arrows move focus, escape surrenders focus).
    ///
    /// The default captures the arrow keys, but not tab or escape.
    /// This is useful e.g. to implement a code completion popup,
    /// where tab and escape should act on the popup instead of moving focus away.
    ///
    /// See also [`Self::lock_focus`] and [`crate::CompletionPopup`].
    #[inline]
    pub fn event_filter(mut self, event_filter: EventFilter) -> Self {
        self.event_filter = event_filter;
        self
    }

    /// When `true` (default), the cursor will initially be placed at the end of the text.
    ///
    /// When `false`, the cursor will initially be placed at the beginning of the text.
    #[inline]
    pub fn cursor_at_end(mut self, b: bool) -> Self {
        self.cursor_at_end = b;
        self
    }

    /// When `true` (default), overflowing text will be clipped.
    ///
    /// When `false`, widget width will expand to make all text visible.
    ///
    /// This only works for singleline [`TextEdit`].
    #[inline]
    pub fn clip_text(mut self, b: bool) -> Self {
        // always show everything in multiline
        if !self.multiline {
            self.clip_text = b;
        }
        self
    }

    /// Sets the limit for the amount of characters can be entered
    ///
    /// This only works for singleline [`TextEdit`]
    #[inline]
    pub fn char_limit(mut self, limit: usize) -> Self {
        self.char_limit = limit;
        self
    }

    /// Set the align of the inner text.
    #[inline]
    pub fn align(mut self, align: Align2) -> Self {
        self.align = Some(align);
        self
    }

    /// Override the center of a vertically centered line (relative to its galley top).
    /// Also applies to hint text, before positioning the caret, selection and IME.
    pub fn text_center_y(mut self, center: fn(&Galley) -> f32) -> Self {
        self.text_center_y = Some(center);
        self
    }

    /// Set the horizontal align of the inner text.
    #[deprecated = "Use `align` instead"]
    #[inline]
    pub fn horizontal_align(mut self, align: Align) -> Self {
        self.align.get_or_insert(Align2::LEFT_TOP).set_x(align);
        self
    }

    /// Set the vertical align of the inner text.
    #[deprecated = "Use `align` instead"]
    #[inline]
    pub fn vertical_align(mut self, align: Align) -> Self {
        self.align.get_or_insert(Align2::LEFT_TOP).set_y(align);
        self
    }

    /// Set the minimum size of the [`TextEdit`].
    #[inline]
    pub fn min_size(mut self, min_size: Vec2) -> Self {
        self.min_size = min_size;
        self
    }

    /// Set the return key combination.
    ///
    /// This combination will cause a newline on multiline,
    /// whereas on singleline it will cause the widget to lose focus.
    ///
    /// This combination is optional and can be disabled by passing [`None`] into this function.
    #[inline]
    pub fn return_key(mut self, return_key: impl Into<Option<KeyboardShortcut>>) -> Self {
        self.return_key = return_key.into();
        self
    }
}

// ----------------------------------------------------------------------------

impl Widget for TextEdit<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        self.show(ui).response.response
    }
}

impl HasClasses for TextEdit<'_> {
    fn classes(&self) -> &Classes {
        &self.classes
    }

    fn classes_mut(&mut self) -> &mut Classes {
        &mut self.classes
    }
}

impl<'t> TextEdit<'t> {
    /// Show the [`TextEdit`], returning a rich [`TextEditOutput`].
    ///
    /// ```
    /// # egui::__run_test_ui(|ui| {
    /// # let mut my_string = String::new();
    /// let output = egui::TextEdit::singleline(&mut my_string).show(ui);
    /// if let Some(text_cursor_range) = output.cursor_range {
    ///     use egui::TextBuffer as _;
    ///     let selected_chars = text_cursor_range.as_sorted_char_range();
    ///     let selected_text = my_string.char_range(selected_chars);
    ///     ui.label("Selected text: ");
    ///     ui.monospace(selected_text);
    /// }
    /// # });
    /// ```
    pub fn show(self, ui: &mut Ui) -> TextEditOutput {
        self.show_returning_text(ui).0
    }

    /// The event filter set with [`Self::event_filter`] or [`Self::lock_focus`].
    pub fn get_event_filter(&self) -> EventFilter {
        self.event_filter
    }

    /// Like [`Self::show`], but also gives back the text buffer,
    /// so the caller can keep editing it after the text edit has been shown.
    ///
    /// This is what [`crate::CompletionPopup`] uses to wrap a [`TextEdit`].
    /// Use it to build your own widgets that edit the text after showing it.
    pub fn show_returning_text(self, ui: &mut Ui) -> (TextEditOutput, &'t mut dyn TextBuffer) {
        let TextEdit {
            text,
            prefix,
            suffix,
            mut hint_text,
            id,
            id_salt,
            font_selection,
            text_color,
            layouter,
            password,
            frame,
            margin,
            multiline,
            interactive,
            desired_width,
            desired_height_rows,
            event_filter,
            cursor_at_end,
            min_size,
            align,
            text_center_y,
            clip_text,
            char_limit,
            return_key,
            background_color,
            mut classes,
        } = self;

        let id = id.unwrap_or_else(|| {
            if let Some(id_salt) = id_salt {
                ui.make_persistent_id(id_salt)
            } else {
                // Since we are only storing the cursor a persistent Id is not super important
                let id = ui.next_auto_id();
                ui.skip_ahead_auto_ids(1);
                id
            }
        });

        classes.add_class_if(Self::CLASS_READ_ONLY, !text.is_mutable());
        let TextEditStyle {
            atom_layout: mut atom_layout_style,
            hint_text_color,
            prefix_suffix_color,
        } = ui.widget_style(id, &classes);

        // The theme sets a floor on the size; the builder's own `min_size` can only raise it,
        // the same way it does for a button.
        let min_size = min_size.at_least(atom_layout_style.min_size);

        let align = align
            .or(atom_layout_style.align2)
            .unwrap_or_else(|| ui.layout().align2());
        // Single-line fields centre their text inside the themed padding; multi-line fields
        // stay top-aligned so the caret does not jump as the field grows.
        let align = if !self.multiline && align.y() == Align::TOP {
            Align2::new(align.x(), Align::Center)
        } else {
            align
        };

        let text_color = text_color
            .or_else(|| ui.visuals().override_text_color)
            .unwrap_or(atom_layout_style.text_style.color);

        let prev_text = text.as_str().to_owned();
        let hint_text_str = hint_text.text().unwrap_or_default().to_string();

        let font_id = match font_selection {
            FontSelection::Default => atom_layout_style.text_style.font_id.clone(),
            font_selection => font_selection.resolve(ui.style()),
        };
        let row_height = ui.fonts_mut(|f| f.row_height(&font_id));
        let line_height = row_height + ui.spacing().extra_text_line_spacing;

        const MIN_WIDTH: f32 = 24.0; // Never make a [`TextEdit`] more narrow than this.
        let available_width = ui.available_width().at_least(MIN_WIDTH);
        let desired_width = desired_width
            .unwrap_or_else(|| ui.spacing().text_edit_width)
            .at_least(min_size.x);
        // `min_size` overrides available width
        let allocate_width = desired_width.at_most(available_width).at_least(min_size.x);

        let mut default_layouter = move |ui: &Ui, text: &dyn TextBuffer, wrap_width: f32| {
            let text = mask_if_password(password, text.as_str());
            let mut layout_job = if multiline {
                LayoutJob::simple(text, font_id.clone(), text_color, wrap_width)
            } else {
                LayoutJob::simple_singleline(text, font_id.clone(), text_color)
            };
            layout_job.halign = align.x();
            // We want to keep the trailing whitespace, since hiding it feels really weird when typing
            layout_job.keep_trailing_whitespace = true;

            for section in &mut layout_job.sections {
                section.format.line_height = Some(line_height);
            }

            ui.fonts_mut(|f| f.layout_job(layout_job))
        };

        let layouter = layouter.unwrap_or(&mut default_layouter);

        let min_inner_height = (desired_height_rows.at_least(1) as f32) * line_height;

        let sense = if !interactive {
            Sense::hover()
        } else if ui.memory(|mem| mem.has_focus(id)) {
            Sense::click_and_drag()
        } else {
            Sense::selectable_text() | Sense::FOCUSABLE
        };

        let mut state = TextEditState::load(ui.ctx(), id).unwrap_or_default();
        let mut cursor_range = None;
        let mut prev_cursor_range = None;

        let owns_ime_events = ui.memory(|mem| mem.owns_ime_events(id));
        if !owns_ime_events {
            state.cursor_purpose = TextEditCursorPurpose::Selection;
            if !state.cursor.is_empty() {
                state.cursor.set_char_range(
                    state
                        .cursor
                        .char_range()
                        .map(|r| CCursorRange::one(r.primary)),
                );
            }
        }

        let mut text_changed = false;

        let mut handle_events = |ui: &Ui,
                                 galley: &mut Arc<Galley>,
                                 layouter: LayouterFn<'_>,
                                 wrap_width,
                                 text: &mut dyn TextBuffer| {
            // Assistive technologies set the whole value without focusing the field first
            // (e.g. UI Automation's `ValuePattern.SetValue`), so this can't wait for focus
            // like the keyboard events below.
            if interactive
                && text.is_mutable()
                && let Some(value) = accesskit_set_text_request(ui, id)
            {
                let everything = CCursorRange::select_all_str(text.as_str());
                let ccursor =
                    insert_replacing_selection(text, &everything, &value, multiline, char_limit);
                *galley = layouter(ui, text, wrap_width);
                state
                    .cursor
                    .set_char_range(Some(CCursorRange::one(ccursor)));
                text_changed = true;
            }

            if interactive && ui.memory(|mem| mem.has_focus(id)) {
                ui.memory_mut(|mem| mem.set_focus_lock_filter(id, event_filter));

                let default_cursor_range = if cursor_at_end {
                    CCursorRange::one(galley.end())
                } else {
                    CCursorRange::default()
                };
                prev_cursor_range = state.cursor.range(galley);
                // Layout retries see the same input, but the buffer and cursor already
                // contain this frame's edits. Never type the first key after a drop twice.
                if ui.ctx().current_pass_index() != 0 {
                    cursor_range = Some(prev_cursor_range.unwrap_or(default_cursor_range));
                    return;
                }

                let (changed, new_cursor_range) = events(
                    ui,
                    &mut state,
                    text,
                    galley,
                    layouter,
                    &EventsOptions {
                        id,
                        wrap_width,
                        multiline,
                        password,
                        default_cursor_range,
                        owns_ime_events,
                        char_limit,
                        event_filter,
                        return_key,
                    },
                );

                if changed {
                    text_changed = true;
                }
                cursor_range = Some(new_cursor_range);
            }
        };

        // We need to calculate the galley within the atom closure, so we can calculate it based on
        // the available width (in case of wrapping multiline text edits). But we show it later,
        // so we can clip it to the available size. Thus, extract it from the atom closure here.
        if let Some(frame) = frame {
            atom_layout_style.frame = frame;
        } else {
            if let Some(margin) = margin {
                // Make room for the stroke inside the margin, like the theme does,
                // so that the stroke width changing on focus doesn't cause a layout shift:
                let stroke_width = atom_layout_style.frame.stroke.width;
                atom_layout_style.frame.inner_margin = margin - Margin::from(stroke_width);
            }
            if let Some(background_color) = background_color {
                atom_layout_style.frame.fill = background_color;
            }
        }
        let frame = atom_layout_style.frame;

        // We need to shrink when clip_text, so that we don't exceed the available size
        // and thus clip. We also need to shrink in multi line text edits, so text can
        // wrap appropriately.
        let should_shrink = clip_text || multiline;

        let mut get_galley = None;
        let mut text_width = allocate_width - frame.total_margin().sum().x;
        let inner_rect_id = IdSalt::new("text_edit_rect");
        let mut response = {
            let any_shrink = hint_text.any_shrink();
            // Ideally we could just do `let mut atoms = prefix` here, but that won't compile
            // but due to servo/rust-smallvec#146 (also see the comment below).
            let mut atoms: Atoms<'_> = Atoms::new(());

            // TODO(servo/rust-smallvec#146): Use extend_right instead of the loop once we have
            // smallvec 2.0. Using `extend_right` here won't compile, due to lifetime issues.
            // SolidCraft: give the prefix the field's alignment, as the text and hint atoms
            // below get it, so the vertical-centring lift treats the affixes exactly as it
            // treats the text: lifted in a centred field, kept where it stands in a
            // top-aligned one (SolidCraft #23381).
            for atom in prefix {
                atoms.push_right(atom.atom_align(align));
            }

            if text.as_str().is_empty() && !hint_text.is_empty() {
                // Add hint_text (if any):
                let mut shrunk = any_shrink;
                let mut first = true;

                // Since we can't set a fallback color per atom, we have to override it here.
                // Sucks, since it means users won't be able to override it.
                hint_text.map_texts(|t| t.color(hint_text_color));

                for mut atom in hint_text {
                    if !shrunk && matches!(atom.kind, AtomKind::Text(_)) {
                        // elide the hint_text if needed
                        atom = atom.atom_shrink(true);
                        atom = atom.atom_grow(true);
                        shrunk = true;
                    }

                    if first {
                        // The first atom in the hint text gets inner_rect_id, so we can know
                        // where to paint the cursor
                        atom = atom.atom_id(inner_rect_id);
                        first = false;
                    }

                    // Align the hint text the same as the input text so the hint, the
                    // cursor, and the typed text all share one alignment. The default
                    // `align` is `LEFT_TOP`, which keeps multi line text edits unchanged.
                    atoms.push_right(atom.atom_align(align));
                }

                // Calculate the empty galley, so it can be read later. The available width is
                // technically wrong, but doesn't matter since the galley is empty
                let galley = layouter(ui, text, text_width);

                // We can't update the galley immediately here, since it would show both hint text
                // and the newly typed letter. So we pass a clone instead, and accept having a frame
                // delay on the very first keystroke.
                let mut galley_clone = Arc::clone(&galley);
                handle_events(ui, &mut galley_clone, layouter, text_width, &mut *text);

                get_galley = Some(galley);
            } else {
                // We need a closure here, so we can calculate the galley based on the available
                // width (after adding suffix and prefix), for correct wrapping in multi line text
                // edits
                atoms.push_right(
                    AtomKind::closure(|ui, args| {
                        text_width = args.available_size.x;
                        let mut galley = layouter(ui, text, text_width);

                        // Handling events here allows us to update the galley immediately on
                        // keystrokes, avoiding frame delays, and ensuring the scroll_to within
                        // ScrollAreas works correctly.
                        handle_events(ui, &mut galley, layouter, text_width, &mut *text);

                        let intrinsic_size = galley.intrinsic_size();
                        let mut size = galley.size();
                        size.y = size.y.at_least(min_inner_height);
                        if clip_text {
                            size.x = size.x.at_most(args.available_size.x);
                        }

                        // We paint the galley later, so we can do clipping and offsetting
                        get_galley = Some(galley);
                        IntoSizedResult {
                            intrinsic_size,
                            sized: SizedAtomKind::Empty { size: Some(size) },
                        }
                    })
                    .atom_grow(true)
                    .atom_align(align)
                    .atom_id(inner_rect_id)
                    .atom_shrink(should_shrink),
                );
            }

            // TODO(servo/rust-smallvec#146): Use extend_right instead of the loop once we have
            // smallvec 2.0. Using `extend_right` here won't compile, due to lifetime issues.
            for atom in suffix {
                atoms.push_right(atom.atom_align(align)); // SolidCraft: see the prefix loop, #23381.
            }

            let min_height = (min_inner_height + frame.total_margin().sum().y).at_least(min_size.y);

            // This wrap mode only affects the hint_text
            let wrap_mode = if multiline {
                TextWrapMode::Wrap
            } else {
                TextWrapMode::Truncate
            };

            let allocated = atom_layout_style
                .apply(WidgetAtom::new(atoms))
                // The text being edited gets its color from the layouter, so the only atoms
                // left to color are the prefix and the suffix.
                .fallback_text_color(prefix_suffix_color)
                .id(id)
                .min_size(Vec2::new(allocate_width, min_height.at_least(min_size.y)))
                .max_width(if should_shrink {
                    allocate_width
                } else {
                    // Expand to make all text visible:
                    f32::INFINITY
                })
                .sense(sense)
                .align2(align)
                .wrap_mode(wrap_mode)
                .allocate(ui);

            allocated.paint_with_text_center(ui, text_center_y)
        };

        let inner_rect = response.rect(inner_rect_id).unwrap_or(Rect::ZERO);

        // Our atom closure was now called, so the galley should always be available here
        let mut galley = get_galley.expect("Galley should be available here");

        // Don't send `OutputEvent::Clicked` when a user presses the space bar
        response.flags -= response::Flags::FAKE_PRIMARY_CLICKED;
        let text_clip_rect = inner_rect;
        // The selection outline has `SELECTION_PAD_X` of horizontal breathing room and a rounded
        // corner outside the text row. A one-pixel clip expansion cut that curve off on the first
        // column; a multi-line selection then looked square on its left edge, most visibly when the
        // range crossed a newline. Expand the UI clip itself, not just the painter: the TextEdit is
        // often placed in a scope whose clip begins exactly at the text origin, and `painter_at`
        // would intersect back to that edge. Restore it before leaving this widget.
        let clip_rect_before_selection = ui.clip_rect();
        // Preserve the viewport's vertical clip. `inner_rect` can be the full content height when
        // this TextEdit lives inside a ScrollArea; replacing the clip with `text_clip_rect` would
        // paint the entire off-screen draft. Only the horizontal edge needs breathing room for the
        // selection pad and its rounded corners.
        let selection_clip = Rect::from_min_max(
            Pos2::new(
                clip_rect_before_selection.left() - SELECTION_PAD_X,
                clip_rect_before_selection.top(),
            ),
            Pos2::new(
                clip_rect_before_selection.right() + SELECTION_PAD_X,
                clip_rect_before_selection.bottom(),
            ),
        );
        let painter_clip = Rect::from_min_max(
            selection_clip.min - vec2(1.0, 0.0),
            selection_clip.max + vec2(1.0, 0.0),
        );
        ui.set_clip_rect(selection_clip);
        let painter = ui.painter_at(painter_clip);

        // Pointer hits and drop previews refer to the same last-painted text.
        let hit_origin = inner_rect.min - state.text_offset - vec2(galley.rect.left(), 0.0);

        if interactive && let Some(pointer_pos) = response.interact_pointer_pos() {
            if response.hovered() && text.is_mutable() {
                ui.output_mut(|o| o.mutable_text_under_cursor = true);
            }

            let cursor_at_pointer = galley.cursor_from_pos(pointer_pos - hit_origin);
            let selection_before = state.cursor.char_range();
            // Only a press on a pre-existing highlight can start a drag. A selection
            // growing under the pointer must never turn into a drag mid-gesture.
            if ui.input(|i| i.pointer.primary_pressed()) {
                let press = ui
                    .input(|i| i.pointer.press_origin())
                    .unwrap_or(pointer_pos);
                state.dragging_selection = !password
                    && text.is_mutable()
                    && response.rect.contains(press)
                    && !ui.input(|i| i.modifiers.shift || i.primary_press_is_touch())
                    && selection_before.is_some_and(|range| {
                        !range.is_empty()
                            && range.contains(CCursorRange::one(
                                galley.cursor_from_pos(press - hit_origin),
                            ))
                    });
            }
            let move_selection = state.dragging_selection;
            if move_selection
                && response.drag_started_by(crate::PointerButton::Primary)
                && !DragAndDrop::has_any_payload(ui.ctx())
                && let Some(range) = selection_before
            {
                let selected = range.slice_str(text.as_str()).to_owned();
                if !selected.is_empty() {
                    DragAndDrop::set_payload(
                        ui.ctx(),
                        DraggedText {
                            text: selected,
                            source: Some(TextDragSource { id, range }),
                        },
                    );
                }
            }

            if ui.visuals().text_cursor.preview
                && response.hovered()
                && ui.input(|i| i.pointer.is_moving())
            {
                // text cursor preview:
                let cursor_rect = TSTransform::from_translation(hit_origin.to_vec2())
                    * cursor_rect(&galley, &cursor_at_pointer, row_height);
                text_selection::visuals::paint_cursor_end(&painter, ui.visuals(), cursor_rect);
            }

            // egui drag ownership is button-agnostic. A context press may own the
            // widget, but only a primary drag extends the selection.
            let is_being_dragged = ui.is_being_dragged(response.id)
                && ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released());
            let did_interact = if move_selection {
                state.cursor.set_char_range(selection_before);
                state.cursor_purpose = TextEditCursorPurpose::Selection;
                state.last_interaction_time = ui.input(|i| i.time);
                if ui.input(|i| i.pointer.primary_down()) {
                    response.request_focus();
                }
                false
            } else {
                state.cursor.pointer_interaction(
                    ui,
                    &response,
                    cursor_at_pointer,
                    &galley,
                    is_being_dragged,
                )
            };

            if did_interact || response.clicked() {
                ui.memory_mut(|mem| mem.request_focus(response.id));
                state.cursor_purpose = TextEditCursorPurpose::Selection;

                state.last_interaction_time = ui.input(|i| i.time);
                if move_selection && response.clicked() {
                    state
                        .cursor
                        .set_char_range(Some(CCursorRange::one(cursor_at_pointer)));
                }
            }
        }
        // OLE takes capture; there need not be a button-up over this widget.
        if state.dragging_selection && !ui.input(|i| i.pointer.primary_down()) {
            state.dragging_selection = false;
        }

        let mut drop_preview = None;
        let mut dropped_here = false;
        if interactive
            && text.is_mutable()
            && response.enabled()
            && let Some((pos, drop)) = text_drop_target(&response)
        {
            let mut cursor = galley.cursor_from_pos(pos - hit_origin);
            match drop {
                TextDrop::Preview => drop_preview = Some(cursor),
                TextDrop::Insert(payload) => {
                    // The native loop can process edits before the drop arrives.
                    let source = payload
                        .source
                        .filter(|s| s.id == id && s.range.slice_str(text.as_str()) == payload.text)
                        .map(|s| s.range.as_sorted_char_range());
                    // Moving within one field is a no-op inside the original selection.
                    if !payload.text.is_empty()
                        && !source
                            .as_ref()
                            .is_some_and(|r| (r.start..=r.end).contains(&cursor.index))
                    {
                        let before = state
                            .cursor
                            .char_range()
                            .unwrap_or(CCursorRange::one(cursor));
                        state
                            .undoer
                            .lock()
                            .add_undo(&(before, text.as_str().to_owned()));
                        if let Some(range) = source {
                            if cursor.index > range.end {
                                cursor.index.0 -= range.end.0 - range.start.0;
                            }
                            text.delete_char_range(range);
                        }
                        cursor = insert_replacing_selection(
                            text,
                            &CCursorRange::one(cursor),
                            &payload.text,
                            multiline,
                            char_limit,
                        );
                        // The field can be unfocused, so keyboard processing above need not
                        // have run. Keep the galley, returned range and IME anchor in sync now.
                        galley = layouter(ui, text, text_width);
                        text_changed = true;
                    }
                    dropped_here = response.contains_pointer();
                    cursor_range = Some(CCursorRange::one(cursor));
                    state.cursor.set_char_range(cursor_range);
                    state.cursor_purpose = TextEditCursorPurpose::Selection;
                    state.last_interaction_time = ui.input(|i| i.time);
                    response.request_focus();
                    if !ui.input(|i| i.focused) {
                        ui.ctx().send_viewport_cmd(crate::ViewportCommand::Focus);
                    }
                    ui.ctx().request_repaint();
                }
            }
        }

        // Middle-click pastes the X11/Wayland PRIMARY selection where you click:
        if interactive
            && ui.is_enabled()
            && text.is_mutable()
            && response.contains_pointer()
            && let Some((pos, pasted)) = ui.input(|i| {
                i.events.iter().find_map(|event| match event {
                    Event::MiddleClickPaste { pos, text } => Some((*pos, text.clone())),
                    _ => None,
                })
            })
        {
            let pos = ui
                .ctx()
                .layer_transform_from_global(ui.layer_id())
                .map_or(pos, |from_global| from_global * pos);

            let ccursor = galley.cursor_from_pos(pos - hit_origin);
            let ccursor = insert_replacing_selection(
                text,
                &CCursorRange::one(ccursor),
                &pasted,
                multiline,
                char_limit,
            );

            state
                .cursor
                .set_char_range(Some(CCursorRange::one(ccursor)));
            state.cursor_purpose = TextEditCursorPurpose::Selection;
            state.last_interaction_time = ui.input(|i| i.time);
            ui.memory_mut(|mem| mem.request_focus(id));

            text_changed = true;
            ui.ctx().request_repaint(); // The galley is now stale
        }

        if interactive && (response.hovered() || drop_preview.is_some() || dropped_here) {
            ui.set_cursor_icon(CursorIcon::Text);
        }

        if text_changed {
            response.mark_changed();
        }

        let mut galley_pos = align
            .align_size_within_rect(galley.size(), inner_rect)
            .intersect(inner_rect) // limit pos to the response rect area
            .min;
        if align.y() == Align::Center {
            galley_pos.y = text_center_y.map_or_else(
                || galley_pos.y - galley_cap_ink_rise(ui.painter(), &galley),
                |center| inner_rect.center().y - center(&galley),
            );
        }
        let has_focus = ui.memory(|mem| mem.has_focus(id));
        let visible = ui.is_rect_visible(inner_rect);
        let mut caret_shift = Vec2::ZERO;
        if clip_text && galley_pos.x == inner_rect.left() {
            let width = inner_rect.width().max(0.0);
            let limit = (galley.size().x - width).max(0.0);
            let scroll = &mut state.horizontal_scroll;
            let cursor = cursor_range
                .filter(|_| has_focus && limit > 0.0)
                .map_or(0.0, |range| galley.pos_from_cursor(range.primary).min.x);
            // Keep a stable destination independent of interpolation. Otherwise a caret
            // moving back into view can drag the window to a different target every frame.
            let target = scroll.to.clamp(cursor - width, cursor).clamp(0.0, limit);
            let offset = if visible && !multiline {
                // Replacing a long selection must never leave a short value off-screen.
                scroll.scroll(ui.ctx(), target).min(limit)
            } else {
                *scroll = text_selection::motion::Travel::settled(target);
                target
            };
            galley_pos.x -= offset;
            // The caret has its own interpolation. Aim it at its final screen coordinate,
            // not a moving intermediate one, and keep the IME anchor inside the field.
            caret_shift.x = offset - target;
        } else {
            state.horizontal_scroll = Default::default();
        }
        state.text_offset = inner_rect.left_top() - galley_pos;

        let selection_changed = if let (Some(cursor_range), Some(prev_cursor_range)) =
            (cursor_range, prev_cursor_range)
        {
            prev_cursor_range != cursor_range
        } else {
            false
        };

        let should_paint_ime_visuals_the_legacy_way = ui.visuals().ime_composition.legacy_visuals;

        if !visible {
            text_selection::motion::clear_selection(ui.ctx(), id);
            text_selection::motion::clear_caret(ui.ctx(), id);
        } else {
            let had_selection = state
                .cursor
                .range(&galley)
                .is_some_and(|range| !range.is_empty());
            if !has_focus {
                if drop_preview.is_none() {
                    text_selection::motion::clear_caret(ui.ctx(), id);
                }
                if had_selection && let Some(range) = state.cursor.range(&galley) {
                    // Drop the stored highlight but keep a caret: the motion cache below plays
                    // the departing highlight toward this frame's left click before it vanishes.
                    state
                        .cursor
                        .set_char_range(Some(CCursorRange::one(range.primary)));
                }
            }

            // Text selection is exclusive across every label and text edit in the viewport. A
            // focused, non-empty TextEdit selection claims ownership; one that lost ownership is
            // cleared and stops painting immediately. A caret-only TextEdit owns nothing, so a
            // departing label highlight may still collapse after a click in the composer.
            let live_selection = has_focus && had_selection;
            let claims_selection = live_selection && {
                // Preedit is the IME's live replacement range, never a passive highlight.
                // On the first keystroke the hint galley is still empty, so the range can
                // first become visible on an idle frame with no prior selection owner.
                let active = state.cursor_purpose.is_ime_composition()
                    || selection_changed
                    || response.changed()
                    || (ui.input(|input| input.pointer.primary_down())
                        && response.is_pointer_button_down_on())
                    || (response.contains_pointer()
                        && ui.input(|input| input.pointer.primary_pressed()));
                let claim = if active {
                    text_selection::motion::SelectionClaim::Active
                } else {
                    text_selection::motion::SelectionClaim::Passive
                };
                if text_selection::motion::claim_text_selection(ui.ctx(), id, claim) {
                    true
                } else {
                    if let Some(range) = state.cursor.range(&galley) {
                        state
                            .cursor
                            .set_char_range(Some(CCursorRange::one(range.primary)));
                    }
                    text_selection::motion::clear_selection(ui.ctx(), id);
                    false
                }
            };
            if !live_selection || !claims_selection {
                text_selection::motion::release_text_selection(ui.ctx(), id);
            }

            let owner = text_selection::motion::text_selection_owner(ui.ctx());
            let may_paint = owner.is_none() || owner == Some(id);
            let origin = galley_pos - vec2(galley.rect.left(), 0.0);
            let collapse_to = text_selection::motion::selection_press_origin(ui.ctx())
                .map(|global| (global - origin).to_pos2());
            let show_live = has_focus
                && claims_selection
                && (state.cursor_purpose.is_selection() || should_paint_ime_visuals_the_legacy_way);
            // A focused IME composition that is not painted as a selection leaves the motion
            // state alone; every other case may paint live bands or a departing collapse.
            let should_animate = may_paint && (show_live || !has_focus || !live_selection);
            let mut repaint_clips = Vec::new();
            let mut text_galley = None;
            let mut wash = None;
            if should_animate {
                // Hit tests and copy keep the exact target range; only the painted bands
                // interpolate. An empty range lets a collapse finish animating.
                let (anchor, target_bands) = if show_live {
                    match state.cursor.range(&galley) {
                        Some(cursor_range) if !cursor_range.is_empty() => (
                            Some(cursor_range.secondary),
                            selection_bands(&galley, &cursor_range),
                        ),
                        _ => (None, Vec::new()),
                    }
                } else {
                    (None, Vec::new())
                };
                // The row under the pointer carries the single emphasis fill only while a
                // primary drag is live and the pointer is still over this text edit.
                let pointer_row = if show_live
                    && ui.input(|input| input.pointer.primary_down())
                    && response.is_pointer_button_down_on()
                {
                    ui.input(|input| input.pointer.latest_pos())
                        .and_then(|pos| {
                            if !inner_rect.contains(pos) {
                                return None;
                            }
                            row_at_y(&galley, pos.y - origin.y)
                        })
                } else {
                    None
                };
                let painted = text_selection::motion::animate_selection(
                    ui.ctx(),
                    id,
                    &galley,
                    anchor,
                    &target_bands,
                    collapse_to,
                );
                if !painted.is_empty() && clip_text {
                    // A short atom ends at its last character, and a centred line is lifted
                    // above it. Its glyph scissor would slice both corners of the selection.
                    // Give only the wash the field's available padding, never a scrolled glyph.
                    let mut clip = response.rect.intersect(clip_rect_before_selection);
                    let extent = galley.rect.translate(origin.to_vec2());
                    if extent.left() < inner_rect.left() - 0.01 {
                        clip.min.x = clip.min.x.max(inner_rect.left());
                    }
                    if extent.right() > inner_rect.right() + 0.01 {
                        clip.max.x = clip.max.x.min(inner_rect.right());
                    }
                    let snapped = origin.round_to_pixels(galley.pixels_per_point).to_vec2();
                    // At a flush field edge, fit a visible endpoint before rounding it.
                    // A selection continuing off screen must still meet a straight scissor.
                    let mut fitted;
                    let bands = if let [band] = painted.as_ref() {
                        fitted = *band;
                        let bounds = clip.translate(-snapped);
                        let pad = SELECTION_PAD_X + 0.5 / galley.pixels_per_point;
                        if band.left >= bounds.left() - pad {
                            fitted.left = band.left.max(bounds.left());
                        }
                        if band.right <= bounds.right() + pad {
                            fitted.right = band.right.min(bounds.right());
                        }
                        std::slice::from_ref(&fitted)
                    } else {
                        painted.as_ref()
                    };
                    let mut mesh = epaint::Mesh::default();
                    repaint_clips =
                        append_selection_mesh(&mut mesh, snapped, ui.visuals(), bands, pointer_row);
                    wash = Some((clip, mesh));
                } else if !painted.is_empty() {
                    // Embedded washes need a glyph-only copy for the foreground pass.
                    text_galley = Some(galley.clone());
                    repaint_clips = paint_selection_bands(
                        &mut galley,
                        ui.visuals(),
                        painted.as_ref(),
                        pointer_row,
                        None,
                    );
                }
            } else if !may_paint {
                // Another widget owns the selection: a pending collapse must not be painted
                // later when ownership becomes free again.
                text_selection::motion::clear_selection(ui.ctx(), id);
            }

            // Both glyph passes stay in the text slot, independent of wash and caret clips.
            let clipped = clip_text.then(|| {
                painter.with_clip_rect(text_clip_rect.intersect(clip_rect_before_selection))
            });
            let text_painter = clipped.as_ref().unwrap_or(&painter);
            text_painter.galley(origin, Arc::clone(&galley), text_color);
            if let Some((clip, mesh)) = wash {
                painter.with_clip_rect(clip).add(mesh);
            }

            // Lift the selected glyphs above the translucent wash, exactly like a Label does.
            let glyphs = text_galley.as_ref().unwrap_or(&galley);
            for clip in repaint_clips {
                let repaint_clip = clip.translate(origin.to_vec2()).expand(1.0);
                text_painter.with_clip_rect(repaint_clip).galley(
                    origin,
                    glyphs.clone(),
                    text_color,
                );
            }

            // Paint a single solid caret above the glyphs, without changing the live
            // selection, keyboard focus, scroll target or IME anchor during hover.
            if let Some(cursor) = drop_preview {
                let rect = cursor_rect(&galley, &cursor, row_height).translate(origin.to_vec2());
                let (rect, _) = text_selection::motion::animate_caret(ui.ctx(), id, rect);
                text_selection::visuals::paint_cursor_end(&painter, ui.visuals(), rect);
            }
            if has_focus && let Some(cursor_range) = state.cursor.range(&galley) {
                let primary_cursor_rect = cursor_rect(&galley, &cursor_range.primary, row_height)
                    .translate(origin.to_vec2() + caret_shift);

                if response.changed() || selection_changed {
                    // Scroll to keep primary cursor in view:
                    ui.scroll_to_rect(primary_cursor_rect, None);
                }

                if text.is_mutable() && interactive {
                    let now = ui.input(|i| i.time);
                    if response.changed() || selection_changed {
                        state.last_interaction_time = now;
                    }

                    // Only show (and blink) cursor if the egui viewport has focus.
                    // This is for two reasons:
                    // * Don't give the impression that the user can type into a window without focus
                    // * Don't repaint the ui because of a blinking cursor in an app that is not in focus
                    let viewport_has_focus = ui.input(|i| i.focused);
                    if viewport_has_focus && drop_preview.is_none() {
                        let actual_selection = state.cursor_purpose.is_selection();
                        if should_paint_ime_visuals_the_legacy_way || actual_selection {
                            // A highlight means typing replaces the range; a caret
                            // at either end would suggest an insertion point that does not
                            // exist.
                            if cursor_range.is_empty() {
                                let (caret_rect, moving) = text_selection::motion::animate_caret(
                                    ui.ctx(),
                                    id,
                                    primary_cursor_rect,
                                );
                                if moving {
                                    // Keep the blink on while the caret travels; the blink
                                    // phase restarts when it comes to rest.
                                    state.last_interaction_time = now;
                                    text_selection::visuals::paint_cursor_end(
                                        &painter,
                                        ui.visuals(),
                                        caret_rect,
                                    );
                                } else {
                                    let time_since_last_interaction =
                                        now - state.last_interaction_time;
                                    text_selection::visuals::paint_text_cursor(
                                        ui,
                                        &painter,
                                        caret_rect,
                                        time_since_last_interaction,
                                    );
                                }
                            } else if actual_selection {
                                text_selection::motion::clear_caret(ui.ctx(), id);
                            }
                        } else if let TextEditCursorPurpose::ImeComposition { active_range } =
                            state.cursor_purpose.clone()
                        {
                            let time_since_last_interaction = now - state.last_interaction_time;
                            let mut animate = |target: Rect| {
                                text_selection::motion::animate_caret(
                                    ui.ctx(),
                                    id,
                                    target.translate(caret_shift),
                                )
                            };
                            let moving = text_selection::visuals::paint_ime_preedit_text_visuals(
                                galley_pos,
                                ui,
                                &painter,
                                &galley,
                                row_height,
                                {
                                    let [start, end] = cursor_range.sorted_cursors();
                                    start..end
                                },
                                active_range,
                                time_since_last_interaction,
                                Some(&mut animate),
                            );
                            if moving {
                                state.last_interaction_time = now;
                            }
                        }
                    }
                    if ui.memory(|mem| mem.owns_ime_events(id)) {
                        // Set IME output (in screen coords) when text is editable and visible
                        let to_global = ui
                            .ctx()
                            .layer_transform_to_global(ui.layer_id())
                            .unwrap_or_default();
                        ui.output_mut(|o| {
                            o.ime = Some(crate::output::IMEOutput {
                                purpose: if password {
                                    IMEPurpose::Password
                                } else {
                                    IMEPurpose::Normal
                                },
                                rect: to_global * inner_rect,
                                cursor_rect: to_global * primary_cursor_rect,
                                should_interrupt_composition: false,
                            });
                        });
                    }
                }
            }
        }

        // Report the selection once it has settled (e.g. after a drag):
        let selection = state.cursor.char_range().filter(|range| !range.is_empty());
        if selection != state.reported_selection && !ui.input(|i| i.pointer.any_down()) {
            state.reported_selection = selection;

            if !password && let Some(range) = selection {
                ui.ctx()
                    .send_cmd(crate::OutputCommand::TextSelectionSettled(
                        range.slice_str(text.as_str()).to_owned(),
                    ));
            }
        }

        state.clone().store(ui.ctx(), id);

        if response.changed() {
            response.widget_info(|| {
                WidgetInfo::text_edit(
                    ui.is_enabled(),
                    mask_if_password(password, prev_text.as_str()),
                    mask_if_password(password, text.as_str()),
                    hint_text_str.as_str(),
                )
            });
        } else if selection_changed && let Some(cursor_range) = cursor_range {
            let char_range = cursor_range.as_sorted_char_range();
            let mut info = WidgetInfo::text_selection_changed(
                ui.is_enabled(),
                char_range,
                mask_if_password(password, text.as_str()),
            );
            info.hint_text = Some(hint_text_str.clone());
            response.output_event(OutputEvent::TextSelectionChanged(info));
        } else {
            response.widget_info(|| {
                WidgetInfo::text_edit(
                    ui.is_enabled(),
                    mask_if_password(password, prev_text.as_str()),
                    mask_if_password(password, text.as_str()),
                    hint_text_str.as_str(),
                )
            });
        }

        ui.set_clip_rect(clip_rect_before_selection);

        ui.ctx().accesskit_node_builder(id, |builder| {
            // `WidgetInfo` only reports the generic `Role::TextInput`,
            // so refine the role here:
            let role = if password {
                accesskit::Role::PasswordInput
            } else if multiline {
                accesskit::Role::MultilineTextInput
            } else {
                accesskit::Role::TextInput
            };
            builder.set_role(role);
            if interactive && text.is_mutable() {
                builder.add_action(accesskit::Action::SetValue);
                builder.add_action(accesskit::Action::ReplaceSelectedText);
            } else {
                // A `&str` buffer is how callers show selectable text; it cannot be typed into either.
                builder.set_read_only();
            }
        });

        crate::text_selection::accesskit_text::update_accesskit_for_text_widget(
            ui.ctx(),
            id,
            cursor_range,
            TSTransform::from_translation(galley_pos.to_vec2()),
            &galley,
        );

        let output = TextEditOutput {
            response,
            galley,
            galley_pos,
            text_clip_rect,
            state,
            drop_preview: drop_preview.is_some(),
            cursor_range,
        };
        (output, text)
    }
}

enum TextDrop {
    Preview,
    Insert(text_selection::ExternalTextDrop),
}

/// The release and a later hover can arrive in one pass. Only retest widgets when the
/// pointer has already moved on; the ordinary drag path uses egui's cached hit result.
fn text_drop_target(response: &Response) -> Option<(Pos2, TextDrop)> {
    let ctx = &response.ctx;
    let (pointer, dropped, hovering) = ctx.input(|i| {
        (
            i.pointer.latest_pos(),
            i.raw.dropped_text.as_ref().map(|drop| drop.pos),
            i.raw.hovered_text,
        )
    });
    let pos = dropped.or_else(|| pointer.filter(|_| hovering))?;
    let widget_pos = ctx
        .layer_transform_from_global(response.layer_id)
        .map_or(pos, |t| t * pos);
    if !response.interact_rect.contains(widget_pos) {
        return None;
    }
    let hit = if Some(pos) == pointer {
        response.contains_pointer()
    } else {
        ctx.widget_hits_at(pos)
            .contains_pointer
            .iter()
            .any(|w| w.id == response.id)
    };
    if !hit {
        return None;
    }
    let drop = if dropped.is_some() {
        TextDrop::Insert(ctx.input_mut(|i| i.raw.dropped_text.take())?)
    } else {
        TextDrop::Preview
    };
    Some((widget_pos, drop))
}

fn mask_if_password(is_password: bool, text: &str) -> String {
    fn mask_password(text: &str) -> String {
        core::iter::repeat_n(
            epaint::text::PASSWORD_REPLACEMENT_CHAR,
            text.chars().count(),
        )
        .collect::<String>()
    }

    if is_password {
        mask_password(text)
    } else {
        text.to_owned()
    }
}

// ----------------------------------------------------------------------------

/// Bundles parameters for [`events`] to avoid `clippy::too_many_arguments` and
/// `clippy::fn_params_excessive_bools`.
struct EventsOptions {
    id: Id,
    wrap_width: f32,
    multiline: bool,
    password: bool,
    default_cursor_range: CCursorRange,
    owns_ime_events: bool,
    char_limit: usize,
    event_filter: EventFilter,
    return_key: Option<KeyboardShortcut>,
}

/// Check for (keyboard) events to edit the cursor and/or text.
fn events(
    ui: &crate::Ui,
    state: &mut TextEditState,
    text: &mut dyn TextBuffer,
    galley: &mut Arc<Galley>,
    layouter: &mut dyn FnMut(&Ui, &dyn TextBuffer, f32) -> Arc<Galley>,
    opts: &EventsOptions,
) -> (bool, CCursorRange) {
    let EventsOptions {
        id,
        wrap_width,
        multiline,
        password,
        default_cursor_range,
        owns_ime_events,
        char_limit,
        event_filter,
        return_key,
    } = *opts;

    let os = ui.os();

    let mut cursor_range = state.cursor.range(galley).unwrap_or(default_cursor_range);

    // We feed state to the undoer both before and after handling input
    // so that the undoer creates automatic saves even when there are no events for a while.
    state.undoer.lock().feed_state(
        ui.input(|i| i.time),
        &(cursor_range, text.as_str().to_owned()),
    );

    let copy_if_not_password = |ui: &Ui, text: String| {
        if !password {
            ui.copy_text(text);
        }
    };

    let mut any_change = false;

    let events = ui.input(|i| i.filtered_events(&event_filter));

    enum CursorMutation {
        Selection(CCursorRange),
        ImeComposition {
            cursor_range: CCursorRange,
            active_range: Option<core::ops::Range<CCursor>>,
        },
        ImeCompositionCursorRange(CCursorRange),
    }

    for event in &events {
        let did_mutate_text = match event {
            // First handle events that only changes the selection cursor, not the text:
            event if cursor_range.on_event(os, event, galley, id) => None,

            Event::Copy => {
                if !cursor_range.is_empty() {
                    copy_if_not_password(ui, cursor_range.slice_str(text.as_str()).to_owned());
                }
                None
            }
            Event::Cut => {
                if cursor_range.is_empty() {
                    None
                } else {
                    copy_if_not_password(ui, cursor_range.slice_str(text.as_str()).to_owned());
                    Some(CursorMutation::Selection(CCursorRange::one(
                        text.delete_selected(&cursor_range),
                    )))
                }
            }
            Event::Paste(text_to_insert) => {
                if text_to_insert.is_empty() {
                    None
                } else {
                    let ccursor = insert_replacing_selection(
                        text,
                        &cursor_range,
                        text_to_insert,
                        multiline,
                        char_limit,
                    );
                    Some(CursorMutation::Selection(CCursorRange::one(ccursor)))
                }
            }
            Event::AccessKitActionRequest(accesskit::ActionRequest {
                action: accesskit::Action::ReplaceSelectedText,
                target_node,
                target_tree,
                data: Some(accesskit::ActionData::Value(text_to_insert)),
            }) if *target_node == id.accesskit_id() && *target_tree == accesskit::TreeId::ROOT => {
                let ccursor = insert_replacing_selection(
                    text,
                    &cursor_range,
                    text_to_insert,
                    multiline,
                    char_limit,
                );
                Some(CursorMutation::Selection(CCursorRange::one(ccursor)))
            }
            Event::Text(text_to_insert) => {
                // Newlines are handled by `Key::Enter`.
                if !text_to_insert.is_empty() && text_to_insert != "\n" && text_to_insert != "\r" {
                    let mut ccursor = text.delete_selected(&cursor_range);

                    text.insert_text_at(&mut ccursor, text_to_insert, char_limit);

                    Some(CursorMutation::Selection(CCursorRange::one(ccursor)))
                } else {
                    None
                }
            }
            Event::Key {
                key: Key::Tab,
                pressed: true,
                modifiers,
                ..
            } if multiline => {
                let mut ccursor = text.delete_selected(&cursor_range);
                if modifiers.shift {
                    // TODO(emilk): support removing indentation over a selection?
                    text.decrease_indentation(&mut ccursor);
                } else {
                    text.insert_text_at(&mut ccursor, "\t", char_limit);
                }
                Some(CursorMutation::Selection(CCursorRange::one(ccursor)))
            }
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } if return_key.is_some_and(|return_key| {
                *key == return_key.logical_key && modifiers.matches_logically(return_key.modifiers)
            }) =>
            {
                if multiline {
                    let mut ccursor = text.delete_selected(&cursor_range);
                    text.insert_text_at(&mut ccursor, "\n", char_limit);
                    // TODO(emilk): if code editor, auto-indent by same leading tabs, + one if the lines end on an opening bracket
                    Some(CursorMutation::Selection(CCursorRange::one(ccursor)))
                } else {
                    ui.memory_mut(|mem| mem.surrender_focus(id)); // End input with enter
                    break;
                }
            }

            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } if (modifiers.matches_logically(Modifiers::COMMAND) && *key == Key::Y)
                || (modifiers.matches_logically(Modifiers::SHIFT | Modifiers::COMMAND)
                    && *key == Key::Z) =>
            {
                if let Some((redo_ccursor_range, redo_txt)) = state
                    .undoer
                    .lock()
                    .redo(&(cursor_range, text.as_str().to_owned()))
                {
                    text.replace_with(redo_txt);
                    Some(CursorMutation::Selection(*redo_ccursor_range))
                } else {
                    None
                }
            }

            Event::Key {
                key: Key::Z,
                pressed: true,
                modifiers,
                ..
            } if modifiers.matches_logically(Modifiers::COMMAND) => {
                if let Some((undo_ccursor_range, undo_txt)) = state
                    .undoer
                    .lock()
                    .undo(&(cursor_range, text.as_str().to_owned()))
                {
                    text.replace_with(undo_txt);
                    Some(CursorMutation::Selection(*undo_ccursor_range))
                } else {
                    None
                }
            }

            Event::Key {
                modifiers,
                key,
                pressed: true,
                ..
            } => check_for_mutating_key_press(os, &cursor_range, text, galley, modifiers, *key)
                .map(CursorMutation::Selection),
            Event::Ime(ime_event) if owns_ime_events => {
                /// Both `ImeEvent::Preedit("")` and `ImeEvent::Commit("")`
                /// might be emitted from different integrations to signify that
                /// the current IME composition should be cleared.
                ///
                /// Example integrations where only `ImeEvent::Preedit("")` of
                /// those two events is emitted when the last character is
                /// deleted with a backspace:
                /// - `egui-winit` on macOS 15.7.3.
                /// - `egui-winit` on Debian13 with gnome48 and wayland.
                ///
                /// An example integration where only `ImeEvent::Commit("")` of
                /// those two events is emitted when the last character is
                /// deleted with a backspace:
                /// - `eframe`'s web integration on Safari 26.2 (on macOS
                ///   15.7.3).
                ///
                /// ## Note
                ///
                /// The term “pre-edit string” is used by X11 and Wayland, and
                /// we use “pre-edit text” and “pre-edit range” here in the
                /// same manner.
                /// See: <https://wayland.app/protocols/input-method-unstable-v2>
                ///
                /// We previously referred to “pre-edit text” as “prediction”,
                /// which is not standard and can mean different things.
                fn clear_preedit_text(
                    text: &mut dyn TextBuffer,
                    preedit_range: &CCursorRange,
                ) -> CCursor {
                    text.delete_selected(preedit_range)
                }

                match ime_event {
                    #[expect(deprecated)]
                    ImeEvent::Enabled | ImeEvent::Disabled => None,
                    // Ignore `Preedit`/`Commit` events with empty text when
                    // there is no active IME composition.
                    //
                    // Some integrations may emit these events when there is no
                    // active IME composition (e.g. when `set_ime_allowed` or
                    // `set_ime_cursor_area` is called on `winit`'s `Window` on
                    // Wayland). Without this guard, they would clear any
                    // selected text.
                    //
                    // TODO(umajho): Ideally this would be handled by the
                    // integration, but since this guard is harmless for well-
                    // behaved integrations and also fixes the issue described
                    // above, it is good enough for now.
                    ImeEvent::Preedit {
                        text: composition_text,
                        ..
                    }
                    | ImeEvent::Commit(composition_text)
                        if composition_text.is_empty()
                            && !state.cursor_purpose.is_ime_composition() =>
                    {
                        None
                    }
                    ImeEvent::Preedit {
                        text: composition_text,
                        ..
                    }
                    | ImeEvent::Commit(composition_text)
                        if composition_text == "\n" || composition_text == "\r" =>
                    {
                        None
                    }
                    ImeEvent::Preedit {
                        text: preedit_text,
                        active_range_chars,
                    } => {
                        let mut ccursor = clear_preedit_text(text, &cursor_range);

                        if preedit_text.is_empty() {
                            Some(CursorMutation::Selection(CCursorRange::one(ccursor)))
                        } else {
                            let start_cursor = ccursor;
                            text.insert_text_at(&mut ccursor, preedit_text, char_limit);
                            Some(CursorMutation::ImeComposition {
                                cursor_range: CCursorRange::two(start_cursor, ccursor),
                                active_range: active_range_chars.clone().map(|range| {
                                    CCursor::new(range.start)..CCursor::new(range.end)
                                }),
                            })
                        }
                    }
                    ImeEvent::Commit(commit_text) => {
                        state.cursor_purpose = TextEditCursorPurpose::Selection;
                        let mut ccursor = clear_preedit_text(text, &cursor_range);

                        if !commit_text.is_empty() {
                            text.insert_text_at(&mut ccursor, commit_text, char_limit);
                        }

                        Some(CursorMutation::Selection(CCursorRange::one(ccursor)))
                    }
                    ImeEvent::DeleteSurrounding {
                        before_chars,
                        after_chars,
                    } => Some(CursorMutation::ImeCompositionCursorRange(
                        text.delete_surrounding_chars(cursor_range, *before_chars, *after_chars),
                    )),
                }
            }

            _ => None,
        };

        if let Some(cursor_mutation) = did_mutate_text {
            any_change = true;

            // Layout again to avoid frame delay, and to keep `text` and `galley` in sync.
            *galley = layouter(ui, text, wrap_width);

            // Set cursor_range using new galley:
            match cursor_mutation {
                CursorMutation::Selection(new_cursor_range) => {
                    cursor_range = new_cursor_range;
                    state.cursor_purpose = TextEditCursorPurpose::Selection;
                }
                CursorMutation::ImeComposition {
                    cursor_range: new_cursor_range,
                    active_range,
                } => {
                    cursor_range = new_cursor_range;
                    state.cursor_purpose = TextEditCursorPurpose::ImeComposition { active_range };
                }
                CursorMutation::ImeCompositionCursorRange(new_cursor_range) => {
                    cursor_range = new_cursor_range;
                }
            }
        }
    }

    state.cursor.set_char_range(Some(cursor_range));

    state.undoer.lock().feed_state(
        ui.input(|i| i.time),
        &(cursor_range, text.as_str().to_owned()),
    );

    (any_change, cursor_range)
}

/// Replace the selection with `text_to_insert`, the way a paste does: single-line fields turn
/// newlines into spaces, and `char_limit` is respected. Returns the cursor after the insertion.
fn insert_replacing_selection(
    text: &mut dyn TextBuffer,
    cursor_range: &CCursorRange,
    text_to_insert: &str,
    multiline: bool,
    char_limit: usize,
) -> CCursor {
    let mut ccursor = text.delete_selected(cursor_range);
    if multiline {
        text.insert_text_at(&mut ccursor, text_to_insert, char_limit);
    } else {
        let single_line = text_to_insert.replace(['\r', '\n'], " ");
        text.insert_text_at(&mut ccursor, &single_line, char_limit);
    }
    ccursor
}

/// The text of the last [`accesskit::Action::SetValue`] request for this widget, if any.
fn accesskit_set_text_request(ui: &Ui, id: Id) -> Option<String> {
    ui.input(|input| {
        use accesskit::{Action, ActionData};
        input
            .accesskit_action_requests(id, Action::SetValue)
            .filter_map(|request| match &request.data {
                Some(ActionData::Value(value)) => Some(value.to_string()),
                _ => None,
            })
            .last()
    })
}

// ----------------------------------------------------------------------------

/// Returns `Some(new_cursor)` if we did mutate `text`.
fn check_for_mutating_key_press(
    os: OperatingSystem,
    cursor_range: &CCursorRange,
    text: &mut dyn TextBuffer,
    galley: &Galley,
    modifiers: &Modifiers,
    key: Key,
) -> Option<CCursorRange> {
    match key {
        Key::Backspace => {
            let ccursor = if modifiers.mac_cmd {
                text.delete_paragraph_before_cursor(galley, cursor_range)
            } else if let Some(cursor) = cursor_range.single() {
                if modifiers.alt || modifiers.ctrl {
                    // alt on mac, ctrl on windows
                    text.delete_previous_word(cursor)
                } else {
                    text.delete_previous_char(cursor)
                }
            } else {
                text.delete_selected(cursor_range)
            };
            Some(CCursorRange::one(ccursor))
        }

        Key::Delete if !modifiers.shift || os != OperatingSystem::Windows => {
            let ccursor = if modifiers.mac_cmd {
                text.delete_paragraph_after_cursor(galley, cursor_range)
            } else if let Some(cursor) = cursor_range.single() {
                if modifiers.alt || modifiers.ctrl {
                    // alt on mac, ctrl on windows
                    text.delete_next_word(cursor)
                } else {
                    text.delete_next_char(cursor)
                }
            } else {
                text.delete_selected(cursor_range)
            };
            let ccursor = CCursor {
                prefer_next_row: true,
                ..ccursor
            };
            Some(CCursorRange::one(ccursor))
        }

        Key::H if modifiers.ctrl => {
            let ccursor = text.delete_previous_char(cursor_range.primary);
            Some(CCursorRange::one(ccursor))
        }

        Key::K if modifiers.ctrl => {
            let ccursor = text.delete_paragraph_after_cursor(galley, cursor_range);
            Some(CCursorRange::one(ccursor))
        }

        Key::U if modifiers.ctrl => {
            let ccursor = text.delete_paragraph_before_cursor(galley, cursor_range);
            Some(CCursorRange::one(ccursor))
        }

        Key::W if modifiers.ctrl => {
            let ccursor = if let Some(cursor) = cursor_range.single() {
                text.delete_previous_word(cursor)
            } else {
                text.delete_selected(cursor_range)
            };
            Some(CCursorRange::one(ccursor))
        }

        _ => None,
    }
}

/// How far the middle of a capital's ink sits below the middle of its row box, in points, for
/// `font`. Used to lift vertically centred single-row text so its capitals read centred; see
/// its use in [`crate::TextEdit`]'s paint (SolidCraft #23381). Lays out one fixed probe glyph
/// rather than reading the laid-out text, so the result follows the font, its size and the
/// pixels-per-point, and never moves with what is typed.
pub fn cap_ink_rise(painter: &Painter, font: &FontId) -> f32 {
    let job = LayoutJob::single_section(
        "H".to_owned(),
        TextFormat::simple(font.clone(), Color32::WHITE),
    );
    let probe = painter.layout_job(job);
    let row = &probe.rows[0];
    row.visuals.mesh_bounds.center().y - 0.5 * row.size.y
}

/// How far to lift `galley` so a vertically centred line of text reads centred in its row
/// box: [`cap_ink_rise`] for the font `galley` was laid out with, or `0.0` for a multi-row
/// galley, which is centred as a block rather than on one baseline. Use with
/// [`Align::Center`] on the cross axis of whatever contains the text (SolidCraft #23381).
pub fn galley_cap_ink_rise(painter: &Painter, galley: &Galley) -> f32 {
    if galley.rows.len() != 1 {
        return 0.0;
    }
    let font = galley.job.sections.first().map_or_else(
        || {
            let ctx = painter.ctx();
            TextStyle::Body.resolve(&ctx.style_of(ctx.theme()))
        },
        |section| section.format.font_id.clone(),
    );
    cap_ink_rise(painter, &font)
}
