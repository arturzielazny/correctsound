//! A model of the room's bass: the room as a rectangular box whose walls reflect the bass,
//! its standing waves (modes), and what they do at any seat for speakers anywhere.
//!
//! Every mode of a box `length × width × height` is a pattern of loud and silent places,
//! `cos(l·π·x/length)·cos(m·π·y/width)·cos(n·π·z/height)`, ringing at
//! `343/2 · √((l/length)² + (m/width)² + (n/height)²)` Hz. A speaker drives a mode as hard
//! as the pattern is loud where the speaker is, and the seat hears it as loud as it is
//! where the seat is; the bass at the seat is the sum over all modes (Kuttruff, Room
//! Acoustics, ch. 3). How long each mode rings comes from the measurement where it was
//! measured ([`super::modes`]), and from the room's reverberation otherwise.
//!
//! Real rooms are not rigid boxes (windows, plasterboard, doors and furniture soften the
//! patterns), so the model is only trusted as far as it reproduces the measurement: on a
//! real living room it did so within about 3 dB below 60 Hz, where the lowest and
//! longest-ringing modes are, and poorly above about 70 Hz, where modes crowd together and
//! centimetres decide. [`agreement_db`] says how well it does in a given room.

use realfft::num_complex::Complex;
use serde::{Deserialize, Serialize};

use super::modes::{BassSpectrum, Mode};
use super::room::SPEED_OF_SOUND;
use super::spectrum::Response;

/// Floor for the highest mode summed by the model, Hz. Small rooms raise this with their
/// judged band (up to 150 Hz, chart grid to ~188 Hz) so the response there is not cut short,
/// while larger rooms stay at 200 Hz instead of summing unnecessary oblique modes.
const MODEL_TOP_MIN_HZ: f64 = 200.0;
/// Default lower bound of the room model's comparison band, Hz.
pub const FROM_HZ: f64 = 25.0;
/// Floor for the upper bound of the comparison band (large rooms), Hz.
pub const TRUSTED_TO_HZ: f64 = 60.0;
/// Floor for the upper bound of the seat map and suggestions (large rooms), Hz.
pub const JUDGED_TO_HZ: f64 = 80.0;
/// Floor for the upper bound of L/R modal balance comparisons, Hz.
pub const BALANCE_TO_HZ: f64 = 55.0;
/// Points per octave of the model's frequency grid.
const POINTS_PER_OCTAVE: f64 = 48.0;
/// A measured mode is matched to a model mode this close in frequency, as a ratio.
const MATCH_TOLERANCE: f64 = 0.04;
/// The receiver is averaged over a square this far to each side, m: the measurement
/// averages several mic positions, which fills the deepest single-point dips.
pub const SEAT_SPREAD_M: f64 = 0.2;

/// Frequency bands scaled to a room's lowest standing wave, so small rooms (~3 m,
/// fundamental ~57 Hz) are judged on their own modes rather than a large-room 25–60 Hz
/// window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BassBand {
    pub from_hz: f64,
    pub trusted_to_hz: f64,
    pub judged_to_hz: f64,
    pub balance_to_hz: f64,
}

/// The room's inside dimensions, m: `length` front to back (from the wall behind the
/// speakers), `width` side to side, `height` floor to ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Room {
    pub length: f64,
    pub width: f64,
    pub height: f64,
}

/// A place in the room, m: `x` from the wall behind the speakers, `y` from the wall on the
/// left (seen from the seat), `z` above the floor.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

/// The room, where the speakers are (left, right) and where the listener sits.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Setup {
    pub room: Room,
    pub speakers: [Point; 2],
    pub seat: Point,
}

/// How far anything stays from a wall, m.
const WALL_GAP: f64 = 0.05;

impl Setup {
    /// The usual layout in `room`: speakers 1.2 m apart (less in a narrow room), 0.5 m out
    /// from the wall behind them and centred on it, the seat completing an equilateral
    /// triangle.
    #[must_use]
    pub fn typical(room: Room) -> Self {
        let spacing = (room.width * 0.4).min(1.2);
        let x = 0.5_f64.min(room.length / 4.0);
        let mid = room.width / 2.0;
        let mut setup = Self {
            room,
            speakers: [
                Point {
                    x,
                    y: mid - spacing / 2.0,
                    z: 1.0,
                },
                Point {
                    x,
                    y: mid + spacing / 2.0,
                    z: 1.0,
                },
            ],
            seat: Point {
                x: x + spacing * 3f64.sqrt() / 2.0,
                y: mid,
                z: 1.1,
            },
        };
        setup.keep_inside();
        setup
    }

    /// Moves everything inside the room, a little away from the walls.
    pub fn keep_inside(&mut self) {
        let r = self.room;
        let inside = |p: &mut Point| {
            p.x = p.x.clamp(WALL_GAP, (r.length - WALL_GAP).max(WALL_GAP));
            p.y = p.y.clamp(WALL_GAP, (r.width - WALL_GAP).max(WALL_GAP));
            p.z = p.z.clamp(WALL_GAP, (r.height - WALL_GAP).max(WALL_GAP));
        };
        for p in &mut self.speakers {
            inside(p);
        }
        inside(&mut self.seat);
    }
}

/// One standing wave of the room.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoomMode {
    /// How many half-waves fit front to back, side to side and floor to ceiling.
    pub order: [u8; 3],
    pub hz: f64,
}

/// What kind of standing wave a mode is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Between two facing walls: the strongest.
    Axial,
    /// Around four walls.
    Tangential,
    /// Around all six.
    Oblique,
}

impl Room {
    /// The length of axis `i`: 0 length, 1 width, 2 height.
    fn axis(&self, i: usize) -> f64 {
        [self.length, self.width, self.height][i]
    }

    /// True when the dimensions are plausible for a room (1.5–30 m, 1.8–10 m high).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        (1.5..=30.0).contains(&self.length)
            && (1.5..=30.0).contains(&self.width)
            && (1.8..=10.0).contains(&self.height)
    }

    /// The lowest axial standing wave of the room, Hz.
    #[must_use]
    pub fn fundamental_hz(&self) -> f64 {
        let longest = self.length.max(self.width).max(self.height).max(0.5);
        SPEED_OF_SOUND / (2.0 * longest)
    }

    /// Frequency bands scaled to this room's fundamental mode.
    #[must_use]
    pub fn bass_band(&self) -> BassBand {
        let f0 = self.fundamental_hz();
        let trusted_to_hz = (2.0 * f0).clamp(TRUSTED_TO_HZ, 125.0);
        let judged_to_hz = (2.6 * f0).clamp(JUDGED_TO_HZ, 150.0);
        let balance_to_hz = (1.9 * f0).clamp(BALANCE_TO_HZ, 115.0);
        let max_from = (trusted_to_hz / 1.5).max(FROM_HZ);
        let from_hz = (f0 * 0.85).clamp(FROM_HZ, max_from);
        BassBand {
            from_hz,
            trusted_to_hz,
            judged_to_hz,
            balance_to_hz,
        }
    }

    /// Upper frequency of modes summed by the room model, Hz: at least 200 Hz, rising with
    /// the room's judged band in small rooms so the chart grid (up to `1.25 × judged_to_hz`)
    /// stays well below the cutoff.
    #[must_use]
    pub fn model_top_hz(&self) -> f64 {
        MODEL_TOP_MIN_HZ.max(self.bass_band().judged_to_hz * 1.75)
    }

    /// The frequency of the mode `order`, Hz.
    #[must_use]
    pub fn mode_hz(&self, order: [u8; 3]) -> f64 {
        let s: f64 = (0..3)
            .map(|i| (f64::from(order[i]) / self.axis(i)).powi(2))
            .sum();
        SPEED_OF_SOUND / 2.0 * s.sqrt()
    }

    /// Every mode up to `top_hz`, lowest first.
    #[must_use]
    pub fn modes(&self, top_hz: f64) -> Vec<RoomMode> {
        let most = |len: f64| ((2.0 * len * top_hz / SPEED_OF_SOUND).clamp(0.0, 254.0)) as u8 + 1;
        let mut out = Vec::new();
        for l in 0..=most(self.length) {
            for m in 0..=most(self.width) {
                for n in 0..=most(self.height) {
                    let order = [l, m, n];
                    let hz = self.mode_hz(order);
                    if order != [0, 0, 0] && hz <= top_hz {
                        out.push(RoomMode { order, hz });
                    }
                }
            }
        }
        out.sort_by(|a, b| a.hz.total_cmp(&b.hz));
        out
    }
}

impl RoomMode {
    /// How loud the mode is at `p`, −1 to 1 (the sign is its phase).
    #[must_use]
    pub fn shape(&self, room: &Room, p: Point) -> f64 {
        let at = [p.x, p.y, p.z];
        (0..3)
            .map(|i| (f64::from(self.order[i]) * std::f64::consts::PI * at[i] / room.axis(i)).cos())
            .product()
    }

    #[must_use]
    pub fn kind(&self) -> Kind {
        match self.order.iter().filter(|&&n| n > 0).count() {
            1 => Kind::Axial,
            2 => Kind::Tangential,
            _ => Kind::Oblique,
        }
    }

    /// "(0,1,0)".
    #[must_use]
    pub fn label(&self) -> String {
        format!("({},{},{})", self.order[0], self.order[1], self.order[2])
    }

    /// Where it stands, in words: "side to side (5.24 m)", "front to back and side to
    /// side", "around the whole room".
    #[must_use]
    pub fn describe(&self, room: &Room) -> String {
        let names = ["front to back", "side to side", "floor to ceiling"];
        let axes: Vec<usize> = (0..3).filter(|&i| self.order[i] > 0).collect();
        match axes.as_slice() {
            [i] => {
                let n = self.order[*i];
                let harmonic = match n {
                    1 => String::new(),
                    2 => ", 2nd".to_owned(),
                    3 => ", 3rd".to_owned(),
                    n => format!(", {n}th"),
                };
                format!("{} ({:.2} m{harmonic})", names[*i], room.axis(*i))
            }
            [a, b] => format!("{} and {}", names[*a], names[*b]),
            _ => "around the whole room".to_owned(),
        }
    }

    /// Weight of the mode in the modal sum: modes with more non-zero orders have a smaller
    /// normalisation integral (`1/2` per non-zero order), so a larger weight.
    #[must_use]
    pub fn weight(&self) -> f64 {
        f64::from(1u32 << self.order.iter().filter(|&&n| n > 0).count())
    }
}

/// The model: the room's modes with how long each rings.
#[derive(Debug, Clone)]
pub struct Model {
    pub room: Room,
    pub modes: Vec<RoomMode>,
    /// T60 of each mode, s.
    pub t60_s: Vec<f64>,
    /// True for the modes whose T60 was measured.
    pub measured: Vec<bool>,
}

impl Model {
    /// The model of `room`, with the measured modes' decay times and `typical_t60_s` for
    /// the others. Each measured mode goes to the model mode nearest in frequency, within
    /// 4 %.
    #[must_use]
    pub fn new(room: Room, measured_modes: &[Mode], typical_t60_s: f64) -> Self {
        let modes = room.modes(room.model_top_hz());
        let mut t60_s = vec![typical_t60_s; modes.len()];
        let mut measured = vec![false; modes.len()];
        for m in measured_modes {
            if let Some(i) = nearest(&modes, m.hz) {
                t60_s[i] = m.t60_s;
                measured[i] = true;
            }
        }
        Self {
            room,
            modes,
            t60_s,
            measured,
        }
    }

    /// The model mode a measured resonance at `hz` most likely is: of those within 4 %, the
    /// one the speakers drive hardest at the seat (the nearest when `setup` is not given).
    #[must_use]
    pub fn identify(&self, hz: f64, setup: Option<&Setup>) -> Option<RoomMode> {
        let candidates = self
            .modes
            .iter()
            .filter(|m| (m.hz / hz - 1.0).abs() < MATCH_TOLERANCE);
        match setup {
            Some(s) => candidates
                .max_by(|a, b| coupling(a, s).total_cmp(&coupling(b, s)))
                .copied(),
            None => candidates
                .min_by(|a, b| (a.hz - hz).abs().total_cmp(&(b.hz - hz).abs()))
                .copied(),
        }
    }

    /// The response at `receiver` of `sources` playing the same signal (bass is mono in most
    /// music), per frequency, for a source of constant volume velocity.
    #[must_use]
    pub fn response(&self, sources: &[Point], receiver: Point, freqs: &[f64]) -> Vec<Complex<f64>> {
        Evaluator::new(self, freqs).response(sources, receiver)
    }

    /// The level at `receiver`, dB (relative), averaged over a square `spread` m to each
    /// side of it at the same height.
    #[must_use]
    pub fn level_db(
        &self,
        sources: &[Point],
        receiver: Point,
        freqs: &[f64],
        spread: f64,
    ) -> Vec<f64> {
        Evaluator::new(self, freqs).level_db(sources, receiver, spread)
    }

    /// How uneven the bass across this room's modal band would be everywhere at ear height `z`
    /// with the speakers where they are: a grid of `step` m.
    #[must_use]
    pub fn seat_map(&self, setup: &Setup, step: f64) -> SeatMap {
        let band = self.room.bass_band();
        let r = self.room;
        // Keep huge rooms responsive without altering resolution for typical rooms (<= 6 m).
        let step = step.max(r.length.max(r.width) / 60.0);
        let nx = ((r.length / step).floor() as usize).max(1);
        let ny = ((r.width / step).floor() as usize).max(1);
        let freqs = grid(band.from_hz, band.judged_to_hz);
        // Everything that does not depend on the seat, once.
        let drive: Vec<f64> = self
            .modes
            .iter()
            .map(|m| m.weight() * setup.speakers.iter().map(|&s| m.shape(&r, s)).sum::<f64>())
            .collect();
        let terms: Vec<Vec<Complex<f64>>> = freqs
            .iter()
            .map(|&f| {
                self.modes
                    .iter()
                    .zip(&self.t60_s)
                    .map(|(m, &t60)| f / resonance(m.hz, t60, f))
                    .collect()
            })
            .collect();
        let cos_table = |order: usize, len: f64, at: f64| {
            (0..=order)
                .map(|n| (n as f64 * std::f64::consts::PI * at / len).cos())
                .collect::<Vec<f64>>()
        };
        let max_order = |i: usize| {
            self.modes
                .iter()
                .map(|m| m.order[i] as usize)
                .max()
                .unwrap_or(0)
        };
        let cz = cos_table(max_order(2), r.height, setup.seat.z);
        // Each row of seats on its own thread, joined back in order.
        let row = |iy: usize| {
            let mut values = Vec::with_capacity(nx);
            let y = (iy as f64 + 0.5) * step;
            let cy = cos_table(max_order(1), r.width, y);
            for ix in 0..nx {
                let x = (ix as f64 + 0.5) * step;
                let cx = cos_table(max_order(0), r.length, x);
                let at_seat: Vec<f64> = self
                    .modes
                    .iter()
                    .zip(&drive)
                    .map(|(m, d)| {
                        d * cx[m.order[0] as usize]
                            * cy[m.order[1] as usize]
                            * cz[m.order[2] as usize]
                    })
                    .collect();
                let db: Vec<f64> = freqs
                    .iter()
                    .zip(&terms)
                    .map(|(&f, t)| {
                        let mut h = Complex::new(-(setup.speakers.len() as f64) / f, 0.0);
                        for (a, term) in at_seat.iter().zip(t) {
                            h += *a * term;
                        }
                        super::power_to_db(h.norm_sqr())
                    })
                    .collect();
                values.push(unevenness_db(&freqs, &db));
            }
            values
        };
        let values: Vec<f64> = crate::background::map((0..ny).collect(), row)
            .into_iter()
            .flatten()
            .collect();
        SeatMap {
            nx,
            ny,
            step,
            values,
        }
    }
}

/// The model at a fixed set of frequencies, with each mode's resonance there worked out
/// once: evaluating many layouts then only sums.
struct Evaluator<'a> {
    model: &'a Model,
    freqs: Vec<f64>,
    /// Per frequency, per mode: `f / (fₙ² − f² + j·f·fₙ/Q)`.
    terms: Vec<Vec<Complex<f64>>>,
}

impl<'a> Evaluator<'a> {
    fn new(model: &'a Model, freqs: &[f64]) -> Self {
        let terms = freqs
            .iter()
            .map(|&f| {
                model
                    .modes
                    .iter()
                    .zip(&model.t60_s)
                    .map(|(m, &t60)| f / resonance(m.hz, t60, f))
                    .collect()
            })
            .collect();
        Self {
            model,
            freqs: freqs.to_vec(),
            terms,
        }
    }

    fn response(&self, sources: &[Point], receiver: Point) -> Vec<Complex<f64>> {
        let room = &self.model.room;
        let drive: Vec<f64> = self
            .model
            .modes
            .iter()
            .map(|m| {
                m.weight()
                    * m.shape(room, receiver)
                    * sources.iter().map(|&s| m.shape(room, s)).sum::<f64>()
            })
            .collect();
        self.freqs
            .iter()
            .zip(&self.terms)
            .map(|(&f, terms)| {
                // The room as a closed box (the mode of order 0: weight 1, the same
                // everywhere, `f / (0 − f²)`), then the modes.
                let mut h = Complex::new(-(sources.len() as f64) / f, 0.0);
                for (d, t) in drive.iter().zip(terms) {
                    h += *d * t;
                }
                h
            })
            .collect()
    }

    fn level_db(&self, sources: &[Point], receiver: Point, spread: f64) -> Vec<f64> {
        let room = self.model.room;
        let offsets: &[f64] = if spread > 0.0 {
            &[-1.0, 0.0, 1.0]
        } else {
            &[0.0]
        };
        let mut power = vec![0.0; self.freqs.len()];
        let mut n = 0.0;
        for dx in offsets {
            for dy in offsets {
                let r = Point {
                    x: (receiver.x + dx * spread)
                        .clamp(WALL_GAP, (room.length - WALL_GAP).max(WALL_GAP)),
                    y: (receiver.y + dy * spread)
                        .clamp(WALL_GAP, (room.width - WALL_GAP).max(WALL_GAP)),
                    z: receiver.z,
                };
                for (p, h) in power.iter_mut().zip(self.response(sources, r)) {
                    *p += h.norm_sqr();
                }
                n += 1.0;
            }
        }
        power.iter().map(|p| super::power_to_db(p / n)).collect()
    }
}

/// The denominator of one mode's resonance at `f`: `fₙ² − f² + j·f·fₙ/Q`, with `Q` from its
/// T60 (`Q = π·fₙ·T60 / 6.91`).
fn resonance(fn_hz: f64, t60: f64, f: f64) -> Complex<f64> {
    let q = std::f64::consts::PI * fn_hz * t60 / (3.0 * std::f64::consts::LN_10);
    Complex::new(fn_hz * fn_hz - f * f, f * fn_hz / q)
}

/// The index of the model mode nearest `hz`, within [`MATCH_TOLERANCE`].
fn nearest(modes: &[RoomMode], hz: f64) -> Option<usize> {
    modes
        .iter()
        .enumerate()
        .filter(|(_, m)| (m.hz / hz - 1.0).abs() < MATCH_TOLERANCE)
        .min_by(|a, b| (a.1.hz - hz).abs().total_cmp(&(b.1.hz - hz).abs()))
        .map(|(i, _)| i)
}

/// How hard the speakers drive `mode` at the seat: 0 to 1 per speaker, summed.
#[must_use]
pub fn coupling(mode: &RoomMode, setup: &Setup) -> f64 {
    setup
        .speakers
        .iter()
        .map(|&s| (mode.shape(&setup.room, s) * mode.shape(&setup.room, setup.seat)).abs())
        .sum()
}

/// How evenly the bass would be heard everywhere on the floor, as [`unevenness_db`] per
/// cell of a grid, row by row from the left wall (`y`), each from the wall behind the
/// speakers (`x`).
#[derive(Debug, Clone, PartialEq)]
pub struct SeatMap {
    pub nx: usize,
    pub ny: usize,
    /// Cell size, m.
    pub step: f64,
    pub values: Vec<f64>,
}

impl SeatMap {
    /// The value in the cell holding (`x`, `y`).
    #[must_use]
    pub fn at(&self, x: f64, y: f64) -> f64 {
        let ix = ((x / self.step) as usize).min(self.nx - 1);
        let iy = ((y / self.step) as usize).min(self.ny - 1);
        self.values[iy * self.nx + ix]
    }

    /// The most even cell within `radius` m of (`x`, `y`): its centre and value.
    #[must_use]
    pub fn best_near(&self, x: f64, y: f64, radius: f64) -> Option<(f64, f64, f64)> {
        (0..self.ny)
            .flat_map(|iy| (0..self.nx).map(move |ix| (ix, iy)))
            .map(|(ix, iy)| {
                let (cx, cy) = ((ix as f64 + 0.5) * self.step, (iy as f64 + 0.5) * self.step);
                (cx, cy, self.values[iy * self.nx + ix])
            })
            .filter(|(cx, cy, _)| (cx - x).hypot(cy - y) <= radius)
            .min_by(|a, b| a.2.total_cmp(&b.2))
    }
}

/// A log-spaced frequency grid from `from` to `to` Hz, [`POINTS_PER_OCTAVE`] per octave.
#[must_use]
pub fn grid(from: f64, to: f64) -> Vec<f64> {
    let n = ((to / from).log2() * POINTS_PER_OCTAVE).ceil() as usize;
    (0..=n)
        .map(|i| from * 2f64.powf(i as f64 / POINTS_PER_OCTAVE))
        .collect()
}

/// Moving average over `half` points to each side.
fn smooth(v: &[f64], half: usize) -> Vec<f64> {
    (0..v.len())
        .map(|i| {
            let (a, b) = (i.saturating_sub(half), (i + half + 1).min(v.len()));
            v[a..b].iter().sum::<f64>() / (b - a) as f64
        })
        .collect()
}

/// The peaks and dips of a response on a [`grid`], dB: smoothed to 1/12 octave, minus its
/// one-octave trend (which removes the speaker's own roll-off and the overall level).
fn ups_and_downs(db: &[f64]) -> Vec<f64> {
    let s = smooth(db, (POINTS_PER_OCTAVE / 24.0) as usize);
    let trend = smooth(&s, (POINTS_PER_OCTAVE / 2.0) as usize);
    s.iter().zip(&trend).map(|(a, b)| a - b).collect()
}

/// The model's peaks and dips (`model_db` on the [`grid`] `freqs`) laid over the measured
/// response's one-octave trend: the model as it would look if it also had the speaker's
/// roll-off, for drawing next to the measurement. What [`agreement_db`] compares.
#[must_use]
pub fn aligned(measured: &Response, freqs: &[f64], model_db: &[f64]) -> Vec<f64> {
    let m: Vec<f64> = freqs.iter().map(|&f| measured.at(f)).collect();
    let trend = smooth(
        &smooth(&m, (POINTS_PER_OCTAVE / 24.0) as usize),
        (POINTS_PER_OCTAVE / 2.0) as usize,
    );
    ups_and_downs(model_db)
        .iter()
        .zip(&trend)
        .map(|(d, t)| d + t)
        .collect()
}

/// How uneven a response on a [`grid`] is: the RMS of its peaks and dips, dB.
#[must_use]
pub fn unevenness_db(freqs: &[f64], db: &[f64]) -> f64 {
    debug_assert_eq!(freqs.len(), db.len());
    let d = ups_and_downs(db);
    (d.iter().map(|v| v * v).sum::<f64>() / d.len().max(1) as f64).sqrt()
}

/// How far the model's peaks and dips at the seat are from the measurement's across this
/// room's comparison band, dB RMS: about 3 in a room it describes well, 6–8 when the room or
/// the positions are wrong.
#[must_use]
pub fn agreement_db(measured: &Response, model: &Model, source: Point, seat: Point) -> f64 {
    let band = model.room.bass_band();
    let eval = Evaluator::new(model, &grid(band.from_hz / 1.5, band.trusted_to_hz * 1.5));
    let target = ups_and_downs(&measured_on_grid(measured, &eval.freqs));
    let pred = ups_and_downs(&eval.level_db(&[source], seat, SEAT_SPREAD_M));
    let inside: Vec<f64> = eval
        .freqs
        .iter()
        .zip(target.iter().zip(&pred))
        .filter(|(f, _)| (band.from_hz..=band.trusted_to_hz).contains(*f))
        .map(|(_, (a, b))| (a - b).powi(2))
        .collect();
    (inside.iter().sum::<f64>() / inside.len().max(1) as f64).sqrt()
}

fn measured_on_grid(measured: &Response, freqs: &[f64]) -> Vec<f64> {
    freqs.iter().map(|&f| measured.at(f)).collect()
}

/// Minimum clamped `L+R` summation gain (dB) so a deep nodal cancellation stays bounded.
const MONO_SUM_MIN_DB: f64 = -15.0;
/// Maximum clamped `L+R` summation gain (dB; theoretical coherent max is +3.01 dB).
const MONO_SUM_MAX_DB: f64 = 3.5;

/// The left speaker's level against the right one's at each of `modes_hz` (up to `to_hz`),
/// `(Hz, dB)`, from measurements made from the same mic positions (`(left, right)` pairs). At
/// a frequency where one standing wave dominates, the ratio is where the two speakers stand in
/// that wave, whatever the mic position: so it is the median over the positions, kept only
/// where they agree (within ±3 dB).
#[must_use]
pub fn left_right_balance(
    pairs: &[(&BassSpectrum, &BassSpectrum)],
    modes_hz: &[f64],
    to_hz: f64,
) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for &hz in modes_hz.iter().filter(|&&f| f <= to_hz) {
        let mut ratios: Vec<f64> = pairs
            .iter()
            .filter_map(|(l, r)| {
                // The mode's peak in the two together, within ±0.6 Hz.
                let peak = (-12..=12)
                    .map(|k| hz + f64::from(k) * 0.05)
                    .filter_map(|f| Some((f, l.at(f)?, r.at(f)?)))
                    .max_by(|a, b| {
                        (a.1.norm_sqr() + a.2.norm_sqr())
                            .total_cmp(&(b.1.norm_sqr() + b.2.norm_sqr()))
                    })?;
                Some(super::amplitude_to_db(
                    peak.1.norm() / peak.2.norm().max(1e-30),
                ))
            })
            .collect();
        if ratios.is_empty() {
            continue;
        }
        ratios.sort_by(f64::total_cmp);
        let median = ratios[ratios.len() / 2];
        if ratios.iter().all(|r| (r - median).abs() <= 3.0) || ratios.len() == 1 {
            out.push((hz, median));
        }
    }
    out
}

/// Measured simultaneous `L+R` summation gain `(Hz, dB)` at each mode up to `to_hz` from
/// Position 1's `[left, right, both]` [`BassSpectrum`] captures, relative to the incoherent
/// sum `0.5·(|H_L|² + |H_R|²)` (since `both` plays each channel at `−3 dB`).
///
/// Speaker roll-off and calibration cancel out identically between numerator and denominator;
/// values near `+3 dB` mean both speakers drive the mode in phase (same side of its nodal
/// line), while negative values mean they straddle a nodal line and cancel.
#[must_use]
pub fn mono_sum_at_modes(
    left: &BassSpectrum,
    right: &BassSpectrum,
    both: &BassSpectrum,
    modes_hz: &[f64],
    to_hz: f64,
) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for &hz in modes_hz.iter().filter(|&&f| f <= to_hz) {
        let Some((_, l, r, b)) = (-12..=12)
            .map(|k| hz + f64::from(k) * 0.05)
            .filter_map(|f| Some((f, left.at(f)?, right.at(f)?, both.at(f)?)))
            .max_by(|a, b| {
                (a.1.norm_sqr() + a.2.norm_sqr() + a.3.norm_sqr())
                    .total_cmp(&(b.1.norm_sqr() + b.2.norm_sqr() + b.3.norm_sqr()))
            })
        else {
            continue;
        };
        let incoh = 0.5 * (l.norm_sqr() + r.norm_sqr());
        if incoh > 1e-30 {
            let db =
                super::power_to_db(b.norm_sqr() / incoh).clamp(MONO_SUM_MIN_DB, MONO_SUM_MAX_DB);
            out.push((hz, db));
        }
    }
    out
}

/// How far `setup`'s predicted `L+R` modal summation gain is from the measured `mono_sum`,
/// dB RMS over the measured modes; `None` when no `L+R` sweep was captured.
#[must_use]
pub fn mono_sum_error_db(model: &Model, setup: &Setup, mono_sum: &[(f64, f64)]) -> Option<f64> {
    if mono_sum.is_empty() {
        return None;
    }
    let freqs: Vec<f64> = mono_sum.iter().map(|m| m.0).collect();
    Some(mono_sum_error_with(
        &Evaluator::new(model, &freqs),
        setup,
        mono_sum,
    ))
}

fn mono_sum_error_with(eval: &Evaluator<'_>, setup: &Setup, mono_sum: &[(f64, f64)]) -> f64 {
    // Average across three lateral points (±10 cm, head width) so a centred seat sitting on an
    // exact mathematical nodal zero (y = W/2) still reveals straddling L/R cancellation.
    let room = eval.model.room;
    let n = mono_sum.len();
    let mut p_both = vec![0.0; n];
    let mut p_incoh = vec![0.0; n];
    for dy in [-0.10, 0.0, 0.10] {
        let seat = Point {
            y: (setup.seat.y + dy).clamp(WALL_GAP, (room.width - WALL_GAP).max(WALL_GAP)),
            ..setup.seat
        };
        let hl = eval.response(&[setup.speakers[0]], seat);
        let hr = eval.response(&[setup.speakers[1]], seat);
        for i in 0..n {
            p_both[i] += (hl[i] + hr[i]).norm_sqr();
            p_incoh[i] += hl[i].norm_sqr() + hr[i].norm_sqr();
        }
    }
    let sum: f64 = mono_sum
        .iter()
        .enumerate()
        .map(|(i, &(_, meas_db))| {
            let pred_db = if p_incoh[i] > 1e-24 {
                super::power_to_db(p_both[i] / p_incoh[i]).clamp(MONO_SUM_MIN_DB, MONO_SUM_MAX_DB)
            } else {
                0.0
            };
            (pred_db - meas_db).powi(2)
        })
        .sum();
    (sum / n.max(1) as f64).sqrt()
}

/// How far `setup`'s predicted left/right balance at the seat is from the measured one,
/// dB RMS over the frequencies measured; `None` without any.
#[must_use]
pub fn balance_error_db(model: &Model, setup: &Setup, balance: &[(f64, f64)]) -> Option<f64> {
    if balance.is_empty() {
        return None;
    }
    let freqs: Vec<f64> = balance.iter().map(|b| b.0).collect();
    let eval = Evaluator::new(model, &freqs);
    let l = eval.level_db(&[setup.speakers[0]], setup.seat, SEAT_SPREAD_M);
    let r = eval.level_db(&[setup.speakers[1]], setup.seat, SEAT_SPREAD_M);
    let sum: f64 = balance
        .iter()
        .zip(l.iter().zip(&r))
        .map(|(b, (l, r))| (l - r - b.1).powi(2))
        .sum();
    Some((sum / balance.len() as f64).sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: Room = Room {
        length: 5.64,
        width: 5.24,
        height: 2.7,
    };

    fn corner_setup() -> Setup {
        Setup {
            room: ROOM,
            speakers: [
                Point {
                    x: 0.95,
                    y: 3.41,
                    z: 1.05,
                },
                Point {
                    x: 0.95,
                    y: 4.54,
                    z: 1.05,
                },
            ],
            seat: Point {
                x: 1.93,
                y: 3.975,
                z: 1.15,
            },
        }
    }

    #[test]
    fn modes_of_a_real_room() {
        let modes = ROOM.modes(50.0);
        let f: Vec<(String, f64)> = modes.iter().map(|m| (m.label(), m.hz)).collect();
        assert_eq!(f[0].0, "(1,0,0)");
        assert!((f[0].1 - 30.41).abs() < 0.02, "{f:?}");
        assert_eq!(f[1].0, "(0,1,0)");
        assert!((f[1].1 - 32.73).abs() < 0.02, "{f:?}");
        assert_eq!(f[2].0, "(1,1,0)");
        assert!((f[2].1 - 44.68).abs() < 0.02, "{f:?}");
        assert_eq!(modes[2].kind(), Kind::Tangential);
        assert_eq!(modes[1].describe(&ROOM), "side to side (5.24 m)");
        assert_eq!(modes[2].describe(&ROOM), "front to back and side to side");
    }

    #[test]
    fn a_seat_on_a_modes_silent_line_does_not_hear_it() {
        let model = Model::new(ROOM, &[], 0.6);
        let m = model.modes[0];
        let corner = Point {
            x: 0.1,
            y: 0.1,
            z: 0.1,
        };
        let middle = Point {
            x: ROOM.length / 2.0,
            y: 1.0,
            z: 1.2,
        };
        // At 30.4 Hz, the (1,0,0) mode's frequency, the middle of the length hears far less
        // than a corner (the 32.7 Hz mode next to it still reaches it).
        let at = |r: Point| model.response(&[corner], r, &[m.hz])[0].norm();
        assert!(
            at(corner) > 5.0 * at(middle),
            "{} vs {}",
            at(corner),
            at(middle)
        );
    }

    #[test]
    fn measured_decay_times_go_to_their_modes() {
        let measured = [Mode {
            hz: 32.7,
            t60_s: 1.7,
            t60_from_width_s: 1.7,
            prominence_db: 12.0,
        }];
        let model = Model::new(ROOM, &measured, 0.6);
        let i = model
            .modes
            .iter()
            .position(|m| m.order == [0, 1, 0])
            .expect("mode");
        assert_eq!(model.t60_s[i], 1.7);
        assert!(model.measured[i]);
        assert_eq!(model.t60_s[0], 0.6);
        // Identified with the speakers and the seat known: 45 Hz is the (1,1,0) mode.
        let named = model.identify(45.0, Some(&corner_setup())).expect("a mode");
        assert_eq!(named.order, [1, 1, 0]);
    }

    #[test]
    fn bass_band_and_model_top_adapt_to_room_size() {
        // Large living room (~5.6 m): keeps the classic ~25-61 Hz comparison / 80 Hz seat band
        // and the 200 Hz mode ceiling.
        let large = ROOM.bass_band();
        assert!((25.0..=27.0).contains(&large.from_hz), "{large:?}");
        assert!((60.0..=62.0).contains(&large.trusted_to_hz), "{large:?}");
        assert!((78.0..=82.0).contains(&large.judged_to_hz), "{large:?}");
        assert!((55.0..=60.0).contains(&large.balance_to_hz), "{large:?}");
        assert_eq!(ROOM.model_top_hz(), MODEL_TOP_MIN_HZ);

        // Small ~3 m room: shifts up onto its actual 55-120 Hz modes and raises the mode ceiling.
        let small_room = Room {
            length: 3.1,
            width: 2.9,
            height: 2.5,
        };
        let small = small_room.bass_band();
        assert!(small.from_hz >= 45.0 && small.from_hz <= 52.0, "{small:?}");
        assert!(
            small.trusted_to_hz >= 105.0 && small.trusted_to_hz <= 125.0,
            "{small:?}"
        );
        assert!(
            small.judged_to_hz >= 135.0 && small.judged_to_hz <= 150.0,
            "{small:?}"
        );
        assert!(
            small.balance_to_hz >= 95.0 && small.balance_to_hz <= 115.0,
            "{small:?}"
        );
        assert!(
            small_room.model_top_hz() > 240.0,
            "top={}",
            small_room.model_top_hz()
        );
    }

    #[test]
    fn small_room_agreement_distinguishes_true_layout_from_wrong_box() {
        let small = Room {
            length: 3.1,
            width: 2.9,
            height: 2.5,
        };
        let setup = Setup::typical(small);
        let true_model = Model::new(small, &[], 0.4);
        let freqs = grid(15.0, 220.0);
        let measured = Response {
            freqs: freqs.clone(),
            db: true_model.level_db(&[setup.speakers[0]], setup.seat, &freqs, SEAT_SPREAD_M),
        };
        let fit_true = agreement_db(&measured, &true_model, setup.speakers[0], setup.seat);
        let wrong_room = Room {
            length: 5.6,
            width: 4.8,
            height: 2.7,
        };
        let wrong_setup = Setup::typical(wrong_room);
        let wrong_model = Model::new(wrong_room, &[], 0.4);
        let fit_wrong = agreement_db(
            &measured,
            &wrong_model,
            wrong_setup.speakers[0],
            wrong_setup.seat,
        );
        assert!(fit_true < 0.2, "true small room fit={fit_true:.2}");
        assert!(fit_wrong > 3.0, "wrong big room fit={fit_wrong:.2}");
    }

    #[test]
    fn the_seat_map_finds_a_more_even_seat() {
        let setup = corner_setup();
        let model = Model::new(ROOM, &[], 0.8);
        let map = model.seat_map(&setup, 0.2);
        assert_eq!(map.values.len(), map.nx * map.ny);
        let here = map.at(setup.seat.x, setup.seat.y);
        let (_, _, best) = map
            .best_near(setup.seat.x, setup.seat.y, 0.6)
            .expect("cells");
        assert!(best <= here);
        assert!(map.values.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn huge_room_guards_mode_order_and_seat_map_grid_size() {
        // Length axis would exceed u8::MAX without clamping; other axes stay small so the test is fast.
        let corridor = Room {
            length: 30.0,
            width: 1.5,
            height: 1.8,
        };
        assert!(!corridor.modes(1500.0).is_empty());

        let hall = Room {
            length: 30.0,
            width: 24.0,
            height: 4.0,
        };
        let setup = Setup::typical(hall);
        let model = Model::new(hall, &[], 0.8);
        let map = model.seat_map(&setup, 0.1);
        assert!(map.nx <= 60 && map.ny <= 60, "{}x{}", map.nx, map.ny);
    }

    #[test]
    fn mono_sum_error_distinguishes_in_phase_from_nodal_cancellation() {
        // Verify mono_sum decisively distinguishes speakers straddling a mode's nodal line
        // (cancelling (0,1,0)) from speakers on the same side of it (summing to +3 dB).
        let rect = Room {
            length: 5.64,
            width: 4.0,
            height: 2.7,
        };
        let rect_model = Model::new(rect, &[], 0.8);
        let side_hz = rect.mode_hz([0, 1, 0]);
        let same_side = Setup {
            room: rect,
            speakers: [
                Point {
                    x: 0.7,
                    y: 2.4,
                    z: 1.0,
                },
                Point {
                    x: 0.7,
                    y: 3.6,
                    z: 1.0,
                },
            ],
            seat: Point {
                x: 1.9,
                y: 3.0,
                z: 1.1,
            },
        };
        let straddling = Setup {
            room: rect,
            speakers: [
                Point {
                    x: 0.7,
                    y: 1.2,
                    z: 1.0,
                },
                Point {
                    x: 0.7,
                    y: 2.8,
                    z: 1.0,
                },
            ],
            seat: Point {
                x: 1.9,
                y: 2.8,
                z: 1.1,
            },
        };
        let err_same = mono_sum_error_db(&rect_model, &same_side, &[(side_hz, 3.0)]).expect("err");
        let err_straddling =
            mono_sum_error_db(&rect_model, &straddling, &[(side_hz, 3.0)]).expect("err");
        assert!(
            err_same < 1.5 && err_straddling > 10.0,
            "expected L+R summation to reject straddling nodal cancellation: same={err_same:.1}, straddling={err_straddling:.1}"
        );
    }
}
