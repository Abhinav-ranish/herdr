//! Connects the pure prediction engine to the client shell: which input may be predicted,
//! which pane it applies to, and when the composed frame carries predicted glyphs.

use std::hash::{Hash, Hasher};

use super::prediction::{PredictionDraw, PredictionEngine, PredictionView};
use super::*;

enum PredictionInput {
    Char(char),
    /// Key releases neither type nor move anything.
    Ignore,
    Unpredictable,
}

fn classify_input(
    event: &ClientPaneInputEvent,
    excluded_key: Option<crate::config::KeyCombo>,
) -> PredictionInput {
    match event {
        ClientPaneInputEvent::Key {
            kind: crate::protocol::ClientKeyKind::Release,
            ..
        } => PredictionInput::Ignore,
        ClientPaneInputEvent::Key {
            kind: crate::protocol::ClientKeyKind::Press,
            modifiers,
            repeat_count,
            generated_text: Some(text),
            ..
        } if *repeat_count <= 1
            && crossterm::event::KeyModifiers::from_bits_truncate(*modifiers)
                .difference(crossterm::event::KeyModifiers::SHIFT)
                .is_empty()
            && !excluded_key.is_some_and(|combo| {
                matches!(
                    event.to_raw_input_event(),
                    crate::raw_input::RawInputEvent::Key(key)
                        if crate::config::terminal_key_matches_combo(&key, combo)
                )
            }) =>
        {
            single_char(text)
        }
        ClientPaneInputEvent::TextCommit(text) => single_char(text),
        _ => PredictionInput::Unpredictable,
    }
}

fn single_char(text: &str) -> PredictionInput {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => PredictionInput::Char(ch),
        _ => PredictionInput::Unpredictable,
    }
}

impl ClientShellState {
    /// The focused pane's authoritative surface while typed text may be predicted for it.
    fn prediction_view(&self) -> Option<PredictionView<'_>> {
        if (!self.config.remote_session && self.active_endpoint_id.is_local())
            || self.mode != ClientShellMode::Terminal
            || self.overlay.is_some()
            || self.popup_pending
            || self.popup_terminal_id.is_some()
            || self.copy_mode.is_some()
            || self.pending_pane_surface.is_some()
            || self.pane_surface_generation != self.active_snapshot_generation
            || !self.endpoint_is_online(&self.active_endpoint_id)
        {
            return None;
        }
        let snapshot = self.snapshot.as_deref()?;
        let surface = self.pane_surface.as_ref()?;
        if snapshot.revision != surface.projection_revision || surface.popup.is_some() {
            return None;
        }
        let pane_id = snapshot.focused_pane_id.as_deref()?;
        let pane = surface
            .panes
            .iter()
            .find(|pane| pane.focused && pane.pane_id == pane_id)?;
        if pane
            .scroll
            .is_some_and(|scroll| scroll.offset_from_bottom != 0)
            || self.pane_scroll_targets.contains_key(pane_id)
        {
            return None;
        }
        let mut context = std::collections::hash_map::DefaultHasher::new();
        self.active_endpoint_id.hash(&mut context);
        self.active_snapshot_generation.hash(&mut context);
        surface.boot_id.hash(&mut context);
        pane_id.hash(&mut context);
        pane.alternate_screen_active.hash(&mut context);
        let inner = pane.inner_rect;
        (inner.x, inner.y, inner.width, inner.height).hash(&mut context);
        self.last_composed_size.hash(&mut context);
        Some(PredictionView {
            context: context.finish(),
            frame: &surface.frame,
            inner,
        })
    }

    fn with_prediction<R>(
        &mut self,
        f: impl FnOnce(&mut PredictionEngine, Option<PredictionView<'_>>) -> R,
    ) -> R {
        let mut engine = std::mem::take(&mut self.prediction);
        let result = f(&mut engine, self.prediction_view());
        self.prediction = engine;
        result
    }

    /// Records pane or popup input that was written to the endpoint.
    pub(crate) fn observe_sent_input(&mut self, request: &ClientMessage, now: std::time::Instant) {
        if !self.prediction.enabled() {
            return;
        }
        let (pane_id, events) = match request {
            ClientMessage::ClientShellPaneInput { pane_id, events } => (pane_id, events),
            ClientMessage::ClientShellPopupInput { .. } => {
                self.prediction.reset();
                return;
            }
            _ => return,
        };
        let excluded_key = self.config.prediction_excluded_key;
        let focused = self
            .snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.focused_pane_id.as_deref())
            == Some(pane_id.as_str());
        self.with_prediction(|engine, view| {
            for event in events {
                match (classify_input(event, excluded_key), view.as_ref()) {
                    (PredictionInput::Ignore, _) => {}
                    (PredictionInput::Char(ch), Some(view)) if focused => {
                        engine.predict(view, ch, now);
                    }
                    _ => engine.reset(),
                }
            }
        });
    }

    /// Input that was meant for a pane but was not sent cannot be echoed.
    pub(crate) fn discard_predictions(&mut self) {
        self.prediction.reset();
    }

    /// Whether predicted glyphs appeared or disappeared without a surface update. The next
    /// compose draws the current predictions and clears this.
    pub(crate) fn prediction_repaint_pending(&self) -> bool {
        self.prediction.repaint_pending()
    }

    pub(super) fn reconcile_predictions(&mut self, now: std::time::Instant) {
        if self.prediction.is_idle() {
            return;
        }
        self.with_prediction(|engine, view| engine.reconcile(view.as_ref(), now));
    }

    pub(crate) fn tick_predictions(&mut self, now: std::time::Instant) -> bool {
        !self.prediction.is_idle() && self.prediction.tick(now)
    }

    /// A retained patch cannot be blitted while the presented frame carries predictions, or
    /// when it made tentative predictions visible.
    pub(super) fn predictions_need_compose(&self) -> bool {
        self.prediction.drawn() || self.prediction.visible()
    }

    pub(super) fn draw_predictions(&self, frame: &mut FrameData, area: Rect) -> PredictionDraw {
        if self.prediction.is_idle() {
            return PredictionDraw::Nothing;
        }
        self.prediction.draw(
            self.prediction_view().as_ref(),
            frame,
            (area.x, area.y),
            std::time::Instant::now(),
        )
    }
}
