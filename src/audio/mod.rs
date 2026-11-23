//! Audio I/O: a playback source played on one channel while the mic is recorded.
//!
//! [`AudioBackend`] is implemented per platform (see [`crate::platform`]) and by the
//! simulator in [`sim`].

pub mod scene;
pub mod sim;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// A stereo output channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Channel {
    Left,
    Right,
}

impl Channel {
    pub const BOTH: [Self; 2] = [Self::Left, Self::Right];

    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::Left => 0,
            Self::Right => 1,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
        }
    }

    #[must_use]
    pub fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

/// Where playback is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Straight to the output, bypassing the EQ host.
    Hardware,
    /// Through the EQ host, so the loaded EQ applies (verification only).
    ThroughEq,
}

/// What to play.
#[derive(Debug, Clone)]
pub enum Program {
    /// Nothing: record only.
    Silence,
    /// Loop the signal forever, fading in over `fade_in` samples.
    Loop { signal: Arc<[f32]>, fade_in: usize },
    /// `pre` samples of silence, the signal once, then `post` samples of silence.
    Once {
        signal: Arc<[f32]>,
        pre: usize,
        post: usize,
    },
}

/// Which output channel(s) a [`Source`] plays on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Output {
    /// One speaker (`Left` or `Right`).
    Mono(Channel),
    /// Both speakers simultaneously at `−3 dB` (`1/√2`) per channel so summed acoustic power
    /// matches a single speaker.
    Both,
}

/// A short acoustic timing reference played on one speaker before a [`Program::Once`] signal.
#[derive(Debug, Clone)]
pub struct TimingPrefix {
    /// Reference chirp samples.
    pub signal: Arc<[f32]>,
    /// Which speaker plays the timing reference (typically [`Channel::Left`]).
    pub channel: Channel,
    /// Silence samples between the end of `signal` and the start of the main program.
    pub gap: usize,
}

impl TimingPrefix {
    /// Total samples occupied before the main program begins (`signal.len() + gap`).
    #[must_use]
    pub fn offset(&self) -> usize {
        self.signal.len() + self.gap
    }
}

/// A program bound to an output channel (or both), rendered block by block into interleaved stereo.
#[derive(Debug, Clone)]
pub struct Source {
    program: Program,
    output: Output,
    timing: Option<TimingPrefix>,
    pos: usize,
}

impl Source {
    #[must_use]
    pub fn new(program: Program, channel: Channel) -> Self {
        Self {
            program,
            output: Output::Mono(channel),
            timing: None,
            pos: 0,
        }
    }

    /// Creates a source that plays `program` simultaneously on both channels at `−3 dB` each.
    #[must_use]
    pub fn both(program: Program) -> Self {
        Self {
            program,
            output: Output::Both,
            timing: None,
            pos: 0,
        }
    }

    /// Attaches an acoustic timing reference chirp played after `pre` and before a
    /// [`Program::Once`] signal.
    #[must_use]
    pub fn with_timing_ref(mut self, timing: TimingPrefix) -> Self {
        self.timing = Some(timing);
        self
    }

    /// Output routing of the main program.
    #[must_use]
    pub fn output(&self) -> Output {
        self.output
    }

    /// Total frames for a `Once` program; `None` for endless programs.
    #[must_use]
    pub fn total_frames(&self) -> Option<usize> {
        let prefix = self.timing.as_ref().map_or(0, TimingPrefix::offset);
        match &self.program {
            Program::Once { signal, pre, post } => Some(pre + prefix + signal.len() + post),
            _ => None,
        }
    }

    /// True when there is nothing to play (record only).
    #[must_use]
    pub fn is_silent(&self) -> bool {
        matches!(self.program, Program::Silence)
    }

    /// True once a `Once` program has played everything including the trailing silence.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.total_frames().is_some_and(|t| self.pos >= t)
    }

    /// Frames rendered so far.
    #[must_use]
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Fills interleaved stereo `out`; frames past the end of a `Once` program are silent.
    pub fn fill(&mut self, out: &mut [f32]) {
        let (frames, _) = out.as_chunks_mut::<2>();
        for frame in frames {
            let [l, r] = self.next_frame();
            frame[0] = l;
            frame[1] = r;
        }
    }

    /// Fills a mono buffer with the summed samples of the active channel(s).
    pub fn fill_mono(&mut self, out: &mut [f32]) {
        for v in out {
            let [l, r] = self.next_frame();
            *v = match self.output {
                Output::Mono(Channel::Left) => l,
                Output::Mono(Channel::Right) => r,
                Output::Both => l + r,
            };
        }
    }

    fn next_frame(&mut self) -> [f32; 2] {
        let i = self.pos;
        self.pos += 1;
        match &self.program {
            Program::Silence => [0.0, 0.0],
            Program::Loop { signal, fade_in } => {
                if signal.is_empty() {
                    return [0.0, 0.0];
                }
                let v = signal[i % signal.len()];
                let s = if i < *fade_in {
                    v * (i as f32 / *fade_in as f32).powi(2)
                } else {
                    v
                };
                self.route_sample(s)
            }
            Program::Once { signal, pre, .. } => {
                let mut frame = [0.0, 0.0];
                let prefix = if let Some(t) = &self.timing {
                    if i >= *pre && i - pre < t.signal.len() {
                        frame[t.channel.index()] = t.signal[i - pre];
                    }
                    t.offset()
                } else {
                    0
                };
                let main_start = pre + prefix;
                if i >= main_start && i - main_start < signal.len() {
                    let s = signal[i - main_start];
                    let routed = self.route_sample(s);
                    frame[0] += routed[0];
                    frame[1] += routed[1];
                }
                frame
            }
        }
    }

    fn route_sample(&self, s: f32) -> [f32; 2] {
        match self.output {
            Output::Mono(Channel::Left) => [s, 0.0],
            Output::Mono(Channel::Right) => [0.0, s],
            Output::Both => {
                let g = s * std::f32::consts::FRAC_1_SQRT_2;
                [g, g]
            }
        }
    }
}

/// A running stream: captured mic samples arrive on `capture`; dropping it stops audio.
pub struct Stream {
    pub capture: Receiver<Vec<f32>>,
    finished: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl Stream {
    /// Creates a stream; `stop` is called once on drop.
    pub fn new(
        capture: Receiver<Vec<f32>>,
        finished: Arc<AtomicBool>,
        stop: Box<dyn FnOnce() + Send>,
    ) -> Self {
        Self {
            capture,
            finished,
            error: Arc::new(Mutex::new(None)),
            stop: Some(stop),
        }
    }

    /// Attaches a shared slot where the backend reports asynchronous stream errors.
    #[must_use]
    pub fn with_error(mut self, error: Arc<Mutex<Option<String>>>) -> Self {
        self.error = error;
        self
    }

    /// True when a `Once` program has finished playing.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// A problem reported by the audio backend while the stream was running.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Drains all captured samples received so far.
    #[must_use]
    pub fn drain(&self) -> Vec<f32> {
        let mut out = Vec::new();
        while let Ok(block) = self.capture.try_recv() {
            out.extend(block);
        }
        out
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("finished", &self.is_finished())
            .finish()
    }
}

/// Plays a source and records the mic at 48 kHz.
pub trait AudioBackend: Send {
    /// Starts playing `source` via `route` while capturing from the mic.
    ///
    /// # Errors
    ///
    /// Fails if the streams cannot be created or the mic or sink is missing.
    fn start(&mut self, source: Source, route: Route) -> Result<Stream>;
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn stream_reports_asynchronous_backend_errors() {
        let (_tx, rx) = mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(Mutex::new(None));
        let stream = Stream::new(rx, finished, Box::new(|| {})).with_error(Arc::clone(&slot));
        assert_eq!(stream.error(), None);
        *slot.lock().expect("lock") = Some("playback failed".into());
        assert_eq!(stream.error().as_deref(), Some("playback failed"));
    }

    #[test]
    fn empty_loop_program_produces_silence() {
        let mut src = Source::new(
            Program::Loop {
                signal: Arc::from([] as [f32; 0]),
                fade_in: 100,
            },
            Channel::Left,
        );
        let mut buf = [1.0f32; 8];
        src.fill(&mut buf);
        assert_eq!(buf, [0.0; 8]);
    }
}
