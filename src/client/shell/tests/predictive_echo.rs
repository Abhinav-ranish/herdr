use super::*;
use crate::config::PredictiveEchoConfig;

const COLS: u16 = 100;
const ROWS: u16 = 30;

fn prompt_surface() -> PaneSurfaceFrame {
    let mut surface = surface();
    let buffer = Buffer::with_lines([format!("{:<20}", "$"), " ".repeat(20)]);
    surface.frame = FrameData::from_ratatui_buffer_with_hyperlinks(
        &buffer,
        Some(crate::protocol::CursorState {
            x: 2,
            y: 0,
            visible: true,
            shape: 2,
        }),
        &[],
    );
    let rect = SurfaceRect {
        x: 0,
        y: 0,
        width: 20,
        height: 2,
    };
    surface.panes[0].rect = rect;
    surface.panes[0].inner_rect = rect;
    surface
}

fn predicting_state(mode: PredictiveEchoConfig, remote_session: bool) -> ClientShellState {
    let mut config = ClientShellConfig::from_config(&Config::default());
    config.predictive_echo = mode;
    let mut state = ClientShellState::new(config.with_remote_session(remote_session));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(prompt_surface());
    state.compose(COLS, ROWS).expect("initial frame");
    state
}

fn text(ch: char) -> ClientMessage {
    ClientMessage::ClientShellPaneInput {
        pane_id: "pane_1".into(),
        events: vec![ClientPaneInputEvent::TextCommit(ch.to_string())],
    }
}

fn echo_patch(
    state: &ClientShellState,
    col: u16,
    symbol: &str,
) -> crate::protocol::PaneSurfacePatch {
    let current = state.pane_surface.as_ref().expect("surface");
    let mut pane = current.panes[0].clone();
    pane.content_revision += 1;
    crate::protocol::PaneSurfacePatch {
        boot_id: "boot-1".into(),
        projection_revision: 1,
        base_surface_revision: current.surface_revision,
        surface_revision: current.surface_revision + 1,
        rows: vec![crate::protocol::PaneSurfacePatchRow {
            x: col,
            y: 0,
            cells: vec![crate::protocol::CellData {
                symbol: symbol.into(),
                fg: 0,
                bg: 0,
                modifier: 0,
                skip: false,
                hyperlink: None,
            }],
        }],
        panes: vec![pane],
        cursor: Some(crate::protocol::CursorState {
            x: col + 1,
            y: 0,
            visible: true,
            shape: 2,
        }),
    }
}

fn pane_cell(frame: &FrameData, state: &ClientShellState, col: u16) -> crate::protocol::CellData {
    let area = state.layout(COLS, ROWS).pane_surface;
    frame.cells[usize::from(area.y) * usize::from(frame.width) + usize::from(area.x + col)].clone()
}

#[test]
fn confirmed_keystroke_is_drawn_in_the_frame_and_a_mismatching_patch_erases_it() {
    let mut state = predicting_state(PredictiveEchoConfig::Always, true);
    let area = state.layout(COLS, ROWS).pane_surface;

    // The first key is tracked but hidden until the pane echoes it.
    state.observe_sent_input(&text('a'), std::time::Instant::now());
    assert!(!state.prediction_repaint_pending());
    let echo = echo_patch(&state, 2, "a");
    assert!(
        matches!(
            state.apply_pane_surface_patch(echo),
            ClientPaneSurfacePatchOutcome::Applied(Some(_))
        ),
        "nothing predicted is on screen, so the echo keeps the fast path"
    );

    // The epoch is confirmed: the next key is drawn before any echo arrives. Drive it
    // through the real input path.
    let outcome = state.handle_input_bytes(b"b");
    for request in &outcome.requests {
        state.observe_sent_input(request, std::time::Instant::now());
    }
    assert!(
        state.prediction_repaint_pending(),
        "a visible prediction repaints"
    );
    let frame = state.compose(COLS, ROWS).expect("predicted frame").frame;
    assert_eq!(pane_cell(&frame, &state, 2).symbol, "a");
    assert_eq!(pane_cell(&frame, &state, 3).symbol, "b");
    assert_eq!(
        frame.cursor.as_ref().map(|cursor| (cursor.x, cursor.y)),
        Some((area.x + 4, area.y)),
        "the cursor follows the predicted text"
    );
    assert_eq!(
        state.pane_surface.as_ref().unwrap().frame.cells[3].symbol,
        " ",
        "predictions never enter the authoritative surface"
    );

    // The pane printed something else: the patch cannot be blitted over the predicted
    // glyph, and the recomposed frame shows only the authoritative cell.
    let mismatch = echo_patch(&state, 3, "x");
    assert!(matches!(
        state.apply_pane_surface_patch(mismatch),
        ClientPaneSurfacePatchOutcome::Applied(None)
    ));
    let frame = state
        .compose(COLS, ROWS)
        .expect("authoritative frame")
        .frame;
    assert_eq!(pane_cell(&frame, &state, 3).symbol, "x");
    assert_eq!(
        frame.cursor.as_ref().map(|cursor| (cursor.x, cursor.y)),
        Some((area.x + 4, area.y))
    );
    assert!(state.prediction.is_idle());

    // With nothing drawn, retained patches take the fast path again.
    let next = echo_patch(&state, 4, "y");
    assert!(matches!(
        state.apply_pane_surface_patch(next),
        ClientPaneSurfacePatchOutcome::Applied(Some(_))
    ));
}

#[test]
fn predictions_apply_only_to_plain_text_for_the_focused_remote_terminal() {
    fn predicted(state: &mut ClientShellState, request: &ClientMessage) -> bool {
        state.observe_sent_input(request, std::time::Instant::now());
        !state.prediction.is_idle()
    }
    let key = |modifiers: crossterm::event::KeyModifiers| ClientMessage::ClientShellPaneInput {
        pane_id: "pane_1".into(),
        events: vec![ClientPaneInputEvent::from_terminal_key(
            crate::input::TerminalKey::new(KeyCode::Char('a'), modifiers)
                .with_generated_text(Some("a".into())),
        )
        .unwrap()],
    };

    let mut state = predicting_state(PredictiveEchoConfig::Always, true);
    assert!(predicted(&mut state, &key(KeyModifiers::NONE)));
    assert!(predicted(&mut state, &key(KeyModifiers::SHIFT)));
    assert!(
        !predicted(&mut state, &key(KeyModifiers::CONTROL)),
        "ctrl resets"
    );

    for request in [
        key(KeyModifiers::ALT),
        ClientMessage::ClientShellPaneInput {
            pane_id: "pane_1".into(),
            events: vec![ClientPaneInputEvent::Paste("a".into())],
        },
        ClientMessage::ClientShellPaneInput {
            pane_id: "pane_1".into(),
            events: vec![ClientPaneInputEvent::TextCommit("ab".into())],
        },
        ClientMessage::ClientShellPaneInput {
            pane_id: "pane_2".into(),
            events: vec![ClientPaneInputEvent::TextCommit("a".into())],
        },
    ] {
        let mut state = predicting_state(PredictiveEchoConfig::Always, true);
        assert!(!predicted(&mut state, &request), "{request:?}");
    }

    let mut local = predicting_state(PredictiveEchoConfig::Always, false);
    assert!(
        !predicted(&mut local, &text('a')),
        "a Local endpoint is not remote"
    );

    let mut off = predicting_state(PredictiveEchoConfig::Off, true);
    assert!(!predicted(&mut off, &text('a')));

    let mut prefix = predicting_state(PredictiveEchoConfig::Always, true);
    prefix.mode = ClientShellMode::Prefix;
    assert!(!predicted(&mut prefix, &text('a')));

    let mut overlay = predicting_state(PredictiveEchoConfig::Always, true);
    overlay.overlay = Some(ClientShellOverlay::Onboarding);
    assert!(!predicted(&mut overlay, &text('a')));

    let mut scrolled = predicting_state(PredictiveEchoConfig::Always, true);
    let mut surface = prompt_surface();
    surface.surface_revision = 2;
    surface.panes[0].scroll = Some(crate::protocol::PaneSurfaceScrollMetrics {
        offset_from_bottom: 3,
        max_offset_from_bottom: 10,
        viewport_rows: 2,
    });
    scrolled.set_pane_surface(surface);
    assert!(!predicted(&mut scrolled, &text('a')));
}

#[test]
fn leaving_terminal_mode_drops_drawn_predictions_at_the_next_compose() {
    let mut state = predicting_state(PredictiveEchoConfig::Always, true);
    state.observe_sent_input(&text('a'), std::time::Instant::now());
    let echo = echo_patch(&state, 2, "a");
    state.apply_pane_surface_patch(echo);
    state.observe_sent_input(&text('b'), std::time::Instant::now());
    let frame = state.compose(COLS, ROWS).expect("predicted frame").frame;
    assert_eq!(pane_cell(&frame, &state, 3).symbol, "b");

    state.mode = ClientShellMode::Navigate;
    let frame = state.compose(COLS, ROWS).expect("navigate frame").frame;
    assert_ne!(pane_cell(&frame, &state, 3).symbol, "b");
    assert!(state.prediction.is_idle());
}
