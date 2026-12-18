//! A local line-length overview, not miniature text. Every retained density
//! value is a small quantized number; jobs have no path or persistence API.
use crate::layout::{Layout, Rect};
use forma_text::LineLengths;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
        Arc,
    },
    time::{Duration, Instant},
};

pub(crate) const MAX_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_ROWS: u64 = 65_536;
const BINS: usize = 128;
const ROWS_PER_BIN: usize = 4;
pub(crate) const LEVELS: u8 = 16;
const CLIP_BYTES: u64 = 96;
const NO_ROW: u32 = u32::MAX;
const DEBOUNCE: Duration = Duration::from_millis(55);

pub(crate) fn eligible(bytes: u64, rows: u64) -> bool {
    bytes <= MAX_BYTES && (1..=MAX_ROWS).contains(&rows)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Key {
    pub(crate) tab: u64,
    pub(crate) generation: u64,
    pub(crate) fold_projection: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ticket {
    key: Key,
    sequence: u64,
}

/// Drafting a plan is bounded independently of source length: at most 512
/// inexpensive display-to-source mappings. No rope offsets are looked up here.
pub(crate) struct Plan {
    display_rows: u64,
    buckets: Vec<[u32; ROWS_PER_BIN]>,
}

fn bucket_edges(rows: u64, index: usize, buckets: usize) -> (u64, u64) {
    let buckets = buckets as u64;
    (
        index as u64 * rows / buckets,
        (index as u64 + 1) * rows / buckets,
    )
}

impl Plan {
    pub(crate) fn new(
        display_rows: u64,
        mut source_row: impl FnMut(u64) -> Option<u64>,
    ) -> Option<Self> {
        if !(1..=MAX_ROWS).contains(&display_rows) {
            return None;
        }
        let count = (display_rows as usize).min(BINS);
        let mut buckets = Vec::with_capacity(count);
        for i in 0..count {
            let (start, end) = bucket_edges(display_rows, i, count);
            let count = (end - start).min(ROWS_PER_BIN as u64) as usize;
            let mut rows = [NO_ROW; ROWS_PER_BIN];
            // Pick one midpoint from each equal stratum; small bins are exact.
            for (j, out) in rows.iter_mut().take(count).enumerate() {
                let (a, b) = bucket_edges(end - start, j, count);
                let row = source_row(start + a + (b - a) / 2)?;
                *out = u32::try_from(row)
                    .ok()
                    .filter(|&r| u64::from(r) < MAX_ROWS)?;
            }
            buckets.push(rows);
        }
        Some(Self {
            display_rows,
            buckets,
        })
    }

    fn sample(self, lengths: LineLengths, cancel: &AtomicBool) -> Option<Density> {
        if !eligible(lengths.len_bytes(), lengths.line_count()) {
            return None;
        }
        let mut levels = Vec::with_capacity(self.buckets.len());
        for rows in self.buckets {
            let mut sum = 0;
            let mut n = 0;
            for row in rows.into_iter().take_while(|r| *r != NO_ROW) {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                sum += lengths.row_bytes(u64::from(row))?.min(CLIP_BYTES);
                n += 1;
            }
            let level = (sum * u64::from(LEVELS)).div_ceil(n * CLIP_BYTES);
            levels.push(level as u8);
        }
        (!cancel.load(Ordering::Relaxed)).then_some(Density {
            display_rows: self.display_rows,
            levels,
        })
    }
}

pub(crate) struct Density {
    display_rows: u64,
    levels: Vec<u8>,
}

impl Density {
    pub(crate) fn bands(&self, current_rows: u64) -> impl Iterator<Item = (u64, u64, u8)> + '_ {
        self.levels
            .iter()
            .copied()
            .take(if self.display_rows == current_rows {
                self.levels.len()
            } else {
                0
            })
            .enumerate()
            .map(|(i, level)| {
                let (a, b) = bucket_edges(self.display_rows, i, self.levels.len());
                (a, b, level)
            })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Paint<'a> {
    Pending,
    Density(&'a Density),
    Unavailable,
}

struct Work {
    ticket: Ticket,
    lengths: LineLengths,
    plan: Plan,
    cancelled: Arc<AtomicBool>,
}

pub(crate) struct Reply {
    ticket: Ticket,
    density: Option<Density>,
}

enum Outcome {
    Pending,
    Density(Density),
    Unavailable,
}

/// A single lazily started worker. Only the running rope snapshot and one
/// newest demand (a ticket and deadline, no graph or document) can be retained.
/// Jobs are independent of file I/O, and neither redraw nor input waits.
pub(crate) struct Hub {
    complete: Arc<dyn Fn(Reply) + Send + Sync>,
    tx: Option<SyncSender<Work>>,
    sequence: u64,
    wanted: Option<Ticket>,
    due: Option<Instant>,
    running: Option<(Ticket, Arc<AtomicBool>)>,
    result: Outcome,
}

impl Hub {
    pub(crate) fn new(complete: impl Fn(Reply) + Send + Sync + 'static) -> Self {
        Self {
            complete: Arc::new(complete),
            tx: None,
            sequence: 0,
            wanted: None,
            due: None,
            running: None,
            result: Outcome::Pending,
        }
    }

    pub(crate) fn observe(&mut self, now: Instant, key: Option<Key>) {
        if key == self.wanted.map(|ticket| ticket.key) {
            return;
        }
        if let Some((_, cancel)) = &self.running {
            cancel.store(true, Ordering::Relaxed);
        }
        self.sequence = self.sequence.wrapping_add(1);
        self.wanted = key.map(|key| Ticket {
            key,
            sequence: self.sequence,
        });
        self.due = key.map(|_| now + DEBOUNCE);
        self.result = Outcome::Pending;
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.running.is_none().then_some(self.due).flatten()
    }

    fn sender(&mut self) -> Option<&SyncSender<Work>> {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::sync_channel::<Work>(1);
            let complete = self.complete.clone();
            std::thread::Builder::new()
                .name("forma-minimap".into())
                .spawn(move || {
                    for Work {
                        ticket,
                        lengths,
                        plan,
                        cancelled,
                    } in rx
                    {
                        let density = plan.sample(lengths, &cancelled);
                        complete(Reply { ticket, density });
                    }
                })
                .ok()?;
            self.tx = Some(tx);
        }
        self.tx.as_ref()
    }

    /// Returns true only for immediate failure, which requires a redraw.
    /// `input` is not called while off, debouncing, or if work is outstanding.
    pub(crate) fn launch_due(
        &mut self,
        now: Instant,
        input: impl FnOnce() -> Option<(LineLengths, Plan)>,
    ) -> bool {
        let (Some(ticket), Some(due)) = (self.wanted, self.deadline()) else {
            return false;
        };
        if now < due {
            return false;
        }
        self.due = None;
        if let Some((lengths, plan)) = input() {
            let cancelled = Arc::new(AtomicBool::new(false));
            let work = Work {
                ticket,
                lengths,
                plan,
                cancelled: cancelled.clone(),
            };
            if self.sender().is_some_and(|tx| tx.try_send(work).is_ok()) {
                self.running = Some((ticket, cancelled));
                return false;
            }
            self.tx = None;
        }
        self.result = Outcome::Unavailable;
        true
    }

    pub(crate) fn accept(&mut self, live: Option<Key>, reply: Reply) -> bool {
        if self.running.as_ref().map(|(t, _)| *t) != Some(reply.ticket) {
            return false;
        }
        self.running = None;
        if self.wanted != Some(reply.ticket) || live != Some(reply.ticket.key) {
            return false;
        }
        self.result = reply.density.map_or(Outcome::Unavailable, Outcome::Density);
        true
    }

    pub(crate) fn paint(&self, live: Option<Key>) -> Paint<'_> {
        if live.is_none() || self.wanted.map(|t| t.key) != live {
            return Paint::Pending;
        }
        match &self.result {
            Outcome::Pending => Paint::Pending,
            Outcome::Unavailable => Paint::Unavailable,
            Outcome::Density(summary) => Paint::Density(summary),
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        if let Some((_, cancel)) = &self.running {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Viewport {
    pub(crate) track: Rect,
    pub(crate) thumb: Rect,
    pub(crate) total: u64,
    pub(crate) visible: u64,
    pub(crate) max_top: u64,
}

impl Viewport {
    pub(crate) fn new(l: Layout, zoom: f32, total: u64, first_row: u64) -> Self {
        let panel = l.minimap;
        let track = Rect::new(panel.x + 8., panel.y + 38., panel.w - 16., panel.h - 46.);
        let visible = l.fully_visible_rows(zoom).min(total);
        let max_top = total.saturating_sub(visible);
        let thumb_h = (track.h * visible as f32 / total.max(1) as f32).clamp(0., track.h);
        let thumb_h = thumb_h.max(8.0_f32.min(track.h));
        let y =
            track.y + (track.h - thumb_h) * first_row.min(max_top) as f32 / max_top.max(1) as f32;
        let thumb = Rect::new(track.x - 3., y, track.w + 6., thumb_h);
        Self {
            track,
            thumb,
            total,
            visible,
            max_top,
        }
    }

    /// A click centres the thumb on the requested display row. At either
    /// end the result is clamped exactly like the editor scrollbar.
    pub(crate) fn click(self, y: f32) -> u64 {
        let travel = self.track.h - self.thumb.h;
        if travel <= 0. || self.max_top == 0 {
            return 0;
        }
        let fraction = ((y - self.track.y - self.thumb.h * 0.5) / travel).clamp(0., 1.);
        (f64::from(fraction) * self.max_top as f64).round() as u64
    }
}

#[cfg(test)]
mod tests;
