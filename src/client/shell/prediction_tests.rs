use super::*;

const CONTEXT: u64 = 7;
const INNER: SurfaceRect = SurfaceRect {
    x: 0,
    y: 0,
    width: 24,
    height: 3,
};

fn frame(lines: [&str; 3], cursor: (u16, u16)) -> FrameData {
    let lines = lines.map(|line| format!("{line:<24}"));
    let buffer = ratatui::buffer::Buffer::with_lines(lines);
    FrameData::from_ratatui_buffer_with_hyperlinks(
        &buffer,
        Some(CursorState {
            x: cursor.0,
            y: cursor.1,
            visible: true,
            shape: 2,
        }),
        &[],
    )
}

fn view(frame: &FrameData) -> PredictionView<'_> {
    PredictionView {
        context: CONTEXT,
        frame,
        inner: INNER,
    }
}

fn ms(start: Instant, millis: u64) -> Instant {
    start + Duration::from_millis(millis)
}

/// Types `a` at a shell prompt and lets the pane echo it after `rtt`, confirming the epoch.
fn confirmed(
    mode: PredictiveEchoConfig,
    start: Instant,
    rtt: u64,
) -> (PredictionEngine, FrameData) {
    let mut engine = PredictionEngine::new(mode);
    let prompt = frame(["$", "", ""], (2, 0));
    engine.predict(&view(&prompt), 'a', start);
    let echoed = frame(["$ a", "", ""], (3, 0));
    engine.reconcile(Some(&view(&echoed)), ms(start, rtt));
    assert!(
        engine.pending.is_empty(),
        "the echo confirms the prediction"
    );
    assert_eq!(engine.epoch, Epoch::Confirmed);
    (engine, echoed)
}

fn drawn_row(
    engine: &PredictionEngine,
    base: &FrameData,
    now: Instant,
) -> (String, PredictionDraw, Option<CursorState>) {
    let mut composed = base.clone();
    let draw = engine.draw(Some(&view(base)), &mut composed, (0, 0), now);
    let row = composed.cells[..usize::from(composed.width)]
        .iter()
        .map(|cell| cell.symbol.as_str())
        .collect::<String>();
    (row.trim_end().to_owned(), draw, composed.cursor)
}

#[test]
fn tentative_predictions_stay_hidden_until_the_pane_echoes_one() {
    let start = Instant::now();
    let mut engine = PredictionEngine::new(PredictiveEchoConfig::Always);
    let prompt = frame(["$", "", ""], (2, 0));
    engine.predict(&view(&prompt), 'a', start);

    assert_eq!(engine.pending.len(), 1, "the prediction is tracked");
    assert!(!engine.visible());
    assert!(!engine.take_repaint());
    let (row, draw, _) = drawn_row(&engine, &prompt, start);
    assert_eq!((row.as_str(), draw), ("$", PredictionDraw::Nothing));

    let echoed = frame(["$ a", "", ""], (3, 0));
    engine.reconcile(Some(&view(&echoed)), ms(start, 40));
    assert_eq!(engine.epoch, Epoch::Confirmed);
    assert_eq!(engine.srtt, Some(Duration::from_millis(40)));

    engine.predict(&view(&echoed), 'b', ms(start, 50));
    assert!(
        engine.visible(),
        "a confirmed epoch shows new predictions at once"
    );
    assert!(engine.take_repaint());
    let (row, draw, cursor) = drawn_row(&engine, &echoed, ms(start, 50));
    assert_eq!(row, "$ ab");
    assert_eq!(draw, PredictionDraw::Drawn(ms(start, 50)));
    assert_eq!(cursor.map(|cursor| (cursor.x, cursor.y)), Some((4, 0)));
}

#[test]
fn password_prompt_that_never_echoes_never_draws() {
    let start = Instant::now();
    let mut engine = PredictionEngine::new(PredictiveEchoConfig::Always);
    let prompt = frame(["Password:", "", ""], (10, 0));
    for (index, ch) in "hunter".chars().enumerate() {
        let now = ms(start, index as u64 * 30);
        engine.predict(&view(&prompt), ch, now);
        engine.reconcile(Some(&view(&prompt)), now);
        assert!(!engine.visible());
        let (row, draw, _) = drawn_row(&engine, &prompt, now);
        assert_eq!((row.as_str(), draw), ("Password:", PredictionDraw::Nothing));
    }
    assert!(!engine.pending.is_empty());
    let expiry = engine.deadline().expect("pending predictions expire");
    assert!(
        !engine.tick(expiry),
        "nothing was drawn, so nothing needs a repaint"
    );
    assert!(engine.pending.is_empty(), "unechoed predictions expire");
}

#[test]
fn delayed_echo_confirms_then_later_keys_draw_immediately_and_underlined() {
    let start = Instant::now();
    let (mut engine, echoed) = confirmed(PredictiveEchoConfig::Adaptive, start, 120);
    engine.predict(&view(&echoed), 'b', ms(start, 130));
    engine.predict(&view(&echoed), 'c', ms(start, 140));
    assert!(
        engine.visible(),
        "a 120ms echo is slow enough for adaptive mode"
    );
    let mut composed = echoed.clone();
    engine.draw(Some(&view(&echoed)), &mut composed, (0, 0), ms(start, 140));
    for col in [3, 4] {
        let cell = &composed.cells[col];
        assert_ne!(
            cell.modifier & ratatui::style::Modifier::UNDERLINED.bits(),
            0,
            "slow links underline unconfirmed glyphs"
        );
    }
    assert_eq!(composed.cells[3].symbol, "b");
    assert_eq!(composed.cells[4].symbol, "c");

    // The pane echoes `b` only: it is confirmed and `c` keeps waiting.
    let partial = frame(["$ ab", "", ""], (4, 0));
    engine.reconcile(Some(&view(&partial)), ms(start, 250));
    assert_eq!(engine.pending.len(), 1);
    assert_eq!(engine.pending[0].ch, 'c');
}

#[test]
fn adaptive_mode_hides_predictions_on_a_fast_link() {
    let start = Instant::now();
    let (mut adaptive, echoed) = confirmed(PredictiveEchoConfig::Adaptive, start, 10);
    adaptive.predict(&view(&echoed), 'b', ms(start, 20));
    assert!(!adaptive.visible());
    assert_eq!(
        drawn_row(&adaptive, &echoed, ms(start, 20)).1,
        PredictionDraw::Nothing
    );

    let (mut always, echoed) = confirmed(PredictiveEchoConfig::Always, start, 10);
    always.predict(&view(&echoed), 'b', ms(start, 20));
    assert!(always.visible());
    let mut composed = echoed.clone();
    always.draw(Some(&view(&echoed)), &mut composed, (0, 0), ms(start, 20));
    assert_eq!(
        composed.cells[3].modifier, 0,
        "a fresh glyph on a fast link is not underlined"
    );
}

#[test]
fn a_different_echo_clears_every_prediction_and_starts_a_tentative_epoch() {
    let start = Instant::now();
    let (mut engine, echoed) = confirmed(PredictiveEchoConfig::Always, start, 40);
    engine.predict(&view(&echoed), 'b', ms(start, 50));
    engine.predict(&view(&echoed), 'c', ms(start, 50));
    let wrong = frame(["$ ax", "", ""], (4, 0));
    engine.reconcile(Some(&view(&wrong)), ms(start, 90));
    assert!(engine.pending.is_empty());
    assert_eq!(engine.epoch, Epoch::Tentative);

    engine.predict(&view(&wrong), 'd', ms(start, 100));
    assert!(
        !engine.visible(),
        "the next prediction waits for a new echo"
    );
}

#[test]
fn cursor_leaving_the_predicted_row_clears_predictions() {
    let start = Instant::now();
    let (mut engine, echoed) = confirmed(PredictiveEchoConfig::Always, start, 40);
    engine.predict(&view(&echoed), 'b', ms(start, 50));
    let moved = frame(["$ a", "", ""], (0, 1));
    engine.reconcile(Some(&view(&moved)), ms(start, 60));
    assert!(engine.pending.is_empty());
    assert_eq!(engine.epoch, Epoch::Tentative);
}

#[test]
fn a_scrolled_or_shifted_row_clears_predictions() {
    let start = Instant::now();
    for changed in [
        // Output scrolled the screen: the cursor row now holds other text.
        frame(["ls", "$ a", ""], (3, 0)),
        // Text right of the cursor moved, as an insertion would.
        frame(["$ a      zz", "", ""], (3, 0)),
    ] {
        let (mut engine, _) = confirmed(PredictiveEchoConfig::Always, start, 40);
        let prompt = frame(["$ a", "", ""], (3, 0));
        engine.predict(&view(&prompt), 'b', ms(start, 50));
        engine.reconcile(Some(&view(&changed)), ms(start, 60));
        assert!(engine.pending.is_empty());
        assert_eq!(engine.epoch, Epoch::Tentative);
    }
}

#[test]
fn unchanged_surfaces_keep_predictions_waiting() {
    let start = Instant::now();
    let (mut engine, echoed) = confirmed(PredictiveEchoConfig::Always, start, 40);
    engine.predict(&view(&echoed), 'b', ms(start, 50));
    engine.reconcile(Some(&view(&echoed)), ms(start, 60));
    assert_eq!(engine.pending.len(), 1);
    assert!(engine.visible());
}

#[test]
fn drawn_predictions_expire_and_request_a_repaint_without_server_output() {
    let start = Instant::now();
    let (mut engine, echoed) = confirmed(PredictiveEchoConfig::Always, start, 40);
    engine.predict(&view(&echoed), 'b', ms(start, 50));
    let mut composed = echoed.clone();
    let draw = engine.draw(Some(&view(&echoed)), &mut composed, (0, 0), ms(start, 50));
    engine.commit_draw(draw);
    engine.take_repaint();

    let timeout = Duration::from_millis(250);
    assert_eq!(
        engine.timeout(),
        timeout,
        "2*40ms+50ms is raised to the floor"
    );
    let expiry = ms(start, 50) + timeout;
    assert!(engine.deadline().is_some_and(|deadline| deadline <= expiry));
    engine.tick(expiry - Duration::from_millis(1));
    assert!(
        !engine.pending.is_empty(),
        "nothing expires before the timeout"
    );
    assert!(engine.tick(expiry), "the drawn glyph must be erased");
    assert!(engine.pending.is_empty());
    assert_eq!(engine.epoch, Epoch::Tentative);
}

#[test]
fn timeout_follows_the_measured_round_trip_within_bounds() {
    let mut engine = PredictionEngine::new(PredictiveEchoConfig::Always);
    assert_eq!(
        engine.timeout(),
        MAX_TIMEOUT,
        "unknown links wait for the slowest echo"
    );
    engine.srtt = Some(Duration::from_millis(300));
    assert_eq!(engine.timeout(), Duration::from_millis(650));
    engine.srtt = Some(Duration::from_secs(2));
    assert_eq!(engine.timeout(), MAX_TIMEOUT);
}

#[test]
fn unpredictable_input_resets_and_erases_drawn_predictions() {
    let start = Instant::now();
    let (mut engine, echoed) = confirmed(PredictiveEchoConfig::Always, start, 40);
    engine.predict(&view(&echoed), 'b', ms(start, 50));
    let mut composed = echoed.clone();
    let draw = engine.draw(Some(&view(&echoed)), &mut composed, (0, 0), ms(start, 50));
    engine.commit_draw(draw);
    engine.take_repaint();

    engine.reset();
    assert!(engine.pending.is_empty());
    assert_eq!(engine.epoch, Epoch::Tentative);
    assert!(engine.take_repaint(), "the drawn glyph must be erased");
}

#[test]
fn context_change_invalidates_predictions() {
    let start = Instant::now();
    let (mut engine, echoed) = confirmed(PredictiveEchoConfig::Always, start, 40);
    engine.predict(&view(&echoed), 'b', ms(start, 50));
    let other = PredictionView {
        context: CONTEXT + 1,
        frame: &echoed,
        inner: INNER,
    };
    let mut composed = echoed.clone();
    assert_eq!(
        engine.draw(Some(&other), &mut composed, (0, 0), ms(start, 50)),
        PredictionDraw::Invalid
    );
    engine.reconcile(None, ms(start, 60));
    assert!(
        engine.pending.is_empty(),
        "an ineligible pane drops predictions"
    );
}

#[test]
fn only_plain_blank_cells_inside_the_pane_accept_predictions() {
    let start = Instant::now();
    let cases: Vec<(&str, FrameData, char)> = vec![
        ("non-printable", frame(["$", "", ""], (2, 0)), '\t'),
        ("non-ascii", frame(["$", "", ""], (2, 0)), 'é'),
        ("non-blank target", frame(["$ hint", "", ""], (2, 0)), 'a'),
        ("last column", frame(["$", "", ""], (23, 0)), 'a'),
        ("outside the pane", frame(["$", "", ""], (24, 0)), 'a'),
        (
            "wide continuation",
            {
                let mut frame = frame(["$", "", ""], (2, 0));
                frame.cells[2].symbol.clear();
                frame
            },
            'a',
        ),
        (
            "hidden cursor",
            {
                let mut frame = frame(["$", "", ""], (2, 0));
                frame.cursor.as_mut().unwrap().visible = false;
                frame
            },
            'a',
        ),
        (
            "visibly styled blank",
            {
                let mut frame = frame(["$", "", ""], (2, 0));
                frame.cells[2].modifier = ratatui::style::Modifier::REVERSED.bits();
                frame
            },
            'a',
        ),
    ];
    for (name, frame, ch) in cases {
        let mut engine = PredictionEngine::new(PredictiveEchoConfig::Always);
        engine.predict(&view(&frame), ch, start);
        assert!(engine.pending.is_empty(), "{name} must not be predicted");
    }

    // A run stops where the background changes, so predictions never paint over a box edge.
    let mut boxed = frame(["$", "", ""], (2, 0));
    boxed.cells[3].bg = 0x0200_00ff;
    let mut engine = PredictionEngine::new(PredictiveEchoConfig::Always);
    engine.predict(&view(&boxed), 'a', start);
    engine.predict(&view(&boxed), 'b', start);
    assert!(engine.pending.is_empty(), "the second key resets the run");
}

#[test]
fn off_mode_records_nothing() {
    let mut engine = PredictionEngine::new(PredictiveEchoConfig::Off);
    let prompt = frame(["$", "", ""], (2, 0));
    engine.predict(&view(&prompt), 'a', Instant::now());
    assert!(engine.is_idle());
    assert_eq!(engine.deadline(), None);
}
