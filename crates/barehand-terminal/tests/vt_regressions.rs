//! End-to-end VT regressions: keep the observable grid, cursor, history and replies in sync.

use barehand_terminal::cell::char_width;
use barehand_terminal::{ColorWord, CursorShape, FlatCell, Line, Selection, Terminal, row_columns};

fn text(t: &Terminal, row: usize) -> String {
    t.screen().visible_line(row).unwrap().text()
}

fn flat(t: &Terminal) -> Vec<String> {
    (0..t.screen().flat_len())
        .filter_map(|i| t.screen().flat_line(i))
        .map(Line::text)
        .collect()
}

fn assert_grid(t: &Terminal) {
    let screen = t.screen();
    assert!(screen.cursor().row < screen.rows());
    assert!(screen.cursor().col < screen.cols());
    assert!(screen.scroll_top() <= screen.max_scroll());
    for row in 0..screen.flat_len() {
        let line = screen.flat_line(row).unwrap();
        assert!(line.len() <= usize::from(screen.cols()));
        if screen.cols() > 1 {
            assert_eq!(row_columns(line.cells()) as usize, line.len(), "{line:?}");
        }
        for (at, cell) in line.cells().iter().enumerate() {
            if cell.is_spacer() {
                assert!(at > 0);
                assert_eq!(line.cell(at - 1).columns(), 2);
                assert_eq!(line.cell(at - 1).attrs, cell.attrs);
            } else if cell.columns() == 2 && screen.cols() > 1 {
                assert!(line.cell(at + 1).is_spacer(), "{line:?}");
            }
        }
    }
}

#[test]
fn partial_erases_keep_suffixes_and_clear_only_the_intersected_glyph() {
    for (edit, want) in [
        ("\x1b[3G\x1b[1K", "   def"),
        ("\x1b[3G\x1b[1J", "   def"),
        ("\x1b[3G\x1b[2X", "ab  ef"),
        ("\x1b[3G\x1b[0X", "ab def"),
    ] {
        let mut t = Terminal::new(12, 2);
        t.feed(b"abcdef");
        t.feed(edit.as_bytes());
        assert_eq!(text(&t, 0), want, "{edit:?}");
    }
    for (edit, want) in [
        ("\x1b[2G!", "a! bc"),
        ("\x1b[3G!", "a !bc"),
        ("\x1b[3G\x1b[X", "a  bc"),
        ("\x1b[2G\x1b[P", "a bc"),
        ("\x1b[3G\x1b[P", "a bc"),
        ("\x1b[3G\x1b[@", "a   bc"),
        ("\x1b[1G語", "語 bc"),
        ("\x1b[1G\x1b[3@", "   a漢\u{301}"),
        ("\x1b[1G\x1b[4@", "    a"),
    ] {
        let mut t = Terminal::new(6, 2);
        t.feed("a漢\u{301}bc".as_bytes());
        t.feed(edit.as_bytes());
        assert_eq!(text(&t, 0), want, "{edit:?}");
        assert_grid(&t);
    }
}

#[test]
fn scrolling_recycled_lines_never_restores_old_text_or_attributes() {
    for prefix in ["", "\x1b[?1049h"] {
        let mut t = Terminal::with_scrollback(5, 3, 1);
        t.feed(prefix.as_bytes());
        t.feed(b"0123456789abcde\x1b[41m\x1b[3S");
        for i in 0..3 {
            let line = t.screen().visible_line(i).unwrap();
            assert!(!line.wrapped);
            assert_eq!(line.text(), "");
            assert_eq!(line.cell(4).attrs.bg, ColorWord::indexed(1));
        }
        t.feed(b"\x1b[0m\x1b[2T");
        assert!(t.screen().visible_line(0).unwrap().is_empty());
        assert_eq!(t.screen().scrollback_len(), usize::from(prefix.is_empty()));
    }
}

#[test]
fn addressing_outside_the_margins_cannot_scroll_or_edit_the_region() {
    let mut t = Terminal::new(8, 5);
    t.feed(b"A\r\nB\r\nC\r\nD\r\nE\x1b[2;3r");
    t.feed(b"\x1bM\x1b[4;1H\x1b[L\x1b[M\n");
    assert_eq!(t.screen().cursor().row, 4);
    t.feed(b"\n");
    assert_eq!(flat(&t), ["A", "B", "C", "D", "E"]);
    t.feed(b"\x1b[0;0r");
    t.resize(8, 7);
    assert_eq!(t.screen().region(), (0, 6));
    t.feed(b"\x1b[5;1H\n!\n?");
    assert_eq!(text(&t, 5), "!");
    assert_eq!(text(&t, 6), " ?");
}

#[test]
fn resizing_keeps_the_cursor_after_a_preceding_paragraph_collapses() {
    let mut t = Terminal::new(4, 4);
    t.feed(b"abcdefghij\r\nxy");
    t.resize(20, 4);
    t.feed(b"!");
    assert_eq!(flat(&t), ["abcdefghij", "xy!", "", ""]);
    t.feed(b"\x1b[1;1H");
    t.resize(20, 1);
    assert_eq!(flat(&t), ["abcdefghij"]);
    assert_eq!(t.screen().dropped_lines(), 3);
    t.resize(20, 4);
    assert_eq!(flat(&t), ["abcdefghij", "", "", ""]);
}

#[test]
fn fixed_columns_restore_unedited_tails_in_history_and_on_screen() {
    let mut t = Terminal::new(16, 2);
    t.feed("\x1b[?7l1234\x1b[31m漢字\x1b[0m\r\n0123456789\r\nlast".as_bytes());
    t.resize(5, 2);
    assert_eq!(flat(&t), ["1234", "01234", "last"]);
    assert_grid(&t);
    t.resize(7, 2);
    assert_eq!(flat(&t), ["1234漢", "0123456", "last"]);
    assert_grid(&t);
    t.resize(16, 2);
    assert_eq!(flat(&t), ["1234漢字", "0123456789", "last"]);
    assert_eq!(t.screen().flat_line(0).unwrap().cell(6).attrs.fg, ColorWord::indexed(1));
    assert_grid(&t);
}

#[test]
fn edits_to_narrowed_rows_discard_the_old_tail_before_widening() {
    for edit in ["\rnew", "\r\x1b[K", "\r\x1b[P", "\r\x1b[@", "\x1b[5GX", "\x1b[5G語"] {
        let mut t = Terminal::new(16, 2);
        t.feed("\x1b[?7l1234漢OLD".as_bytes());
        t.resize(5, 2);
        t.feed(edit.as_bytes());
        assert_grid(&t);
        let edited = text(&t, 0);
        t.resize(16, 2);
        assert_eq!(text(&t, 0), edited, "{edit:?}");
        assert!(!edited.contains("OLD"));
        assert_grid(&t);
    }
}

#[test]
fn a_pager_saving_its_own_cursor_cannot_move_the_hidden_shell_prompt() {
    for mode in ["", "\x1b[?7l"] {
        for save in ["\x1b7", "\x1b[s", "\x1b[?1048h"] {
            let mut t = Terminal::new(20, 6);
            t.feed(mode.as_bytes());
            t.feed(b"one\r\ntwo\r\nthree\r\n$ \x1b[?1049h\x1b[1;9H");
            t.feed(save.as_bytes());
            t.resize(12, 2);
            t.feed(b"\x1b[?1049lx");
            assert_eq!(flat(&t), ["one", "two", "three", "$ x"]);
            assert_eq!(t.screen().scrollback_len(), 2);
            t.resize(20, 6);
            assert_eq!(text(&t, 3), "$ x");
            assert_grid(&t);
        }
    }
}

#[test]
fn saved_positions_and_deferred_wrap_follow_the_new_right_margin() {
    for (save, restore) in [("\x1b7", "\x1b8"), ("\x1b[s", "\x1b[u"), ("\x1b[?1048h", "\x1b[?1048l")] {
        let mut t = Terminal::new(8, 4);
        t.feed(b"\x1b[4;8H");
        t.feed(save.as_bytes());
        t.resize(4, 2);
        t.feed(restore.as_bytes());
        t.feed(b"X\x1b[31mY");
        assert_eq!(text(&t, 0), "   X");
        assert_eq!(text(&t, 1), "Y");
        assert_grid(&t);
        let mut t = Terminal::new(4, 2);
        t.feed(b"abcd");
        t.feed(save.as_bytes());
        t.resize(8, 2);
        t.feed(restore.as_bytes());
        t.feed(b"!");
        assert_eq!(text(&t, 0), "abcd!");
    }
}

#[test]
fn a_resize_preserves_the_next_write_position_in_both_buffers() {
    for (before, after, text) in [(4, 8, "abcd"), (8, 4, "abcd"), (4, 2, "abcd"), (8, 3, "a漢")] {
        for parked in [false, true] {
            let mut t = Terminal::new(before, 6);
            t.feed(text.as_bytes());
            if parked {
                t.feed(b"\x1b[?1049hOTHER");
            }
            t.resize(after, 6);
            if parked {
                t.feed(b"\x1b[?1049l");
            }
            t.feed(b"!");
            assert_eq!(
                t.screen().logical_text(0),
                format!("{text}!"),
                "{before}->{after} {parked}"
            );
            assert_grid(&t);
        }
    }
}

#[test]
fn one_column_round_trips_wide_heads_marks_and_tails_without_phantom_rows() {
    let mut t = Terminal::new(1, 6);
    t.feed("漢\u{301}👍🏽x".as_bytes());
    assert_eq!(flat(&t), ["漢\u{301}", "👍🏽", "x", "", "", ""]);
    for width in [12, 3, 1, 2, 12] {
        t.resize(width, 6);
        assert_grid(&t);
        assert_eq!(t.screen().logical_text(0), "漢\u{301}👍🏽x");
    }
    t.feed(b"!");
    assert_eq!(text(&t, 0), "漢\u{301}👍🏽x!");
    for c in ['\u{1dc0}', '\u{fe21}', '\u{e0100}', '\u{094d}', '🏽'] {
        assert_eq!(char_width(c), 0);
    }
    for c in ['✅', '⚡', '⌚', '🫠', '漢'] {
        assert_eq!(char_width(c), 2);
    }
}

#[test]
fn a_narrow_reflow_keeps_only_the_latest_bounded_prefix_and_counts_each_eviction_once() {
    let mut t = Terminal::with_scrollback(128, 2, 3);
    t.feed(&[b'a'; 125]);
    t.feed(b"bcd");
    t.resize(1, 2);
    assert_eq!(flat(&t), ["a", "b", "c", "d", ""]);
    assert_eq!(t.screen().dropped_lines(), 124);
    assert_grid(&t);
}

#[test]
fn scrollback_view_is_pinned_until_the_viewed_text_is_evicted() {
    let mut t = Terminal::with_scrollback(8, 2, 3);
    t.feed(b"A\r\nB\r\nC\r\nD");
    t.screen_mut().set_scroll_top(1);
    for row in ["E", "F"] {
        t.feed(format!("\r\n{row}").as_bytes());
        assert_eq!(t.screen().view_line(0).unwrap().text(), "B");
        assert!(t.screen().view_line(2).is_none());
        assert!(t.screen().view_line(usize::MAX).is_none());
    }
    t.screen_mut().set_scrollback_cap(1);
    assert_eq!(t.screen().scroll_top(), 1);
    t.screen_mut().clear_scrollback();
    assert_eq!(t.screen().scroll_top(), 0);
}

#[test]
fn selection_preserves_hard_blank_lines_and_soft_wrap_spaces() {
    let mut t = Terminal::new(4, 5);
    t.feed("\r\nabc 漢x\r\n!".as_bytes());
    let sel = Selection {
        anchor: FlatCell { row: 0, col: 0 },
        head: FlatCell { row: 3, col: 3 },
    };
    assert_eq!(t.screen().selected_text(&sel), "\nabc 漢x\n!");
    assert_eq!(t.screen().logical_text(1), "abc 漢x");
    assert_eq!(t.screen().selected_text(&Selection::point(2, 1)), "漢");
    assert_eq!(t.screen().selected_text(&Selection::point(99, 1)), "");
}

#[test]
fn malformed_and_overlong_csi_never_dispatch_a_truncated_prefix() {
    let mut t = Terminal::new(8, 3);
    let seq = format!("\x1b[{}31mA\x1b[1 2qB", "1;".repeat(barehand_terminal::MAX_PARAMS));
    for byte in seq.bytes() {
        t.feed(&[byte]);
    }
    assert_eq!(text(&t, 0), "AB");
    assert_eq!(t.screen().pen(), barehand_terminal::Attrs::DEFAULT);
    assert_eq!(t.screen().cursor().shape, CursorShape::Block);
    assert!(!t.mid_sequence());
}

#[test]
fn newline_mode_only_changes_line_feed_not_index_or_next_line() {
    let mut t = Terminal::new(10, 4);
    t.feed(b"\x1b[20hAB\x1bD\x1b[6n\n\x1b[6nCD\x1bE\x1b[6n");
    assert_eq!(t.take_reply(), b"\x1b[2;3R\x1b[3;1R\x1b[4;1R");
}

#[test]
fn standard_csi_queries_use_the_modes_that_drive_input_and_rendering() {
    let mut t = Terminal::new(10, 4);
    t.feed(b"abc\x1b[0E\x1b[6n\x1b[4G\x1b[F\x1b[6n");
    assert_eq!(t.take_reply(), b"\x1b[2;1R\x1b[1;1R");
    t.feed(b"\x1b[20h\x1b[20$p\x1b[?2004h\x1b[?2004$p\x1b[?9999$p");
    assert_eq!(t.take_reply(), b"\x1b[20;1$y\x1b[?2004;1$y\x1b[?9999;0$y");
    t.feed(b"\x1b[6 q");
    assert_eq!(t.screen().cursor().shape, CursorShape::Bar);
    t.feed(b"\x1b[?12h");
    assert_eq!(t.screen().cursor().shape, CursorShape::BlinkBar);
}

#[test]
fn osc_7_handles_bare_paths_and_osc8_slots_stay_stable_without_a_key_map() {
    let mut t = Terminal::new(10, 4);
    t.feed(b"\x1b]7;C:/work/sub\x07");
    assert_eq!(t.screen().cwd(), Some("C:/work/sub"));
    t.feed(b"\x1b]7;file:///C:/Users/test\x07");
    assert_eq!(t.screen().cwd(), Some("C:/Users/test"));

    t.feed(b"\x1b]8;id=a;https://one.test\x07x\x1b]8;;\x07");
    t.feed(b"\x1b]8;id=a;https://one.test\x07y\x1b]8;;\x07");
    t.feed(b"\x1b]8;;https://two.test\x07z\x1b]8;;\x07");
    assert_eq!(t.screen().link_count(), 2, "reopening the same target reuses its slot");
    let row = t.screen().visible_line(0).unwrap();
    assert_eq!(row.cell(0).attrs.link, row.cell(1).attrs.link);
    assert_eq!(row.cell(2).attrs.link, 2);
}

#[test]
fn recognized_urls_require_a_host_after_the_scheme() {
    use barehand_terminal::render::url_ranges;
    assert!(url_ranges("http:// and https://\"").is_empty());
    let found = url_ranges("see https://a.test/path. next");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].2, "https://a.test/path");
}

#[test]
fn mixed_edits_and_resizes_preserve_the_grid_across_arbitrary_byte_boundaries() {
    const OPS: &[&str] = &[
        "a",
        "漢",
        "語\u{301}",
        "👍🏽",
        "\r\n",
        "\x1b[31m",
        "\x1b[44m",
        "\x1b[0m",
        "\x1b[2;1H",
        "\x1b[3G",
        "\x1b[2K",
        "\x1b[1J",
        "\x1b[0K",
        "\x1b[3X",
        "\x1b[2P",
        "\x1b[@",
        "\x1b[4h",
        "\x1b[4l",
        "\x1b[L",
        "\x1b[M",
        "\x1b[3S",
        "\x1b[2T",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[2;4r",
        "\x1b[r",
        "\x1b[6n",
    ];
    let mut whole = Terminal::with_scrollback(9, 4, 7);
    let mut split = whole.clone();
    let mut seed = 0x3a55_1701u32;
    for step in 0..2048 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        if step % 11 == 0 {
            let cols = (seed % 11 + 1) as u16;
            let rows = ((seed >> 16) % 6 + 1) as u16;
            whole.resize(cols, rows);
            split.resize(cols, rows);
        } else {
            let bytes = OPS[(seed as usize) % OPS.len()].as_bytes();
            whole.feed(bytes);
            for byte in bytes {
                split.feed(std::slice::from_ref(byte));
            }
        }
        assert_grid(&whole);
        let a = whole.screen();
        let b = split.screen();
        assert_eq!(a.cursor(), b.cursor(), "step {step}");
        assert_eq!(a.flat_len(), b.flat_len());
        for i in 0..a.flat_len() {
            assert_eq!(a.flat_line(i), b.flat_line(i), "step {step}, row {i}");
        }
        assert_eq!(whole.take_reply(), split.take_reply());
        assert_eq!(whole.take_events(), split.take_events());
    }
}
