//! Mosh-style predictive local echo for one remote pane.
//!
//! The engine is pure client presentation state: it never touches the authoritative pane
//! surface. It remembers which printable characters were sent to the focused pane, checks each
//! authoritative surface against them, and draws the still-unechoed ones over the composed
//! frame. Predictions start in a tentative epoch and stay hidden until the pane echoes one of
//! them, so prompts that do not echo (passwords) never show predicted text.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::config::PredictiveEchoConfig;
use crate::protocol::{CellData, CursorState, FrameData, SurfaceRect};

/// `adaptive` draws predictions only when the measured echo round trip is slower than this.
const ADAPTIVE_DISPLAY_SRTT: Duration = Duration::from_millis(30);
/// Predictions are underlined from the start on links slower than this.
const UNDERLINE_SRTT: Duration = Duration::from_millis(80);
const MIN_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_TIMEOUT: Duration = Duration::from_millis(1500);
const TIMEOUT_SLACK: Duration = Duration::from_millis(50);

/// Modifier bits that make a space visible, so a cell carrying them is not blank.
const VISIBLE_BLANK_MODIFIERS: u16 = ratatui::style::Modifier::UNDERLINED.bits()
    | ratatui::style::Modifier::REVERSED.bits()
    | ratatui::style::Modifier::CROSSED_OUT.bits()
    | ratatui::style::Modifier::SLOW_BLINK.bits()
    | ratatui::style::Modifier::RAPID_BLINK.bits();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Epoch {
    /// Predictions are tracked but not drawn until the pane echoes one of them.
    Tentative,
    /// The pane has echoed a prediction since the last unpredictable input.
    Confirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingGlyph {
    col: u16,
    ch: char,
    sent_at: Instant,
}

/// Authoritative state of the pane predictions apply to, in pane-surface coordinates.
pub(crate) struct PredictionView<'a> {
    /// Identity of the pane, endpoint, connection generation and geometry. Any change
    /// invalidates every outstanding prediction.
    pub(crate) context: u64,
    pub(crate) frame: &'a FrameData,
    pub(crate) inner: SurfaceRect,
}

impl PredictionView<'_> {
    fn cell(&self, col: u16, row: u16) -> Option<&CellData> {
        if col >= self.frame.width || row >= self.frame.height {
            return None;
        }
        self.frame
            .cells
            .get(usize::from(row) * usize::from(self.frame.width) + usize::from(col))
    }

    fn cursor(&self) -> Option<&CursorState> {
        self.frame.cursor.as_ref()
    }

    fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.inner.x
            && row >= self.inner.y
            && col < self.inner.x.saturating_add(self.inner.width)
            && row < self.inner.y.saturating_add(self.inner.height)
    }
}

pub(crate) struct PredictionEngine {
    mode: PredictiveEchoConfig,
    context: u64,
    row: u16,
    inner_x: u16,
    /// Symbol hashes of the predicted row across the pane's inner width, captured with the
    /// first pending prediction. Columns outside the predicted run must keep these symbols.
    baseline: Vec<u64>,
    pending: VecDeque<PendingGlyph>,
    epoch: Epoch,
    srtt: Option<Duration>,
    /// Whether the last composed frame carried predicted glyphs, and when it was drawn.
    drawn_at: Option<Instant>,
    repaint: bool,
}

impl Default for PredictionEngine {
    fn default() -> Self {
        Self::new(PredictiveEchoConfig::Off)
    }
}

impl PredictionEngine {
    pub(crate) fn new(mode: PredictiveEchoConfig) -> Self {
        Self {
            mode,
            context: 0,
            row: 0,
            inner_x: 0,
            baseline: Vec::new(),
            pending: VecDeque::new(),
            epoch: Epoch::Tentative,
            srtt: None,
            drawn_at: None,
            repaint: false,
        }
    }

    pub(crate) fn set_mode(&mut self, mode: PredictiveEchoConfig) {
        if self.mode != mode {
            self.mode = mode;
            self.reset();
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.mode != PredictiveEchoConfig::Off
    }

    /// Nothing is pending and nothing predicted is on screen.
    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.drawn_at.is_none()
    }

    /// The last composed frame carried predicted glyphs, so a retained patch cannot be
    /// blitted over it without a full compose erasing them.
    pub(crate) fn drawn(&self) -> bool {
        self.drawn_at.is_some()
    }

    /// Predictions would be drawn by the next compose.
    pub(crate) fn visible(&self) -> bool {
        self.epoch == Epoch::Confirmed
            && !self.pending.is_empty()
            && match self.mode {
                PredictiveEchoConfig::Off => false,
                PredictiveEchoConfig::Always => true,
                PredictiveEchoConfig::Adaptive => {
                    self.srtt.is_some_and(|srtt| srtt > ADAPTIVE_DISPLAY_SRTT)
                }
            }
    }

    pub(crate) fn repaint_pending(&self) -> bool {
        self.repaint
    }

    pub(crate) fn take_repaint(&mut self) -> bool {
        std::mem::take(&mut self.repaint)
    }

    /// Input the pane receives but that cannot be predicted: drop every prediction and hide
    /// the next ones until the pane echoes again.
    pub(crate) fn reset(&mut self) {
        self.pending.clear();
        self.epoch = Epoch::Tentative;
        if self.drawn_at.is_some() {
            self.repaint = true;
        }
    }

    /// Records a printable character sent to the pane. Anything that cannot be predicted
    /// resets instead, because the pane still receives it.
    pub(crate) fn predict(&mut self, view: &PredictionView<'_>, ch: char, now: Instant) {
        if !self.enabled() {
            return;
        }
        if !self.pending.is_empty() && view.context != self.context {
            self.reset();
        }
        let Some(target) = self.next_target(view, ch) else {
            self.reset();
            return;
        };
        if self.pending.is_empty() {
            self.capture_baseline(view, target.1);
        }
        self.pending.push_back(PendingGlyph {
            col: target.0,
            ch,
            sent_at: now,
        });
        if self.visible() {
            self.repaint = true;
        }
    }

    fn next_target(&self, view: &PredictionView<'_>, ch: char) -> Option<(u16, u16)> {
        if !(' '..='~').contains(&ch) {
            return None;
        }
        let cursor = view.cursor().filter(|cursor| cursor.visible)?;
        if !view.contains(cursor.x, cursor.y) {
            return None;
        }
        let (col, row) = match self.pending.back() {
            Some(last) => (last.col.checked_add(1)?, self.row),
            None => (cursor.x, cursor.y),
        };
        // The authoritative cursor must still be on the predicted row, at or before the
        // predicted column; otherwise the pane moved it and the run no longer applies.
        if row != cursor.y || cursor.x > col {
            return None;
        }
        let last_col = view
            .inner
            .x
            .saturating_add(view.inner.width)
            .checked_sub(1)?;
        if col >= last_col {
            return None;
        }
        let run_bg = view.cell(cursor.x, cursor.y)?.bg;
        blank_cell(view.cell(col, row)?, run_bg).then_some((col, row))
    }

    fn capture_baseline(&mut self, view: &PredictionView<'_>, row: u16) {
        self.context = view.context;
        self.row = row;
        self.inner_x = view.inner.x;
        self.baseline.clear();
        self.baseline.extend((0..view.inner.width).map(|offset| {
            view.cell(view.inner.x.saturating_add(offset), row)
                .map_or(0, |cell| symbol_hash(&cell.symbol))
        }));
    }

    /// Checks a new authoritative surface against the pending predictions. `view` is None when
    /// the pane is no longer eligible (focus, mode, overlay, scroll, connection...).
    pub(crate) fn reconcile(&mut self, view: Option<&PredictionView<'_>>, now: Instant) {
        if self.pending.is_empty() {
            return;
        }
        if !self.confirm_and_check(view, now) {
            self.reset();
        }
        // Every surface update that reaches here is presented through a full compose while
        // predictions are drawn, so it needs no separate repaint.
        self.repaint = false;
    }

    fn confirm_and_check(&mut self, view: Option<&PredictionView<'_>>, now: Instant) -> bool {
        let Some(view) = view.filter(|view| view.context == self.context) else {
            return false;
        };
        let Some(cursor) = view.cursor() else {
            return false;
        };
        if cursor.y != self.row {
            return false;
        }
        while let Some(first) = self.pending.front().copied() {
            let Some(cell) = view.cell(first.col, self.row) else {
                return false;
            };
            if !symbol_is(cell, first.ch) || cursor.x <= first.col {
                break;
            }
            self.sample_rtt(now.saturating_duration_since(first.sent_at));
            self.epoch = Epoch::Confirmed;
            if let Some(slot) = self
                .baseline
                .get_mut(usize::from(first.col.saturating_sub(self.inner_x)))
            {
                *slot = symbol_hash(&cell.symbol);
            }
            self.pending.pop_front();
        }
        let (Some(first), Some(last)) = (self.pending.front(), self.pending.back()) else {
            return true;
        };
        let (first_col, last_col) = (first.col, last.col);
        // Unconfirmed cells may still be blank or already show the echo ahead of the cursor;
        // anything else means the pane did not do what was predicted.
        let pending_ok = self.pending.iter().all(|pending| {
            view.cell(pending.col, self.row)
                .is_some_and(|cell| cell.symbol == " " || symbol_is(cell, pending.ch))
        });
        if !pending_ok || cursor.x > last_col.saturating_add(1) {
            return false;
        }
        // Appending never changes the rest of the row. A redraw, an insertion that shifted
        // text right of the cursor, or a scroll does.
        self.baseline.iter().enumerate().all(|(offset, hash)| {
            let col = self.inner_x.saturating_add(offset as u16);
            (first_col..=last_col).contains(&col)
                || view
                    .cell(col, self.row)
                    .is_some_and(|cell| symbol_hash(&cell.symbol) == *hash)
        })
    }

    fn sample_rtt(&mut self, sample: Duration) {
        self.srtt = Some(match self.srtt {
            None => sample,
            Some(srtt) => (srtt * 7 + sample) / 8,
        });
    }

    fn timeout(&self) -> Duration {
        match self.srtt {
            None => MAX_TIMEOUT,
            Some(srtt) => (srtt * 2 + TIMEOUT_SLACK).clamp(MIN_TIMEOUT, MAX_TIMEOUT),
        }
    }

    fn underline_at(&self, glyph: &PendingGlyph) -> Option<Instant> {
        self.srtt.map(|srtt| glyph.sent_at + srtt)
    }

    /// Expires predictions the pane never echoed and returns whether the screen must be
    /// recomposed, even if the endpoint stays silent.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        if let Some(oldest) = self.pending.front() {
            if now >= oldest.sent_at + self.timeout() {
                self.reset();
            } else if let Some(drawn_at) = self.drawn_at.filter(|_| self.visible()) {
                // A drawn glyph that has outlived one round trip is redrawn underlined.
                self.repaint |= self.pending.iter().any(|glyph| {
                    self.underline_at(glyph)
                        .is_some_and(|at| at > drawn_at && at <= now)
                });
            }
        }
        self.take_repaint()
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        let oldest = self.pending.front()?;
        let expiry = oldest.sent_at + self.timeout();
        let underline = self
            .drawn_at
            .filter(|_| self.visible())
            .and_then(|drawn_at| {
                self.pending
                    .iter()
                    .filter_map(|glyph| self.underline_at(glyph))
                    .filter(|at| *at > drawn_at)
                    .min()
            });
        Some(underline.map_or(expiry, |underline| underline.min(expiry)))
    }

    /// Draws visible predictions over a composed frame whose pane surface starts at `origin`.
    /// The caller passes the result to [`Self::commit_draw`] once composition owns the frame.
    pub(crate) fn draw(
        &self,
        view: Option<&PredictionView<'_>>,
        frame: &mut FrameData,
        origin: (u16, u16),
        now: Instant,
    ) -> PredictionDraw {
        let Some(first) = self.pending.front() else {
            return PredictionDraw::Nothing;
        };
        let Some(view) = view.filter(|view| view.context == self.context) else {
            return PredictionDraw::Invalid;
        };
        if !self.visible() {
            return PredictionDraw::Nothing;
        }
        // Typed text usually continues the style of the character before it.
        let fg = first
            .col
            .checked_sub(1)
            .and_then(|col| view.cell(col, self.row))
            .filter(|cell| cell.symbol != " ")
            .or_else(|| view.cell(first.col, self.row))
            .map_or(0, |cell| cell.fg);
        let underline_all = self.srtt.is_some_and(|srtt| srtt > UNDERLINE_SRTT);
        let y = origin.1.saturating_add(self.row);
        let mut cursor_x = None;
        for glyph in &self.pending {
            let x = origin.0.saturating_add(glyph.col);
            if x >= frame.width || y >= frame.height {
                break;
            }
            let Some(source) = view.cell(glyph.col, self.row) else {
                break;
            };
            let underline = underline_all || self.underline_at(glyph).is_some_and(|at| at <= now);
            let index = usize::from(y) * usize::from(frame.width) + usize::from(x);
            let Some(cell) = frame.cells.get_mut(index) else {
                break;
            };
            cell.symbol.clear();
            cell.symbol.push(glyph.ch);
            cell.fg = fg;
            cell.bg = source.bg;
            cell.modifier = if underline {
                ratatui::style::Modifier::UNDERLINED.bits()
            } else {
                0
            };
            cell.skip = false;
            cell.hyperlink = None;
            cursor_x = Some(x.saturating_add(1));
        }
        let Some(x) = cursor_x else {
            return PredictionDraw::Nothing;
        };
        let shape = view.cursor().map_or(0, |cursor| cursor.shape);
        frame.cursor = Some(CursorState {
            x,
            y,
            visible: true,
            shape,
        });
        PredictionDraw::Drawn(now)
    }

    /// Records what the composed frame carries, so the next retained patch takes the full
    /// compose path while predicted glyphs are on screen.
    pub(crate) fn commit_draw(&mut self, draw: PredictionDraw) {
        self.repaint = false;
        self.drawn_at = match draw {
            PredictionDraw::Drawn(at) => Some(at),
            PredictionDraw::Nothing | PredictionDraw::Invalid => None,
        };
        if draw == PredictionDraw::Invalid {
            self.reset();
        }
    }
}

/// What one compose drew; see [`PredictionEngine::draw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PredictionDraw {
    Nothing,
    /// The pane is no longer the one predicted for; every prediction is dropped.
    Invalid,
    Drawn(Instant),
}

/// A cell a typed character can be predicted into: a plain space with the run's background,
/// not a wide-character continuation (empty symbol), link, or visibly styled blank.
fn blank_cell(cell: &CellData, run_bg: u32) -> bool {
    cell.symbol == " "
        && !cell.skip
        && cell.hyperlink.is_none()
        && cell.bg == run_bg
        && cell.modifier & VISIBLE_BLANK_MODIFIERS == 0
        && crate::protocol::underline_style_from_modifier(cell.modifier) == 0
}

fn symbol_is(cell: &CellData, ch: char) -> bool {
    let mut chars = cell.symbol.chars();
    chars.next() == Some(ch) && chars.next().is_none()
}

/// FNV-1a over the symbol bytes; only compared against the same row moments later.
fn symbol_hash(symbol: &str) -> u64 {
    symbol.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
#[path = "prediction_tests.rs"]
mod tests;
