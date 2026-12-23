//! A simulated room, mic and sink, for tests and `--simulate`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

use super::scene::{Scene, ScenePath};
use super::{AudioBackend, Channel, Route, Source, Stream};
use crate::cal::Calibration;
use crate::dsp::biquad::{Biquad, BiquadState};
use crate::dsp::{Rng, SAMPLE_RATE, db_to_amplitude};
use crate::eq::EqSet;

const RATE: f64 = SAMPLE_RATE as f64;

/// One channel's acoustic path from sink to mic.
#[derive(Debug, Clone)]
pub struct SimRoom {
    /// Room modes and speaker irregularities: (Hz, dB, Q).
    pub resonances: Vec<(f64, f64, f64)>,
    /// Speaker low-frequency roll-off: (Hz, Q).
    pub high_pass: (f64, f64),
    /// Discrete reflections: (ms, linear gain).
    pub reflections: Vec<(f64, f64)>,
    /// Broadband gain from sink full scale to mic dBFS at sink volume 1.0.
    pub gain_db: f64,
    /// Acoustic + latency delay in samples.
    pub delay: usize,
}

impl SimRoom {
    fn filters(&self) -> Vec<Biquad> {
        let mut f: Vec<Biquad> = self
            .resonances
            .iter()
            .map(|&(hz, db, q)| Biquad::peaking(RATE, hz, db, q))
            .collect();
        f.push(Biquad::high_pass(RATE, self.high_pass.0, self.high_pass.1));
        f
    }

    /// Analytic response (no reflections) in dB relative to `gain_db`.
    #[must_use]
    pub fn shape_db(&self, freq: f64) -> f64 {
        self.filters()
            .iter()
            .map(|b| b.magnitude_db(RATE, freq))
            .sum()
    }
}

/// The whole simulated setup.
#[derive(Debug, Clone)]
pub struct SimConfig {
    pub rooms: [SimRoom; 2],
    /// The simulated mic's own response (a high shelf), removed again by [`SimConfig::calibration`].
    pub mic_shelf: (f64, f64),
    pub sens_factor: f64,
    /// The mic's hiss, white, dBFS RMS.
    pub noise_dbfs: f64,
    /// The room's rumble (traffic, ventilation): noise falling 12 dB per octave above
    /// 60 Hz, set by the level of the white noise it is made from, dBFS RMS. About 38 dB SPL
    /// in the 63 Hz octave: a real room with some traffic or ventilation.
    pub rumble_dbfs: f64,
    /// 1.0 = real time; larger values run measurements faster.
    pub speed: f64,
    /// A real room behind the sound ([`Scene`]): when set, the bass and the reflections come
    /// from its size and where the speakers and the mic are, and `rooms` describe only the
    /// speakers themselves.
    pub scene: Option<Scene>,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            rooms: [
                SimRoom {
                    resonances: vec![
                        // The room's length mode, lightly damped like a real room's: it rings
                        // for about 0.8 s (a peaking filter's poles give T60 = 2.2·Q·A / f,
                        // A = 10^(gain/40)).
                        (33.0, 10.0, 7.0),
                        (48.0, 6.0, 5.0),
                        (97.0, 8.0, 12.0),
                        (122.0, 10.0, 6.0),
                        (181.0, 5.0, 6.0),
                        (226.0, -7.0, 6.0),
                        (650.0, 3.0, 4.0),
                        (2500.0, 3.5, 2.5),
                        (12_000.0, 4.0, 1.0),
                    ],
                    high_pass: (42.0, 0.8),
                    reflections: vec![(3.1, 0.25), (7.4, 0.15), (13.0, 0.1)],
                    gain_db: -24.0,
                    delay: 2400 + 140,
                },
                SimRoom {
                    resonances: vec![
                        (33.0, 9.0, 7.0),
                        (45.0, 7.0, 8.0),
                        (110.0, 6.0, 5.0),
                        (450.0, 5.0, 5.0),
                        (775.0, -4.0, 4.0),
                        (1026.0, 3.0, 2.0),
                        (5000.0, -2.5, 1.5),
                    ],
                    high_pass: (40.0, 0.8),
                    reflections: vec![(2.7, 0.22), (8.9, 0.12)],
                    gain_db: -22.5,
                    delay: 2400 + 170,
                },
            ],
            mic_shelf: (6000.0, 2.0),
            sens_factor: -0.3,
            noise_dbfs: -95.0,
            rumble_dbfs: -52.0,
            speed: 1.0,
            scene: None,
        }
    }
}

impl SimConfig {
    /// The speakers of [`SimConfig::default`] in a real room ([`Scene::living_room`]): moving
    /// the mic or the speakers changes the bass as it would at home, and the room screen can
    /// be checked against a room whose size and layout are known.
    #[must_use]
    pub fn living_room() -> Self {
        let mut config = Self::default();
        for room in &mut config.rooms {
            // The speakers' own character only: the room adds its resonances and reflections.
            room.resonances.retain(|&(hz, _, _)| hz > 300.0);
            room.reflections.clear();
        }
        config.scene = Some(Scene::living_room());
        config
    }

    /// Calibration file describing the simulated mic.
    #[must_use]
    pub fn calibration(&self) -> Calibration {
        let shelf = Biquad::high_shelf(RATE, self.mic_shelf.0, self.mic_shelf.1);
        let points: Vec<(f64, f64)> = (0..=616)
            .map(|i| {
                let f = 10.0 * 2000f64.powf(f64::from(i) / 616.0);
                (f, shelf.magnitude_db(RATE, f))
            })
            .collect();
        Calibration::from_points(self.sens_factor, &points)
    }
}

/// Mutable simulated system state shared with [`crate::platform::sim`].
#[derive(Debug, Clone)]
pub struct SimState {
    /// Output volume, 1.0 being unity (on Linux, wpctl's cubic scale).
    pub sink_volume: f64,
    /// EQ loaded into the simulated EQ host, applied to [`Route::ThroughEq`] playback.
    pub eq: Option<EqSet>,
    /// Distance from the speakers to the wall behind them, m, once the placement screen
    /// has moved them; its bass reflection cancels around a quarter wavelength.
    pub wall_m: Option<f64>,
    /// Which mic position is being measured (each added position moves the mic, see
    /// [`crate::audio::scene::MIC_OFFSETS`]); only a [`Scene`] hears the difference.
    pub mic_position: usize,
    /// False until the simulated mic is plugged in.
    pub mic_plugged: bool,
    /// Outputs besides the speakers, `(name, description)`: the mic hardly hears them, as it
    /// would not hear a laptop's own speakers across the room.
    pub other_outputs: Vec<(String, String)>,
    /// The system's default output, when not the speakers.
    pub default_output: Option<String>,
    /// Streams started so far: each gets its own noise, the same on every run.
    pub streams: u64,
    /// Named comparison presets exported into the simulated EQ host (`save_named_preset`).
    pub saved_presets: Vec<(String, EqSet)>,
    /// Every preset the simulated EQ host holds, by name: installed, listened to, verified
    /// or exported, in this session or (put here by a test) an earlier one, and the user's own
    /// (put here by a test).
    pub presets: Vec<String>,
    /// True once the simulated EQ host has been configured for multi-output tracking with the
    /// `Flat` pass-through fallback preset.
    pub host_configured: bool,
    /// Simulated per-output autoload assignments: `(device_name, device_description, preset_name)`.
    pub autoloads: Vec<(String, String, String)>,
}

impl Default for SimState {
    fn default() -> Self {
        Self {
            sink_volume: 0.8,
            eq: None,
            wall_m: None,
            mic_position: 0,
            mic_plugged: true,
            other_outputs: Vec::new(),
            default_output: None,
            streams: 0,
            saved_presets: Vec::new(),
            presets: Vec::new(),
            host_configured: false,
            autoloads: Vec::new(),
        }
    }
}

/// Distance from the speaker to the mic in the simulated room, m (for the wall reflection's
/// level).
const LISTENING_M: f64 = 1.0;
/// Above this the speakers beam forward and the wall behind them hardly reflects, Hz.
const WALL_LOW_PASS_HZ: f64 = 250.0;

/// The wall reflection for a speaker `d` metres from it: (delay in samples, gain).
fn wall_reflection(d: f64) -> (usize, f64) {
    let extra = 2.0 * d;
    (
        (extra / crate::dsp::room::SPEED_OF_SOUND * RATE).round() as usize,
        LISTENING_M / (LISTENING_M + extra),
    )
}

/// Renders audio through the simulated room.
#[derive(Debug, Clone)]
pub struct SimBackend {
    config: Arc<SimConfig>,
    state: Arc<Mutex<SimState>>,
}

impl SimBackend {
    #[must_use]
    pub fn new(config: SimConfig, state: Arc<Mutex<SimState>>) -> Self {
        Self {
            config: Arc::new(config),
            state,
        }
    }

    /// Renders a whole `Once` source offline (no threads, no pacing), for tests.
    #[must_use]
    pub fn render_offline(&self, mut source: Source, route: Route) -> Vec<f32> {
        let total = source.total_frames().unwrap_or(SAMPLE_RATE as usize);
        let mut chain = StereoChain::new(&self.config, route, 99);
        let mut stereo = vec![0f32; total * 2];
        source.fill(&mut stereo);
        let mut out = vec![0f32; total];
        chain.process(&self.config, &self.state, &stereo, &mut out);
        out
    }
}

/// Uniformly partitioned overlap-add FFT convolver.
///
/// Streaming callers pass slices whose length is a multiple of [`BLOCK`]; a shorter tail slice
/// is only valid as the final chunk of an offline render (`finalized` guards against reusing
/// the convolver after a zero-padded tail).
struct FirConvolver {
    fft: Arc<dyn RealToComplex<f64>>,
    ifft: Arc<dyn ComplexToReal<f64>>,
    /// Frequency-domain kernel partitions, each of length `BLOCK + 1`.
    parts: Vec<Vec<Complex<f64>>>,
    /// Circular buffer of past input block spectra (`fdl.len() == parts.len()`).
    fdl: Vec<Vec<Complex<f64>>>,
    fdl_pos: usize,
    overlap: Vec<f64>,
    time_buf: Vec<f64>,
    acc: Vec<Complex<f64>>,
    block_buf: Vec<f32>,
    finalized: bool,
}

impl FirConvolver {
    fn new(kernel: &[f32]) -> Self {
        let fft_len = BLOCK * 2;
        let bins = BLOCK + 1;
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(fft_len);
        let ifft = planner.plan_fft_inverse(fft_len);
        let num_parts = kernel.len().div_ceil(BLOCK).max(1);
        let mut parts = Vec::with_capacity(num_parts);
        let mut buf = vec![0.0; fft_len];
        for p in 0..num_parts {
            buf.fill(0.0);
            let start = p * BLOCK;
            let end = (start + BLOCK).min(kernel.len());
            for (d, &s) in buf.iter_mut().zip(&kernel[start..end]) {
                *d = f64::from(s);
            }
            let mut spec = fft.make_output_vec();
            fft.process(&mut buf, &mut spec)
                .expect("buffer sizes match the plan");
            parts.push(spec);
        }
        Self {
            fft,
            ifft,
            parts,
            fdl: vec![vec![Complex::new(0.0, 0.0); bins]; num_parts],
            fdl_pos: 0,
            overlap: vec![0.0; BLOCK],
            time_buf: vec![0.0; fft_len],
            acc: vec![Complex::new(0.0, 0.0); bins],
            block_buf: vec![0.0; BLOCK],
            finalized: false,
        }
    }

    fn process_slice(&mut self, buf: &mut [f32]) {
        debug_assert!(
            !self.finalized,
            "FirConvolver::process_slice called again after a partial (< BLOCK) tail chunk"
        );
        for chunk in buf.chunks_mut(BLOCK) {
            if chunk.len() == BLOCK {
                self.process_block(chunk);
            } else {
                self.finalized = true;
                self.block_buf.fill(0.0);
                self.block_buf[..chunk.len()].copy_from_slice(chunk);
                let mut tmp = std::mem::take(&mut self.block_buf);
                self.process_block(&mut tmp);
                chunk.copy_from_slice(&tmp[..chunk.len()]);
                self.block_buf = tmp;
            }
        }
    }

    fn process_block(&mut self, buf: &mut [f32]) {
        let fft_len = BLOCK * 2;
        self.time_buf[..BLOCK]
            .iter_mut()
            .zip(buf.iter())
            .for_each(|(d, &s)| *d = f64::from(s));
        self.time_buf[BLOCK..].fill(0.0);
        self.fft
            .process(&mut self.time_buf, &mut self.fdl[self.fdl_pos])
            .expect("buffer sizes match the plan");
        self.acc.fill(Complex::new(0.0, 0.0));
        let n_parts = self.parts.len();
        for (p, part) in self.parts.iter().enumerate() {
            let idx = (self.fdl_pos + n_parts - p) % n_parts;
            for ((a, &x), &h) in self.acc.iter_mut().zip(&self.fdl[idx]).zip(part) {
                *a += x * h;
            }
        }
        self.fdl_pos = (self.fdl_pos + 1) % n_parts;
        self.ifft
            .process(&mut self.acc, &mut self.time_buf)
            .expect("buffer sizes match the plan");
        let scale = 1.0 / fft_len as f64;
        for (i, sample) in buf.iter_mut().enumerate().take(BLOCK) {
            *sample = (self.time_buf[i] * scale + self.overlap[i]) as f32;
            self.overlap[i] = self.time_buf[BLOCK + i] * scale;
        }
    }
}

/// Per-speaker EQ + room propagation state.
struct SpeakerChain {
    eq: Vec<Biquad>,
    eq_state: Vec<BiquadState>,
    eq_fir: Option<FirConvolver>,
    eq_gain: f64,
    room: Vec<Biquad>,
    room_state: Vec<BiquadState>,
    reflections: Vec<(usize, f64)>,
    /// The real room's path, when there is a [`Scene`]: then the fixed reflections and the
    /// wall below are not used.
    scene: Option<ScenePath>,
    /// Where the scene's path was worked out for: the wall distance and the mic position.
    scene_at: (Option<f64>, usize),
    /// Room output before reflections, for the reflection taps.
    dry: Vec<f64>,
    /// Room output with reflections, for the propagation delay.
    wet: Vec<f64>,
    /// The wall behind the speaker: low-passed room output, delay and gain.
    wall: Option<(Biquad, BiquadState, usize, f64)>,
    bass: Vec<f64>,
    pos: usize,
    delay: usize,
    gain: f64,
    scratch: Vec<f32>,
}

/// Stereo room + single shared microphone simulator.
///
/// Each speaker path is initialised lazily on its first non-zero sample so single-channel runs
/// (such as live level/placement loops) never pay to construct or tick the unused speaker's room.
struct StereoChain {
    route: Route,
    speakers: [Option<SpeakerChain>; 2],
    mic: Biquad,
    mic_state: BiquadState,
    noise: f64,
    /// Rumble: input level, the two one-pole low-passes' coefficient and states.
    rumble: (f64, f64, f64, f64),
    rng: Rng,
}

const HISTORY: usize = 1 << 16;
/// Samples made at a time.
const BLOCK: usize = 1024;
/// Fixed audio-interface latency (samples, 50 ms) added to a [`Scene`]'s geometric time of flight.
const SCENE_BASE_DELAY: usize = 2400;

fn scene_delay(scene: &Scene, channel: usize, wall_m: Option<f64>, position: usize) -> usize {
    let flight = (scene.direct_distance_m(channel, wall_m, position)
        / crate::dsp::room::SPEED_OF_SOUND
        * RATE)
        .round() as usize;
    (SCENE_BASE_DELAY + flight).min(HISTORY - 1)
}

impl SpeakerChain {
    fn new(config: &SimConfig, st: &SimState, channel: Channel, route: Route) -> Self {
        let room = &config.rooms[channel.index()];
        let (eq, eq_fir, eq_gain) = match (&st.eq, route) {
            (Some(set), Route::ThroughEq) => {
                if let Some(stereo) = set.exported_fir_samples() {
                    (
                        Vec::new(),
                        Some(FirConvolver::new(&stereo[channel.index()])),
                        1.0,
                    )
                } else {
                    (
                        set.channels[channel.index()]
                            .iter()
                            .map(crate::eq::Filter::biquad)
                            .collect(),
                        None,
                        db_to_amplitude(set.preamp_db + set.trim_db[channel.index()]),
                    )
                }
            }
            _ => (Vec::new(), None, 1.0),
        };
        let filters = room.filters();
        let scene = config
            .scene
            .as_ref()
            .map(|s| s.path(channel.index(), st.wall_m, st.mic_position));
        let delay = config.scene.as_ref().map_or(room.delay, |s| {
            scene_delay(s, channel.index(), st.wall_m, st.mic_position)
        });
        Self {
            scene,
            scene_at: (st.wall_m, st.mic_position),
            eq_state: vec![BiquadState::default(); eq.len()],
            eq,
            eq_fir,
            eq_gain,
            room_state: vec![BiquadState::default(); filters.len()],
            room: filters,
            reflections: room
                .reflections
                .iter()
                .map(|&(ms, g)| ((ms * RATE / 1000.0) as usize, g))
                .collect(),
            dry: vec![0.0; HISTORY],
            wet: vec![0.0; HISTORY],
            wall: st.wall_m.map(|d| {
                let (delay, gain) = wall_reflection(d);
                (
                    Biquad::low_pass(RATE, WALL_LOW_PASS_HZ, std::f64::consts::FRAC_1_SQRT_2),
                    BiquadState::default(),
                    delay,
                    gain,
                )
            }),
            bass: vec![0.0; HISTORY],
            pos: 0,
            delay,
            gain: db_to_amplitude(room.gain_db) * st.sink_volume.powi(3),
            scratch: Vec::new(),
        }
    }

    /// Moves the wall behind the speaker (or removes it), keeping the sound already in
    /// flight: a real room changes while the music plays.
    fn set_wall(&mut self, wall_m: Option<f64>, scene: Option<(&Scene, usize, usize)>) {
        if let (Some(path), Some((s, channel, position))) = (&mut self.scene, scene) {
            if self.scene_at != (wall_m, position) {
                path.move_to(s.path(channel, wall_m, position));
                self.delay = scene_delay(s, channel, wall_m, position);
                self.scene_at = (wall_m, position);
            }
            return;
        }
        match (wall_m, &mut self.wall) {
            (Some(d), Some((_, _, delay, gain))) => (*delay, *gain) = wall_reflection(d),
            (Some(d), None) => {
                let (delay, gain) = wall_reflection(d);
                self.wall = Some((
                    Biquad::low_pass(RATE, WALL_LOW_PASS_HZ, std::f64::consts::FRAC_1_SQRT_2),
                    BiquadState::default(),
                    delay,
                    gain,
                ));
            }
            (None, _) => self.wall = None,
        }
    }

    /// Processes this speaker's mono input in `self.scratch` and accumulates acoustic pressure
    /// at the microphone into `mic_sum`.
    fn accumulate(&mut self, mic_sum: &mut [f64]) {
        if let Some(fir) = &mut self.eq_fir {
            fir.process_slice(&mut self.scratch);
        }
        for (&v, acc) in self.scratch.iter().zip(mic_sum.iter_mut()) {
            let mut x = f64::from(v) * self.eq_gain;
            for (b, s) in self.eq.iter().zip(&mut self.eq_state) {
                x = b.tick(s, x);
            }
            for (b, s) in self.room.iter().zip(&mut self.room_state) {
                x = b.tick(s, x);
            }
            let at = |back: usize| (self.pos + HISTORY - back) % HISTORY;
            let y = if let Some(path) = &mut self.scene {
                path.tick(x)
            } else {
                self.dry[at(0)] = x;
                let mut y = x;
                for &(d, g) in &self.reflections {
                    y += g * self.dry[at(d)];
                }
                if let Some((lp, state, delay, gain)) = &mut self.wall {
                    self.bass[at(0)] = lp.tick(state, x);
                    y += *gain * self.bass[at(*delay)];
                }
                y
            };
            self.wet[at(0)] = y;
            let delayed = self.wet[at(self.delay)];
            self.pos += 1;
            *acc += delayed * self.gain;
        }
    }
}

impl StereoChain {
    fn new(config: &SimConfig, route: Route, seed: u64) -> Self {
        Self {
            route,
            speakers: [None, None],
            mic: Biquad::high_shelf(RATE, config.mic_shelf.0, config.mic_shelf.1),
            mic_state: BiquadState::default(),
            noise: db_to_amplitude(config.noise_dbfs) / 2f64.sqrt(),
            rumble: (
                db_to_amplitude(config.rumble_dbfs),
                1.0 - (-std::f64::consts::TAU * 60.0 / RATE).exp(),
                0.0,
                0.0,
            ),
            rng: Rng::new(seed),
        }
    }

    fn process(
        &mut self,
        config: &SimConfig,
        state: &Mutex<SimState>,
        stereo: &[f32],
        out: &mut [f32],
    ) {
        let frames = out.len();
        let st = state.lock().expect("sim state lock poisoned").clone();
        let mut mic_sum = vec![0.0f64; frames];
        let stereo_frames = stereo.as_chunks::<2>().0;
        for (c, ch) in Channel::BOTH.into_iter().enumerate() {
            let has_signal =
                self.speakers[c].is_some() || stereo_frames.iter().any(|f| f[c] != 0.0);
            if !has_signal {
                continue;
            }
            let spk = self.speakers[c]
                .get_or_insert_with(|| SpeakerChain::new(config, &st, ch, self.route));
            spk.gain = db_to_amplitude(config.rooms[c].gain_db) * st.sink_volume.powi(3);
            let scene = config.scene.as_ref().map(|s| (s, c, st.mic_position));
            spk.set_wall(st.wall_m, scene);
            spk.scratch.clear();
            spk.scratch.extend(stereo_frames.iter().map(|f| f[c]));
            spk.accumulate(&mut mic_sum);
        }
        for (dst, &pressure) in out.iter_mut().zip(&mic_sum) {
            let z = self.mic.tick(&mut self.mic_state, pressure);
            let (level, a, y1, y2) = &mut self.rumble;
            *y1 += *a * (*level * self.rng.next_gaussian() - *y1);
            *y2 += *a * (*y1 - *y2);
            *dst = (z + *y2 + self.noise * self.rng.next_gaussian()) as f32;
        }
    }
}

impl AudioBackend for SimBackend {
    fn start(&mut self, mut source: Source, route: Route) -> Result<Stream> {
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let config = Arc::clone(&self.config);
        let state = Arc::clone(&self.state);
        let finished2 = Arc::clone(&finished);
        // Each stream's noise comes from its number: the same on every run.
        let seed = {
            let mut st = self.state.lock().expect("sim state lock poisoned");
            st.streams += 1;
            st.streams ^ 0x5eed
        };
        let mut chain = StereoChain::new(&config, route, seed);
        let every = Duration::from_secs_f64(BLOCK as f64 / RATE / config.speed);
        let rx = crate::background::paced(every, Arc::clone(&stop), move || {
            let mut stereo = vec![0f32; BLOCK * 2];
            source.fill(&mut stereo);
            let mut buf = vec![0f32; BLOCK];
            chain.process(&config, &state, &stereo, &mut buf);
            if source.is_done() {
                finished2.store(true, Ordering::Release);
            }
            buf
        });
        Ok(Stream::new(
            rx,
            finished,
            Box::new(move || stop.store(true, Ordering::Release)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fir_convolver_matches_direct_convolution_across_partitions() {
        // Multi-partition kernel (> 2 * BLOCK taps) convolved with a multi-block signal.
        let mut kernel = vec![0.0f32; BLOCK * 2 + 137];
        kernel[0] = 0.5;
        kernel[73] = -0.25;
        kernel[BLOCK + 19] = 0.4;
        kernel[BLOCK * 2 + 100] = -0.15;

        let mut signal = vec![0.0f32; BLOCK * 4 + 50];
        signal[10] = 1.0;
        signal[BLOCK + 300] = -0.7;
        signal[BLOCK * 2 + 5] = 0.3;

        let mut expected = vec![0.0f64; signal.len()];
        for (i, &x) in signal.iter().enumerate() {
            if x == 0.0 {
                continue;
            }
            for (j, &h) in kernel.iter().enumerate() {
                if i + j < expected.len() {
                    expected[i + j] += f64::from(x) * f64::from(h);
                }
            }
        }

        let mut conv = FirConvolver::new(&kernel);
        let mut got = signal;
        conv.process_slice(&mut got);
        for (i, (&g, &e)) in got.iter().zip(&expected).enumerate() {
            assert!(
                (f64::from(g) - e).abs() < 1e-5,
                "sample {i}: got {g}, expected {e}"
            );
        }
    }
}
