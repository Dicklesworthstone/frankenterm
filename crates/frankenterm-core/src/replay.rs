//! Replay engine for wa session recordings.
//!
//! Reads `.war` recordings written by [`crate::recording`] and plays them back
//! with speed control, pause/resume, and seeking.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::error::RuntimeOperationSource;
use crate::recording::{FrameHeader, FrameType, RecordingFrame, checked_frame_payload_len};
use crate::runtime_async::watch;

// ---------------------------------------------------------------------------
// Frame parsing
// ---------------------------------------------------------------------------

/// Size of the binary frame header (timestamp_ms + type + flags + payload_len).
const FRAME_HEADER_LEN: usize = 14;

const RESIZE_PAYLOAD_LEN: usize = 4;

/// Default keyframe interval (one keyframe every N output frames).
const KEYFRAME_INTERVAL: usize = 50;

/// Maximum size of a `.war` recording accepted by [`Recording::load`].
///
/// Blocks a repo-clone attacker from planting a huge recording that
/// would OOM the process on `ft replay`. 256 MiB comfortably exceeds
/// any realistic recording (typical sessions are single-digit MB).
pub const MAX_RECORDING_BYTES: u64 = 256 * 1024 * 1024;

fn checked_recording_len_against(
    operation: &'static str,
    source_label: &str,
    len: u64,
    max_bytes: u64,
) -> Result<()> {
    if len > max_bytes {
        return Err(replay_backend_error(
            operation,
            format!("{source_label} {len} bytes exceeds max {max_bytes} bytes"),
        ));
    }

    Ok(())
}

fn checked_recording_len(operation: &'static str, source_label: &str, len: u64) -> Result<()> {
    checked_recording_len_against(operation, source_label, len, MAX_RECORDING_BYTES)
}

fn read_recording_to_end_bounded<R: Read>(
    reader: R,
    max_bytes: u64,
    operation: &'static str,
    source_label: &str,
) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut bounded = reader.take(max_bytes.saturating_add(1));
    bounded.read_to_end(&mut data)?;
    let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
    checked_recording_len_against(operation, source_label, len, max_bytes)?;
    Ok(data)
}

fn replay_backend_error(operation: &'static str, source: impl std::fmt::Display) -> crate::Error {
    crate::Error::RuntimeOperation {
        operation,
        source: RuntimeOperationSource::Backend(source.to_string()),
    }
}

fn replay_cancelled_error(operation: &'static str, source: impl std::fmt::Display) -> crate::Error {
    crate::Error::RuntimeOperation {
        operation,
        source: RuntimeOperationSource::Cancelled(source.to_string()),
    }
}

fn replay_watch_channel_closed(operation: &'static str) -> crate::Error {
    crate::Error::RuntimeOperation {
        operation,
        source: RuntimeOperationSource::WatchChannelClosed,
    }
}

/// Parse a single [`RecordingFrame`] from a byte slice starting at `offset`.
///
/// Returns the parsed frame and the offset immediately after it.
fn parse_frame(data: &[u8], offset: usize) -> crate::Result<(RecordingFrame, usize)> {
    let header_end = offset.checked_add(FRAME_HEADER_LEN).ok_or_else(|| {
        replay_backend_error("replay.parse_frame", "frame header offset overflow")
    })?;
    if data.len() < header_end {
        return Err(replay_backend_error(
            "replay.parse_frame",
            "unexpected EOF reading frame header",
        ));
    }

    let ts = u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap()); // ubs:ignore
    let ft_byte = data[offset + 8];
    let flags = data[offset + 9];
    let payload_len =
        u32::from_le_bytes(data[offset + 10..offset + 14].try_into().unwrap()) as usize; // ubs:ignore

    let frame_type = match ft_byte {
        1 => FrameType::Output,
        2 => FrameType::Resize,
        3 => FrameType::Event,
        4 => FrameType::Marker,
        5 => FrameType::Input,
        other => {
            return Err(replay_backend_error(
                "replay.parse_frame",
                format!("unknown frame type byte {other}"),
            ));
        }
    };

    let payload_start = header_end;
    let payload_end = payload_start.checked_add(payload_len).ok_or_else(|| {
        replay_backend_error("replay.parse_frame", "frame payload length overflow")
    })?;
    if data.len() < payload_end {
        return Err(replay_backend_error(
            "replay.parse_frame",
            "unexpected EOF reading frame payload",
        ));
    }

    let frame = RecordingFrame {
        header: FrameHeader {
            timestamp_ms: ts,
            frame_type,
            flags,
            payload_len: payload_len as u32,
        },
        payload: data[payload_start..payload_end].to_vec(),
    };

    Ok((frame, payload_end))
}

// ---------------------------------------------------------------------------
// Recording container
// ---------------------------------------------------------------------------

/// Keyframe entry for fast seeking.
#[derive(Debug, Clone, Copy)]
struct KeyframeEntry {
    /// Index into `Recording::frames`.
    frame_index: usize,
    /// Timestamp of this keyframe (ms since recording start).
    timestamp_ms: u64,
}

/// A loaded recording ready for playback.
#[derive(Debug, Clone)]
pub struct Recording {
    /// All parsed frames, in order.
    pub frames: Vec<RecordingFrame>,
    /// Keyframe index for seeking (built on load).
    keyframes: Vec<KeyframeEntry>,
    /// Total duration in milliseconds (timestamp of last frame).
    pub duration_ms: u64,
}

impl Recording {
    /// Load a recording from the given `.war` file path.
    ///
    /// Rejects files larger than [`MAX_RECORDING_BYTES`] before and during
    /// reading to block repo-clone OOM attacks via hostile `.war` payloads.
    pub fn load(path: &Path) -> Result<Self> {
        let meta = std::fs::metadata(path)?;
        checked_recording_len("replay.load", "recording file", meta.len())?;
        let file = std::fs::File::open(path)?;
        let data = read_recording_to_end_bounded(
            file,
            MAX_RECORDING_BYTES,
            "replay.load",
            "recording file",
        )?;
        Self::from_bytes(&data)
    }

    /// Parse a recording from raw bytes.
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
        checked_recording_len("replay.from_bytes", "recording buffer", len)?;

        let mut frames = Vec::new();
        let mut offset = 0;

        while offset < data.len() {
            let (frame, next_offset) = parse_frame(data, offset)?;
            frames.push(frame);
            offset = next_offset;
        }

        let keyframes = build_keyframe_index(&frames);
        let duration_ms = frames
            .iter()
            .map(|frame| frame.header.timestamp_ms)
            .max()
            .unwrap_or(0);

        Ok(Self {
            frames,
            keyframes,
            duration_ms,
        })
    }
}

/// Build a keyframe index: every `KEYFRAME_INTERVAL`-th output frame.
fn build_keyframe_index(frames: &[RecordingFrame]) -> Vec<KeyframeEntry> {
    let mut keyframes = Vec::new();
    let mut output_count = 0usize;

    for (i, frame) in frames.iter().enumerate() {
        if frame.header.frame_type == FrameType::Output {
            if output_count % KEYFRAME_INTERVAL == 0 {
                keyframes.push(KeyframeEntry {
                    frame_index: i,
                    timestamp_ms: frame.header.timestamp_ms,
                });
            }
            output_count += 1;
        }
    }

    // Always include the very first frame if not already present.
    if keyframes.is_empty() && !frames.is_empty() {
        keyframes.push(KeyframeEntry {
            frame_index: 0,
            timestamp_ms: frames[0].header.timestamp_ms,
        });
    }

    keyframes
}

// ---------------------------------------------------------------------------
// Decoded frame output
// ---------------------------------------------------------------------------

/// A decoded frame payload, ready for output.
#[derive(Debug, Clone)]
pub enum DecodedFrame {
    /// Terminal output bytes.
    Output(Vec<u8>),
    /// Terminal resize (cols, rows).
    Resize { cols: u16, rows: u16 },
    /// Detection event (JSON payload).
    Event(serde_json::Value),
    /// User marker/annotation.
    Marker(String),
    /// Captured input (redacted).
    Input(Vec<u8>),
}

fn decode_resize_payload(payload: &[u8]) -> Result<(u16, u16)> {
    if payload.len() != RESIZE_PAYLOAD_LEN {
        return Err(replay_backend_error(
            "replay.decode_frame",
            format!(
                "resize frame payload length {} invalid; expected {RESIZE_PAYLOAD_LEN} bytes",
                payload.len()
            ),
        ));
    }

    let cols = u16::from_le_bytes(payload[0..2].try_into().unwrap()); // ubs:ignore
    let rows = u16::from_le_bytes(payload[2..4].try_into().unwrap()); // ubs:ignore
    Ok((cols, rows))
}

/// Decode a [`RecordingFrame`] into its semantic representation.
pub fn decode_frame(frame: &RecordingFrame) -> Result<DecodedFrame> {
    frame.check_payload_len_matches()?;
    match frame.header.frame_type {
        FrameType::Output => Ok(DecodedFrame::Output(frame.payload.clone())),
        FrameType::Resize => {
            let (cols, rows) = decode_resize_payload(&frame.payload)?;
            Ok(DecodedFrame::Resize { cols, rows })
        }
        FrameType::Event => {
            let value: serde_json::Value = serde_json::from_slice(&frame.payload)?;
            Ok(DecodedFrame::Event(value))
        }
        FrameType::Marker => {
            let text = String::from_utf8_lossy(&frame.payload).into_owned();
            Ok(DecodedFrame::Marker(text))
        }
        FrameType::Input => Ok(DecodedFrame::Input(frame.payload.clone())),
    }
}

// ---------------------------------------------------------------------------
// Output sink trait
// ---------------------------------------------------------------------------

/// Destination for decoded playback frames.
pub trait OutputSink: Send {
    /// Write terminal output bytes.
    fn write_output(&mut self, bytes: &[u8]) -> Result<()>;

    /// Show a detection event annotation.
    fn show_event(&mut self, event: &serde_json::Value) -> Result<()>;

    /// Show a user marker/annotation.
    fn show_marker(&mut self, text: &str) -> Result<()>;
}

/// A no-op sink that discards output (useful for testing or seeking).
pub struct HeadlessSink;

impl OutputSink for HeadlessSink {
    fn write_output(&mut self, _bytes: &[u8]) -> Result<()> {
        Ok(())
    }
    fn show_event(&mut self, _event: &serde_json::Value) -> Result<()> {
        Ok(())
    }
    fn show_marker(&mut self, _text: &str) -> Result<()> {
        Ok(())
    }
}

/// Sink that writes terminal output to stdout.
///
/// # One-writer rule
///
/// This sink writes directly to stdout/stderr and must NOT be used while
/// the TUI rendering pipeline owns output (`GatePhase::Active` or
/// `GatePhase::InlineActive`). A `debug_assert!` fires if the output gate is
/// suppressed.
pub struct TerminalSink;

impl OutputSink for TerminalSink {
    fn write_output(&mut self, bytes: &[u8]) -> Result<()> {
        #[cfg(any(feature = "tui", feature = "ftui"))]
        debug_assert!(
            !crate::tui::output_gate::is_output_suppressed(),
            "TerminalSink::write_output called while TUI output gate is active"
        );
        use std::io::Write;
        std::io::stdout().write_all(bytes)?;
        std::io::stdout().flush()?;
        Ok(())
    }

    fn show_event(&mut self, event: &serde_json::Value) -> Result<()> {
        #[cfg(any(feature = "tui", feature = "ftui"))]
        debug_assert!(
            !crate::tui::output_gate::is_output_suppressed(),
            "TerminalSink::show_event called while TUI output gate is active"
        );
        eprintln!("[event] {event}");
        Ok(())
    }

    fn show_marker(&mut self, text: &str) -> Result<()> {
        #[cfg(any(feature = "tui", feature = "ftui"))]
        debug_assert!(
            !crate::tui::output_gate::is_output_suppressed(),
            "TerminalSink::show_marker called while TUI output gate is active"
        );
        eprintln!("[marker] {text}");
        Ok(())
    }
}

/// Sink that collects output bytes in memory (for testing).
pub struct CollectorSink {
    pub output: Vec<u8>,
    pub events: Vec<serde_json::Value>,
    pub markers: Vec<String>,
}

impl CollectorSink {
    #[must_use]
    pub fn new() -> Self {
        Self {
            output: Vec::new(),
            events: Vec::new(),
            markers: Vec::new(),
        }
    }
}

impl Default for CollectorSink {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputSink for CollectorSink {
    fn write_output(&mut self, bytes: &[u8]) -> Result<()> {
        self.output.extend_from_slice(bytes);
        Ok(())
    }

    fn show_event(&mut self, event: &serde_json::Value) -> Result<()> {
        self.events.push(event.clone());
        Ok(())
    }

    fn show_marker(&mut self, text: &str) -> Result<()> {
        self.markers.push(text.to_string());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Player
// ---------------------------------------------------------------------------

/// Playback state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlayerState {
    Playing,
    Paused,
    Stopped,
    Finished,
}

/// Current playback position.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackPosition {
    pub frame_index: usize,
    pub timestamp_ms: u64,
}

/// Playback speed multiplier.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackSpeed(f32);

impl PlaybackSpeed {
    pub const HALF: Self = Self(0.5);
    pub const NORMAL: Self = Self(1.0);
    pub const DOUBLE: Self = Self(2.0);
    pub const QUAD: Self = Self(4.0);

    /// Create a custom speed multiplier. Must be > 0.
    pub fn new(speed: f32) -> Result<Self> {
        if speed.is_nan() || speed <= 0.0 {
            return Err(replay_backend_error(
                "replay.playback_speed",
                "playback speed must be > 0",
            ));
        }
        Ok(Self(speed))
    }

    #[must_use]
    pub fn as_f32(self) -> f32 {
        self.0
    }
}

impl Default for PlaybackSpeed {
    fn default() -> Self {
        Self::NORMAL
    }
}

/// Control signal sent to the player via `watch` channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlayerControl {
    /// Continue playing.
    Play,
    /// Pause playback.
    Pause,
    /// Stop (terminate) playback.
    Stop,
    /// Change speed.
    SetSpeed(PlaybackSpeed),
}

/// Session replay player.
pub struct Player {
    recording: Recording,
    position: PlaybackPosition,
    speed: PlaybackSpeed,
    state: PlayerState,
}

impl Player {
    /// Create a new player for the given recording.
    #[must_use]
    pub fn new(recording: Recording) -> Self {
        Self {
            recording,
            position: PlaybackPosition {
                frame_index: 0,
                timestamp_ms: 0,
            },
            speed: PlaybackSpeed::NORMAL,
            state: PlayerState::Stopped,
        }
    }

    /// Current state.
    #[must_use]
    pub fn state(&self) -> PlayerState {
        self.state
    }

    /// Current position.
    #[must_use]
    pub fn position(&self) -> PlaybackPosition {
        self.position
    }

    /// Total frames in the recording.
    #[must_use]
    pub fn total_frames(&self) -> usize {
        self.recording.frames.len()
    }

    /// Recording duration in ms.
    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.recording.duration_ms
    }

    /// Set playback speed.
    pub fn set_speed(&mut self, speed: PlaybackSpeed) {
        self.speed = speed;
    }

    /// Seek to the given timestamp (ms from recording start).
    ///
    /// Replays output frames silently from the nearest keyframe to the target
    /// timestamp so that the output state is correct.
    pub fn seek_to(&mut self, timestamp_ms: u64, sink: &mut dyn OutputSink) -> Result<()> {
        // Find nearest keyframe at or before the target timestamp.
        let keyframe = self
            .recording
            .keyframes
            .iter()
            .rev()
            .find(|kf| kf.timestamp_ms <= timestamp_ms)
            .copied()
            .unwrap_or(KeyframeEntry {
                frame_index: 0,
                timestamp_ms: 0,
            });

        // Replay from keyframe to target (output only, no delays).
        for i in keyframe.frame_index..self.recording.frames.len() {
            let frame = &self.recording.frames[i];
            if frame.header.timestamp_ms > timestamp_ms {
                self.position = PlaybackPosition {
                    frame_index: i,
                    timestamp_ms,
                };
                return Ok(());
            }

            // Silently apply output frames to rebuild terminal state.
            if frame.header.frame_type == FrameType::Output {
                let decoded = decode_frame(frame)?;
                if let DecodedFrame::Output(bytes) = decoded {
                    sink.write_output(&bytes)?;
                }
            }
        }

        // Target is at or beyond the end.
        self.position = PlaybackPosition {
            frame_index: self.recording.frames.len(),
            timestamp_ms: self.recording.duration_ms,
        };
        self.state = PlayerState::Finished;
        Ok(())
    }

    /// Handle a control signal under the caller's cx.
    ///
    /// The Pause branch threads the caller's cx into the wait, so a Pause
    /// that lingers after `play_with_cx`'s parent was cancelled now
    /// exits within one cancel-signal tick instead of requiring an
    /// external Play/Stop control signal to wake it up.
    ///
    /// Return contract: `Ok(true)` means "stop playback" (caller
    /// should return from its play loop). `Ok(false)` means
    /// "continue". `Err(...)` folds both control-channel-closed
    /// and cx-cancellation into `crate::Error::RuntimeOperation`.
    async fn handle_control_with_cx(
        &mut self,
        cx: &crate::cx::Cx,
        ctrl: PlayerControl,
        control_rx: &mut watch::Receiver<PlayerControl>,
    ) -> Result<bool> {
        match ctrl {
            PlayerControl::Stop => {
                self.state = PlayerState::Stopped;
                Ok(true)
            }
            PlayerControl::Pause => {
                self.state = PlayerState::Paused;
                loop {
                    cx.checkpoint().map_err(|err| {
                        replay_cancelled_error(
                            "replay.handle_control",
                            format!("paused-wait cancelled: {err}"),
                        )
                    })?;
                    control_rx
                        .changed(cx)
                        .await
                        .map_err(|_| replay_watch_channel_closed("replay.handle_control"))?;
                    let sig = *control_rx.borrow();
                    match sig {
                        PlayerControl::Play => {
                            self.state = PlayerState::Playing;
                            return Ok(false);
                        }
                        PlayerControl::Stop => {
                            self.state = PlayerState::Stopped;
                            return Ok(true);
                        }
                        PlayerControl::SetSpeed(s) => self.speed = s,
                        PlayerControl::Pause => {}
                    }
                }
            }
            PlayerControl::SetSpeed(s) => {
                self.speed = s;
                Ok(false)
            }
            PlayerControl::Play => Ok(false),
        }
    }

    /// Play the recording from the current position with timing delays.
    ///
    /// A `watch::Receiver<PlayerControl>` is used for external control
    /// (pause, stop, speed change) without polling overhead.
    pub async fn play(
        &mut self,
        sink: &mut dyn OutputSink,
        control_rx: watch::Receiver<PlayerControl>,
    ) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.play_with_cx(&cx, sink, control_rx).await
    }

    /// Play the recording without external controls (convenience wrapper).
    pub async fn play_simple(&mut self, sink: &mut dyn OutputSink) -> Result<()> {
        let cx = crate::cx::Cx::current().unwrap_or_else(crate::cx::for_request);
        self.play_simple_with_cx(&cx, sink).await
    }

    /// Cx-first [`Self::play`] (ft-xbnl0.2.3). Threads caller
    /// `&Cx` through the per-frame loop via `cx.checkpoint()`
    /// before the inter-frame sleep and through
    /// [`crate::runtime_async::sleep_with_cx`] for the sleep
    /// itself. A pre-cancelled cx returns before emitting any
    /// frames; a mid-playback cancel exits between frames,
    /// leaving the player's `position` at the last-emitted
    /// frame index so the caller can resume replay on a fresh
    /// cx.
    ///
    /// The external control channel (`control_rx`) continues to
    /// work — cx cancellation takes precedence over control
    /// signals (a Stop/Pause control that arrives during a
    /// sleep is still respected because both `check_control`
    /// and the cx checkpoint fire on every loop iteration).
    pub async fn play_with_cx(
        &mut self,
        cx: &crate::cx::Cx,
        sink: &mut dyn OutputSink,
        mut control_rx: watch::Receiver<PlayerControl>,
    ) -> Result<()> {
        cx.checkpoint().map_err(|err| {
            replay_cancelled_error("replay.play", format!("cancelled pre-start: {err}"))
        })?;

        self.state = PlayerState::Playing;

        while self.position.frame_index < self.recording.frames.len() {
            cx.checkpoint().map_err(|err| {
                replay_cancelled_error(
                    "replay.play",
                    format!(
                        "cancelled at frame_index={} (timestamp_ms={}): {err}",
                        self.position.frame_index, self.position.timestamp_ms
                    ),
                )
            })?;

            if let Some(ctrl) = check_control(&mut control_rx) {
                if self
                    .handle_control_with_cx(cx, ctrl, &mut control_rx)
                    .await?
                {
                    return Ok(());
                }
            }

            let frame_ts = self.recording.frames[self.position.frame_index]
                .header
                .timestamp_ms;

            if frame_ts > self.position.timestamp_ms {
                let raw_delay_ms = frame_ts - self.position.timestamp_ms;
                let scaled_delay = (raw_delay_ms as f64) / (self.speed.as_f32() as f64);
                if scaled_delay > 0.5 {
                    // Cx-first sleep: cancellation unblocks this
                    // await immediately rather than waiting for
                    // the full scaled_delay.
                    let _ = crate::runtime_async::sleep_with_cx(
                        cx,
                        Duration::from_micros((scaled_delay * 1000.0).round() as u64),
                    )
                    .await;
                }

                if let Some(ctrl) = check_control(&mut control_rx) {
                    if self
                        .handle_control_with_cx(cx, ctrl, &mut control_rx)
                        .await?
                    {
                        return Ok(());
                    }
                }
            }

            let decoded = decode_frame(&self.recording.frames[self.position.frame_index])?;
            output_decoded(sink, &decoded)?;

            self.position = PlaybackPosition {
                frame_index: self.position.frame_index + 1,
                timestamp_ms: frame_ts,
            };
        }

        self.state = PlayerState::Finished;
        Ok(())
    }

    /// Cx-first [`Self::play_simple`] (ft-xbnl0.2.3). Pure
    /// delegate to [`Self::play_with_cx`] with an
    /// unsubscribed-sender control channel.
    pub async fn play_simple_with_cx(
        &mut self,
        cx: &crate::cx::Cx,
        sink: &mut dyn OutputSink,
    ) -> Result<()> {
        let (_tx, rx) = watch::channel(PlayerControl::Play);
        self.play_with_cx(cx, sink, rx).await
    }
}

/// Poll the control channel for the latest signal (non-blocking).
#[allow(clippy::needless_pass_by_ref_mut)] // &mut required by the update-taking watch path
fn check_control(rx: &mut watch::Receiver<PlayerControl>) -> Option<PlayerControl> {
    {
        if rx.has_changed() {
            Some(rx.borrow_and_clone())
        } else {
            None
        }
    }
}

/// Route a decoded frame to the appropriate sink method.
fn output_decoded(sink: &mut dyn OutputSink, decoded: &DecodedFrame) -> Result<()> {
    match decoded {
        DecodedFrame::Output(bytes) => sink.write_output(bytes),
        DecodedFrame::Resize { .. } => Ok(()), // resize handled by caller
        DecodedFrame::Event(event) => sink.show_event(event),
        DecodedFrame::Marker(text) => sink.show_marker(text),
        DecodedFrame::Input(_) => Ok(()), // input frames are informational
    }
}

// ---------------------------------------------------------------------------
// Recording Export: Asciinema V2 cast + standalone HTML
// ---------------------------------------------------------------------------

/// Options for exporting a recording.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Terminal columns (for cast header).
    pub cols: u16,
    /// Terminal rows (for cast header).
    pub rows: u16,
    /// Apply secret redaction to output frames.
    pub redact: bool,
    /// Additional regex patterns to redact (beyond built-in secrets).
    pub extra_redact_patterns: Vec<String>,
    /// Title for the recording (used in cast header and HTML).
    pub title: Option<String>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            redact: true,
            extra_redact_patterns: Vec::new(),
            title: None,
        }
    }
}

/// Export format for recordings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    /// Asciinema V2 cast format (.cast)
    Asciinema,
    /// Self-contained HTML player (.html)
    Html,
}

struct RecordingExportRedactor<'a> {
    redactor: &'a crate::policy::Redactor,
    extra_patterns: Vec<regex::Regex>,
}

impl<'a> RecordingExportRedactor<'a> {
    fn new(redactor: &'a crate::policy::Redactor, extra: &[String]) -> Result<Self> {
        let mut extra_patterns = Vec::with_capacity(extra.len());
        for (index, pattern) in extra.iter().enumerate() {
            let regex = regex::Regex::new(pattern).map_err(|_| {
                // A redaction expression can contain the literal secret.
                // Regex diagnostics echo it, so expose only the failing index.
                replay_backend_error(
                    "replay.redact_recording",
                    format!("Invalid extra redaction pattern at index {index}"),
                )
            })?;
            extra_patterns.push(regex);
        }
        Ok(Self {
            redactor,
            extra_patterns,
        })
    }

    fn redact_patterns(&self, text: &str) -> String {
        self.redactor
            .redact_bounded_with_extra(text, MAX_RECORDING_BYTES as usize, &self.extra_patterns)
            .unwrap_or_else(|| crate::redactor::REDACTED_MARKER.to_owned())
    }

    fn contains_secret(&self, text: &str) -> bool {
        self.redactor.contains_secrets(text) || self.extra_patterns.iter().any(|p| p.is_match(text))
    }

    fn secret_behind_invisible_control(&self, text: &str) -> bool {
        if text.is_ascii() && !text.bytes().any(|b| b.is_ascii_control()) {
            return false;
        }
        let visible = crate::output::terminal_text_without_invisible_controls(text);
        visible != crate::output::strip_ansi(text) && self.contains_secret(&visible)
    }

    fn redact_title(&self, text: &str) -> String {
        if self.secret_behind_invisible_control(text) {
            return crate::redactor::REDACTED_MARKER.to_owned();
        }
        let normalized = crate::output::normalize_terminal_text_for_redaction(text);
        self.redact_patterns(&normalized)
    }

    fn redact_frame(&self, text: &str) -> String {
        if self.secret_behind_invisible_control(text) {
            return crate::redactor::REDACTED_MARKER.to_owned();
        }
        let normalized = crate::output::normalize_terminal_text_for_redaction(text);
        let redacted = self.redact_patterns(&normalized);
        if redacted != normalized || crate::output::strip_ansi(text) != normalized {
            // Rendering controls can split a secret. Preserve styling only
            // when it cannot reconstruct protected text after export.
            redacted
        } else {
            self.redact_patterns(text)
        }
    }
}

/// Map matched UTF-8 source bytes back to their frames. For the initial text,
/// per-frame masking already handles matches entirely within one frame.
fn mark_joined_matches(
    policy: &RecordingExportRedactor<'_>,
    text: &str,
    ends: &[(usize, usize)],
    masked: &mut [bool],
    cross_only: bool,
) -> bool {
    let Some(spans) = policy.redactor.bounded_spans_with_extra(
        text,
        MAX_RECORDING_BYTES as usize,
        65_536,
        &policy.extra_patterns,
    ) else {
        return false;
    };
    for (_, start, end) in spans {
        if start >= end {
            continue;
        }
        let first = ends.partition_point(|&(_, frame_end)| frame_end <= start);
        let last = ends.partition_point(|&(_, frame_end)| frame_end < end);
        if !cross_only || first < last {
            for &(index, _) in &ends[first..=last] {
                masked[index] = true;
            }
        }
    }
    true
}

fn inspect_joined_output(
    frames: &[RecordingFrame],
    masked: &mut [bool],
    cross_only: bool,
    policy: &RecordingExportRedactor<'_>,
) -> Result<()> {
    let mut text = String::new();
    let mut ends = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        if frame.header.frame_type == FrameType::Output && !frame.payload.is_empty() {
            let piece = String::from_utf8_lossy(&frame.payload);
            checked_recording_len(
                "replay.redact_recording",
                "joined output",
                (text.len() as u64).saturating_add(piece.len() as u64),
            )?;
            text.push_str(&piece);
            ends.push((index, text.len()));
        }
    }
    if ends.len() < 2 {
        return Ok(());
    }
    let mut mapped = mark_joined_matches(policy, &text, &ends, masked, cross_only);
    for project in [
        crate::output::normalize_terminal_text_for_redaction as fn(&str) -> String,
        crate::output::terminal_text_without_invisible_controls,
    ] {
        if !mapped || (text.is_ascii() && !text.bytes().any(|b| b.is_ascii_control())) {
            break;
        }
        let normalized = project(&text);
        if normalized != text && policy.contains_secret(&normalized) {
            let mut separately = String::new();
            let mut normalized_ends = Vec::with_capacity(ends.len());
            let mut start = 0;
            for &(index, end) in &ends {
                let piece = project(&text[start..end]);
                if !piece.is_empty() {
                    separately.push_str(&piece);
                    normalized_ends.push((index, separately.len()));
                }
                start = end;
            }
            // An escape sequence can itself span frames. In that case there
            // may be no trustworthy mapping back to individual frame ranges.
            mapped = separately == normalized
                && mark_joined_matches(policy, &normalized, &normalized_ends, masked, cross_only);
        }
    }
    if !mapped {
        for (index, _) in ends {
            masked[index] = true;
        }
    }
    Ok(())
}

/// Redact text-bearing export frames, including annotations rendered by the
/// cast/HTML player. Resize and detection frames retain their binary encoding.
fn redact_recording(
    recording: &Recording,
    redactor: &RecordingExportRedactor<'_>,
) -> Result<Recording> {
    let mut new_frames = Vec::with_capacity(recording.frames.len());
    let mut retained_bytes = 0_u64;
    for frame in &recording.frames {
        let redacted_frame = match frame.header.frame_type {
            FrameType::Output | FrameType::Input | FrameType::Marker => {
                let text = String::from_utf8_lossy(&frame.payload);
                let payload = redactor.redact_frame(&text).into_bytes();
                let payload_len =
                    checked_frame_payload_len("redacted replay export", payload.len())?;
                RecordingFrame {
                    header: FrameHeader {
                        payload_len,
                        ..frame.header
                    },
                    payload,
                }
            }
            _ => frame.clone(),
        };
        retained_bytes = retained_bytes.saturating_add(redacted_frame.payload.len() as u64);
        checked_recording_len(
            "replay.redact_recording",
            "redacted transcript",
            retained_bytes,
        )?;
        new_frames.push(redacted_frame);
    }
    let mut masked = vec![false; new_frames.len()];
    // Check the original before a partial in-frame match can hide the rest
    // of a credential, and the emitted text after independent substitutions.
    inspect_joined_output(&recording.frames, &mut masked, true, redactor)?;
    inspect_joined_output(&new_frames, &mut masked, false, redactor)?;
    for (frame, mask) in new_frames.iter_mut().zip(masked) {
        if mask {
            retained_bytes = retained_bytes
                .saturating_sub(frame.payload.len() as u64)
                .saturating_add(crate::redactor::REDACTED_MARKER.len() as u64);
            checked_recording_len(
                "replay.redact_recording",
                "redacted transcript",
                retained_bytes,
            )?;
            frame.payload = crate::redactor::REDACTED_MARKER.as_bytes().to_vec();
            frame.header.payload_len =
                checked_frame_payload_len("redacted replay export", frame.payload.len())?;
        }
    }

    Ok(Recording {
        duration_ms: recording.duration_ms,
        frames: new_frames,
        keyframes: Vec::new(), // keyframes not needed for export
    })
}

/// Export a recording to Asciinema V2 cast format.
///
/// The V2 format is newline-delimited JSON:
/// - Line 1: header object `{"version": 2, "width": N, "height": N, ...}`
/// - Subsequent lines: event arrays `[time, "o", "data"]`
///
/// See <https://docs.asciinema.org/manual/asciicast/v2/> for the specification.
pub fn export_asciinema<W: std::io::Write>(
    recording: &Recording,
    opts: &ExportOptions,
    writer: &mut W,
) -> Result<usize> {
    export_asciinema_with_redactor(recording, opts, &crate::policy::Redactor::new(), writer)
}

/// Export a cast using the caller's workspace redaction policy.
///
/// The explicit `opts.redact = false` option preserves raw retained evidence,
/// including titles and markers. Otherwise custom patterns augment the built-in
/// catalog, and export-only patterns use the configured replacement marker.
pub fn export_asciinema_with_redactor<W: std::io::Write>(
    recording: &Recording,
    opts: &ExportOptions,
    redactor: &crate::policy::Redactor,
    writer: &mut W,
) -> Result<usize> {
    let redaction = if opts.redact {
        Some(RecordingExportRedactor::new(
            redactor,
            &opts.extra_redact_patterns,
        )?)
    } else {
        None
    };
    export_asciinema_with_policy(recording, opts, redaction.as_ref(), writer)
}

fn export_asciinema_with_policy<W: std::io::Write>(
    recording: &Recording,
    opts: &ExportOptions,
    redaction: Option<&RecordingExportRedactor<'_>>,
    writer: &mut W,
) -> Result<usize> {
    let source = if let Some(redactor) = redaction {
        redact_recording(recording, redactor)?
    } else {
        recording.clone()
    };

    // Determine terminal size from resize frames or defaults
    let (cols, rows) = find_terminal_size(&source, opts.cols, opts.rows);

    // Write header
    let mut header = serde_json::Map::new();
    header.insert("version".into(), serde_json::Value::Number(2.into()));
    header.insert("width".into(), serde_json::Value::Number(cols.into()));
    header.insert("height".into(), serde_json::Value::Number(rows.into()));
    if let Some(ref title) = opts.title {
        let title = redaction.map_or_else(|| title.clone(), |policy| policy.redact_title(title));
        header.insert("title".into(), serde_json::Value::String(title));
    }
    if source.duration_ms > 0 {
        let duration_secs = source.duration_ms as f64 / 1000.0;
        header.insert(
            "duration".into(),
            serde_json::Value::Number(
                serde_json::Number::from_f64(duration_secs)
                    .unwrap_or_else(|| serde_json::Number::from(0)),
            ),
        );
    }
    let header_json = serde_json::to_string(&header).map_err(|e| {
        replay_backend_error(
            "replay.export_asciinema",
            format!("Failed to serialize cast header: {e}"),
        )
    })?;
    writeln!(writer, "{header_json}").map_err(|e| {
        replay_backend_error(
            "replay.export_asciinema",
            format!("Failed to write cast header: {e}"),
        )
    })?;

    // Write events
    let base_ts = source
        .frames
        .first()
        .map(|f| f.header.timestamp_ms)
        .unwrap_or(0);
    let mut event_count = 0usize;

    for frame in &source.frames {
        let rel_secs = (frame.header.timestamp_ms.saturating_sub(base_ts)) as f64 / 1000.0;

        match frame.header.frame_type {
            FrameType::Output => {
                let text = String::from_utf8_lossy(&frame.payload);
                let event = serde_json::json!([rel_secs, "o", text]);
                let line = serde_json::to_string(&event).map_err(|e| {
                    replay_backend_error(
                        "replay.export_asciinema",
                        format!("Failed to serialize cast event: {e}"),
                    )
                })?;
                writeln!(writer, "{line}").map_err(|e| {
                    replay_backend_error(
                        "replay.export_asciinema",
                        format!("Failed to write cast event: {e}"),
                    )
                })?;
                event_count += 1;
            }
            FrameType::Resize => {
                let (c, r) = decode_resize_payload(&frame.payload).map_err(|err| {
                    replay_backend_error(
                        "replay.export_asciinema",
                        format!("Invalid resize frame payload: {err}"),
                    )
                })?;
                let event = serde_json::json!([rel_secs, "r", format!("{c}x{r}")]);
                let line = serde_json::to_string(&event).map_err(|e| {
                    replay_backend_error(
                        "replay.export_asciinema",
                        format!("Failed to serialize cast event: {e}"),
                    )
                })?;
                writeln!(writer, "{line}").map_err(|e| {
                    replay_backend_error(
                        "replay.export_asciinema",
                        format!("Failed to write cast event: {e}"),
                    )
                })?;
                event_count += 1;
            }
            FrameType::Marker => {
                // Emit markers as comments (non-standard but harmless)
                let text = String::from_utf8_lossy(&frame.payload);
                let event = serde_json::json!([rel_secs, "m", text]);
                let line = serde_json::to_string(&event).map_err(|e| {
                    replay_backend_error(
                        "replay.export_asciinema",
                        format!("Failed to serialize cast event: {e}"),
                    )
                })?;
                writeln!(writer, "{line}").map_err(|e| {
                    replay_backend_error(
                        "replay.export_asciinema",
                        format!("Failed to write cast event: {e}"),
                    )
                })?;
                event_count += 1;
            }
            _ => {} // Skip Input and Event frames in cast export
        }
    }

    Ok(event_count)
}

/// Export a recording as a self-contained HTML page with an embedded player.
///
/// The HTML includes:
/// - Inline asciinema-player CSS/JS (loaded from CDN link)
/// - The cast data embedded as a `<script>` block
/// - Speed control, pause/seek/play
pub fn export_html<W: std::io::Write>(
    recording: &Recording,
    opts: &ExportOptions,
    writer: &mut W,
) -> Result<usize> {
    export_html_with_redactor(recording, opts, &crate::policy::Redactor::new(), writer)
}

/// Export an HTML player using the caller's workspace redaction policy.
/// The title, annotations, and embedded cast share the same policy.
pub fn export_html_with_redactor<W: std::io::Write>(
    recording: &Recording,
    opts: &ExportOptions,
    redactor: &crate::policy::Redactor,
    writer: &mut W,
) -> Result<usize> {
    let redaction = if opts.redact {
        Some(RecordingExportRedactor::new(
            redactor,
            &opts.extra_redact_patterns,
        )?)
    } else {
        None
    };
    let mut cast_buf = Vec::new();
    let event_count =
        export_asciinema_with_policy(recording, opts, redaction.as_ref(), &mut cast_buf)?;
    let cast_data = String::from_utf8_lossy(&cast_buf);

    let title = opts.title.as_deref().unwrap_or("ft Session Recording");
    let title = redaction
        .as_ref()
        .map_or_else(|| title.to_string(), |policy| policy.redact_title(title));
    // Redaction does not change resize frames; avoid cloning and redacting
    // the whole recording a second time just to obtain terminal dimensions.
    let (cols, rows) = find_terminal_size(recording, opts.cols, opts.rows);

    // Emit self-contained HTML
    write!(
        writer,
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>{title}</title>
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/asciinema-player@3.8.2/dist/bundle/asciinema-player.css">
<style>
  body {{
    margin: 0;
    padding: 20px;
    background: #1a1a2e;
    color: #e0e0e0;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif;
    display: flex;
    flex-direction: column;
    align-items: center;
    min-height: 100vh;
  }}
  h1 {{
    font-size: 1.4em;
    margin-bottom: 16px;
    color: #e0e0e0;
  }}
  .info {{
    font-size: 0.85em;
    color: #888;
    margin-bottom: 12px;
  }}
  #player-container {{
    max-width: 100%;
    overflow-x: auto;
  }}
  .footer {{
    margin-top: 16px;
    font-size: 0.75em;
    color: #666;
  }}
</style>
</head>
<body>
<h1>{title}</h1>
<div class="info">{cols}x{rows} &middot; {event_count} events</div>
<div id="player-container"></div>
<div class="footer">Exported by ft (FrankenTerm)</div>

<script id="cast-data" type="application/x-asciicast">{cast_data}</script>

<script src="https://cdn.jsdelivr.net/npm/asciinema-player@3.8.2/dist/bundle/asciinema-player.min.js"></script>
<script>
(function() {{
  var castText = document.getElementById('cast-data').textContent;
  var blob = new Blob([castText], {{ type: 'text/plain' }});
  var url = URL.createObjectURL(blob);
  AsciinemaPlayer.create(url, document.getElementById('player-container'), {{
    cols: {cols},
    rows: {rows},
    autoPlay: false,
    speed: 1,
    idleTimeLimit: 2,
    theme: 'monokai',
    fit: 'width'
  }});
}})();
</script>
</body>
</html>
"#,
        title = html_escape(&title),
        cols = cols,
        rows = rows,
        event_count = event_count,
        cast_data = html_escape(&cast_data),
    )
    .map_err(|e| replay_backend_error("replay.export_html", format!("Failed to write HTML: {e}")))?;

    Ok(event_count)
}

/// Find terminal size from resize frames, falling back to defaults.
fn find_terminal_size(recording: &Recording, default_cols: u16, default_rows: u16) -> (u16, u16) {
    for frame in &recording.frames {
        if frame.header.frame_type == FrameType::Resize {
            let Ok((cols, rows)) = decode_resize_payload(&frame.payload) else {
                continue;
            };
            if cols > 0 && rows > 0 {
                return (cols, rows);
            }
        }
    }
    (default_cols, default_rows)
}

/// Summary information about a recording.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RecordingInfo {
    pub duration_ms: u64,
    pub frame_count: usize,
    pub output_frames: usize,
    pub event_frames: usize,
    pub resize_frames: usize,
    pub marker_frames: usize,
    pub input_frames: usize,
    pub total_bytes: usize,
    pub terminal_cols: u16,
    pub terminal_rows: u16,
}

impl Recording {
    /// Compute summary information about this recording.
    #[must_use]
    pub fn info(&self) -> RecordingInfo {
        let mut output_frames = 0usize;
        let mut event_frames = 0usize;
        let mut resize_frames = 0usize;
        let mut marker_frames = 0usize;
        let mut input_frames = 0usize;
        let mut total_bytes = 0usize;

        for frame in &self.frames {
            total_bytes += frame.payload.len();
            match frame.header.frame_type {
                FrameType::Output => output_frames += 1,
                FrameType::Resize => resize_frames += 1,
                FrameType::Event => event_frames += 1,
                FrameType::Marker => marker_frames += 1,
                FrameType::Input => input_frames += 1,
            }
        }

        let (cols, rows) = find_terminal_size(self, 80, 24);

        RecordingInfo {
            duration_ms: self.duration_ms,
            frame_count: self.frames.len(),
            output_frames,
            event_frames,
            resize_frames,
            marker_frames,
            input_frames,
            total_bytes,
            terminal_cols: cols,
            terminal_rows: rows,
        }
    }
}

/// Parse a duration string like "1m30s", "90s", "2m", or raw milliseconds "5000".
///
/// Returns duration in milliseconds.
pub fn parse_duration_ms(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(replay_backend_error(
            "replay.parse_duration",
            "Invalid duration: empty input",
        ));
    }

    // Raw integer input is milliseconds. If it is all digits but too large,
    // reject it instead of falling through and treating it as seconds.
    if s.chars().all(|ch| ch.is_ascii_digit()) {
        return s.parse::<u64>().map_err(|_| {
            replay_backend_error(
                "replay.parse_duration",
                format!("Duration milliseconds out of range: '{s}'"),
            )
        });
    }

    let mut total_ms: u64 = 0;
    let mut num_buf = String::new();

    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num_buf.push(ch);
        } else {
            let component_ms = duration_component_ms(&num_buf, ch, s)?;
            match ch {
                'h' | 'm' | 's' => {
                    total_ms = total_ms.checked_add(component_ms).ok_or_else(|| {
                        replay_backend_error(
                            "replay.parse_duration",
                            format!("Duration total out of range: '{s}'"),
                        )
                    })?;
                    num_buf.clear();
                }
                _ => {
                    return Err(replay_backend_error(
                        "replay.parse_duration",
                        format!("Unknown duration unit '{ch}' in '{s}'"),
                    ));
                }
            }
        }
    }

    // Trailing number without unit → treat as seconds
    if !num_buf.is_empty() {
        let component_ms = duration_component_ms(&num_buf, 's', s)?;
        total_ms = total_ms.checked_add(component_ms).ok_or_else(|| {
            replay_backend_error(
                "replay.parse_duration",
                format!("Duration total out of range: '{s}'"),
            )
        })?;
    }

    Ok(total_ms)
}

fn duration_component_ms(component: &str, unit: char, original: &str) -> Result<u64> {
    let value: f64 = component.parse().map_err(|_| {
        replay_backend_error(
            "replay.parse_duration",
            format!("Invalid duration component: '{component}'"),
        )
    })?;
    let factor = match unit {
        'h' => 3_600_000.0,
        'm' => 60_000.0,
        's' => 1_000.0,
        _ => {
            return Err(replay_backend_error(
                "replay.parse_duration",
                format!("Unknown duration unit '{unit}' in '{original}'"),
            ));
        }
    };
    let scaled = value * factor;
    if !value.is_finite() || !scaled.is_finite() || scaled < 0.0 || scaled > u64::MAX as f64 {
        return Err(replay_backend_error(
            "replay.parse_duration",
            format!("Duration component out of range: '{component}{unit}' in '{original}'"),
        ));
    }

    Ok(scaled.round() as u64)
}

/// Minimal HTML escaping for embedding in HTML attributes and text content.
fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::recording::{FrameHeader, FrameType, RecordingFrame};
    use serde_json::json;
    use std::future::Future;

    /// Build a test recording from frame specs: (timestamp_ms, frame_type, payload).
    fn build_recording(specs: &[(u64, FrameType, Vec<u8>)]) -> Vec<u8> {
        let mut data = Vec::new();
        for (ts, ft, payload) in specs {
            let frame = RecordingFrame {
                header: FrameHeader {
                    timestamp_ms: *ts,
                    frame_type: *ft,
                    flags: 0,
                    payload_len: payload.len() as u32,
                },
                payload: payload.clone(),
            };
            data.extend(frame.encode());
        }
        data
    }

    fn fake_openai_key() -> String {
        let mut key = String::from("s");
        key.push('k');
        key.push_str("-proj-abcdefghijklmnop1234567890");
        key
    }

    fn fake_anthropic_key() -> String {
        let mut key = String::from("s");
        key.push('k');
        key.push_str("-ant-test-abc123def456");
        key
    }

    fn run_async_test<F>(future: F)
    where
        F: Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build replay test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        crate::runtime_async::test_support::finish_test_runtime(runtime, result);
    }

    #[test]
    fn replay_backend_error_uses_runtime_operation() {
        let err = replay_backend_error("replay.test", "backend detail");

        match err {
            crate::Error::RuntimeOperation { operation, source } => {
                assert_eq!(operation, "replay.test");
                assert_eq!(
                    source,
                    crate::error::RuntimeOperationSource::Backend("backend detail".to_string())
                );
            }
            other => panic!("expected RuntimeOperation, got {other:?}"),
        }
    }

    #[test]
    fn replay_cancelled_error_uses_runtime_operation() {
        let err = replay_cancelled_error("replay.test", "cancel detail");

        match err {
            crate::Error::RuntimeOperation { operation, source } => {
                assert_eq!(operation, "replay.test");
                assert_eq!(
                    source,
                    crate::error::RuntimeOperationSource::Cancelled("cancel detail".to_string())
                );
            }
            other => panic!("expected RuntimeOperation, got {other:?}"),
        }
    }

    #[test]
    fn parse_single_frame() {
        let payload = b"hello".to_vec();
        let data = build_recording(&[(100, FrameType::Output, payload.clone())]);

        let (frame, next) = parse_frame(&data, 0).unwrap();
        assert_eq!(frame.header.timestamp_ms, 100);
        assert_eq!(frame.header.frame_type, FrameType::Output);
        assert_eq!(frame.payload, payload);
        assert_eq!(next, data.len());
    }

    #[test]
    fn parse_multiple_frames() {
        let data = build_recording(&[
            (0, FrameType::Output, b"first".to_vec()),
            (50, FrameType::Output, b"second".to_vec()),
            (100, FrameType::Event, b"{}".to_vec()),
        ]);

        let recording = Recording::from_bytes(&data).unwrap();
        assert_eq!(recording.frames.len(), 3);
        assert_eq!(recording.duration_ms, 100);
    }

    #[test]
    fn recording_duration_uses_max_timestamp_for_nonmonotonic_input() {
        let data = build_recording(&[
            (300, FrameType::Output, b"late".to_vec()),
            (100, FrameType::Output, b"early".to_vec()),
        ]);

        let recording = Recording::from_bytes(&data).unwrap();

        assert_eq!(recording.frames.len(), 2);
        assert_eq!(
            recording.duration_ms, 300,
            "duration must describe the full timeline even if a malformed input regresses"
        );
    }

    #[test]
    fn parse_empty_recording() {
        let recording = Recording::from_bytes(&[]).unwrap();
        assert!(recording.frames.is_empty());
        assert_eq!(recording.duration_ms, 0);
    }

    #[test]
    fn recording_load_reader_rechecks_bound_after_metadata_window() {
        let bytes = vec![0u8; 17];
        let err = read_recording_to_end_bounded(
            std::io::Cursor::new(bytes),
            16,
            "replay.load",
            "recording stream",
        )
        .expect_err("reader must reject bytes beyond the replay load cap");
        let message = err.to_string();
        assert!(
            message.contains("recording stream 17 bytes exceeds max 16 bytes"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn parse_frame_truncated_header() {
        let result = parse_frame(&[0u8; 10], 0);
        assert!(result.is_err());
    }

    #[test]
    fn parse_frame_truncated_payload() {
        // Header says payload is 100 bytes but data ends after header.
        let mut data = vec![0u8; FRAME_HEADER_LEN];
        data[8] = FrameType::Output as u8; // frame_type
        data[10..14].copy_from_slice(&100u32.to_le_bytes()); // payload_len = 100
        let result = parse_frame(&data, 0);
        assert!(result.is_err());
    }

    #[test]
    fn parse_frame_rejects_header_offset_overflow() {
        let err = parse_frame(&[], usize::MAX - (FRAME_HEADER_LEN / 2))
            .expect_err("overflowing header offset must fail without panicking");
        assert!(
            err.to_string().contains("frame header offset overflow"),
            "overflowing header offset should be explicit, got: {err}"
        );
    }

    #[test]
    fn decode_output_frame() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Output,
                flags: 0,
                payload_len: 5,
            },
            payload: b"hello".to_vec(),
        };
        let decoded = decode_frame(&frame).unwrap();
        assert!(matches!(decoded, DecodedFrame::Output(ref b) if b == b"hello"));
    }

    #[test]
    fn decode_frame_rejects_declared_payload_len_mismatch() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Output,
                flags: 0,
                payload_len: 100,
            },
            payload: b"hello".to_vec(),
        };
        let err = decode_frame(&frame)
            .expect_err("semantic replay decoder must reject malformed frame lengths");
        let message = err.to_string();
        assert!(
            message.contains("payload_len=100") && message.contains("payload.len()=5"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn decode_resize_frame() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&80u16.to_le_bytes());
        payload.extend_from_slice(&24u16.to_le_bytes());
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Resize,
                flags: 0,
                payload_len: payload.len() as u32,
            },
            payload,
        };
        let decoded = decode_frame(&frame).unwrap();
        assert!(matches!(
            decoded,
            DecodedFrame::Resize { cols: 80, rows: 24 }
        ));
    }

    #[test]
    fn decode_event_frame() {
        let event = json!({"rule_id": "test.rule"});
        let payload = serde_json::to_vec(&event).unwrap();
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Event,
                flags: 0,
                payload_len: payload.len() as u32,
            },
            payload,
        };
        let decoded = decode_frame(&frame).unwrap();
        let event = match decoded {
            DecodedFrame::Event(v) => v,
            _ => serde_json::Value::Null,
        };
        assert_eq!(event["rule_id"], "test.rule");
    }

    #[test]
    fn decode_marker_frame() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Marker,
                flags: 0,
                payload_len: 4,
            },
            payload: b"note".to_vec(),
        };
        let decoded = decode_frame(&frame).unwrap();
        assert!(matches!(decoded, DecodedFrame::Marker(ref s) if s == "note"));
    }

    #[test]
    fn collector_sink_collects_output() {
        let mut sink = CollectorSink::new();
        sink.write_output(b"abc").unwrap();
        sink.write_output(b"def").unwrap();
        sink.show_event(&json!({"x": 1})).unwrap();
        sink.show_marker("mark").unwrap();

        assert_eq!(sink.output, b"abcdef");
        assert_eq!(sink.events.len(), 1);
        assert_eq!(sink.markers, vec!["mark"]);
    }

    #[test]
    fn keyframe_index_built() {
        // Build 120 output frames; expect keyframes at 0, 50, 100.
        let specs: Vec<_> = (0..120)
            .map(|i| (i as u64 * 10, FrameType::Output, vec![b'x']))
            .collect();
        let data = build_recording(&specs);
        let recording = Recording::from_bytes(&data).unwrap();

        assert_eq!(recording.keyframes.len(), 3);
        assert_eq!(recording.keyframes[0].frame_index, 0);
        assert_eq!(recording.keyframes[1].frame_index, 50);
        assert_eq!(recording.keyframes[2].frame_index, 100);
    }

    #[test]
    fn keyframe_index_single_frame() {
        let data = build_recording(&[(0, FrameType::Output, b"x".to_vec())]);
        let recording = Recording::from_bytes(&data).unwrap();
        assert_eq!(recording.keyframes.len(), 1);
        assert_eq!(recording.keyframes[0].frame_index, 0);
    }

    #[test]
    fn seek_to_beginning() {
        let data = build_recording(&[
            (0, FrameType::Output, b"first".to_vec()),
            (100, FrameType::Output, b"second".to_vec()),
        ]);
        let recording = Recording::from_bytes(&data).unwrap();
        let mut player = Player::new(recording);
        let mut sink = HeadlessSink;

        player.seek_to(0, &mut sink).unwrap();
        // Position should be at the first frame whose timestamp > 0,
        // after having replayed the frame at timestamp 0.
        assert_eq!(player.position().frame_index, 1);
    }

    #[test]
    fn seek_to_middle() {
        let specs: Vec<_> = (0..10)
            .map(|i| (i * 100, FrameType::Output, format!("frame{i}").into_bytes()))
            .collect();
        let data = build_recording(&specs);
        let recording = Recording::from_bytes(&data).unwrap();
        let mut player = Player::new(recording);
        let mut sink = CollectorSink::new();

        player.seek_to(450, &mut sink).unwrap();
        assert_eq!(player.position().frame_index, 5);
        // Frames 0-4 (timestamps 0, 100, 200, 300, 400) should have been replayed.
        assert!(!sink.output.is_empty());
    }

    #[test]
    fn seek_beyond_end() {
        let data = build_recording(&[(0, FrameType::Output, b"only".to_vec())]);
        let recording = Recording::from_bytes(&data).unwrap();
        let mut player = Player::new(recording);
        let mut sink = HeadlessSink;

        player.seek_to(99999, &mut sink).unwrap();
        assert_eq!(player.state(), PlayerState::Finished);
    }

    #[test]
    fn playback_speed_validation() {
        assert!(PlaybackSpeed::new(0.0).is_err());
        assert!(PlaybackSpeed::new(-1.0).is_err());
        assert!(PlaybackSpeed::new(f32::NAN).is_err());
        assert!(PlaybackSpeed::new(0.1).is_ok());
    }

    #[test]
    fn play_simple_all_frames() {
        run_async_test(async {
            let data = build_recording(&[
                (0, FrameType::Output, b"A".to_vec()),
                (10, FrameType::Output, b"B".to_vec()),
                (20, FrameType::Marker, b"done".to_vec()),
            ]);
            let recording = Recording::from_bytes(&data).unwrap();
            let mut player = Player::new(recording);
            player.set_speed(PlaybackSpeed::QUAD); // fast
            let mut sink = CollectorSink::new();

            player.play_simple(&mut sink).await.unwrap();

            assert_eq!(player.state(), PlayerState::Finished);
            assert_eq!(sink.output, b"AB");
            assert_eq!(sink.markers, vec!["done"]);
        });
    }

    /// ft-xbnl0.2.3 Cx-first: `play_simple_with_cx` must match
    /// the legacy `play_simple` — same final state, same emitted
    /// output, same markers.
    #[test]
    fn play_simple_with_cx_matches_legacy() {
        run_async_test(async {
            let data = build_recording(&[
                (0, FrameType::Output, b"A".to_vec()),
                (10, FrameType::Output, b"B".to_vec()),
                (20, FrameType::Marker, b"done".to_vec()),
            ]);
            let recording = Recording::from_bytes(&data).unwrap();
            let mut player = Player::new(recording);
            player.set_speed(PlaybackSpeed::QUAD);
            let mut sink = CollectorSink::new();
            let cx = crate::cx::for_request();

            player.play_simple_with_cx(&cx, &mut sink).await.unwrap();

            assert_eq!(player.state(), PlayerState::Finished);
            assert_eq!(sink.output, b"AB");
            assert_eq!(sink.markers, vec!["done"]);
        });
    }

    #[test]
    fn play_with_stop_control() {
        run_async_test(async {
            // Send stop before play starts to deterministically test the pre-loop
            // control-check path. (Spawned-task timing is unreliable with
            // crate::runtime_async::time::pause() on a single-threaded runtime.)
            let data = build_recording(&[
                (0, FrameType::Output, b"A".to_vec()),
                (5000, FrameType::Output, b"B".to_vec()),
                (10000, FrameType::Output, b"C".to_vec()),
            ]);
            let recording = Recording::from_bytes(&data).unwrap();
            let mut player = Player::new(recording);

            let (tx, rx) = watch::channel(PlayerControl::Play);
            let mut sink = CollectorSink::new();

            // Send stop before play — the very first check_control sees it.
            let _ = tx.send(PlayerControl::Stop);

            player.play(&mut sink, rx).await.unwrap();
            assert_eq!(player.state(), PlayerState::Stopped);
            // Stop arrived before any frames were output.
            assert!(sink.output.is_empty());
        });
    }

    #[test]
    fn play_with_events_and_markers() {
        run_async_test(async {
            let event_payload = serde_json::to_vec(&json!({"rule": "test"})).unwrap();
            let data = build_recording(&[
                (0, FrameType::Output, b"text".to_vec()),
                (50, FrameType::Event, event_payload),
                (100, FrameType::Marker, b"annotation".to_vec()),
                (150, FrameType::Output, b"more".to_vec()),
            ]);
            let recording = Recording::from_bytes(&data).unwrap();
            let mut player = Player::new(recording);
            player.set_speed(PlaybackSpeed::QUAD);
            let mut sink = CollectorSink::new();

            player.play_simple(&mut sink).await.unwrap();

            assert_eq!(sink.output, b"textmore");
            assert_eq!(sink.events.len(), 1);
            assert_eq!(sink.events[0]["rule"], "test");
            assert_eq!(sink.markers, vec!["annotation"]);
        });
    }

    #[test]
    fn recording_roundtrip() {
        // Frames written by Recorder can be parsed by Recording.
        let specs = vec![
            (0u64, FrameType::Output, b"hello world".to_vec()),
            (42, FrameType::Resize, {
                let mut p = Vec::new();
                p.extend_from_slice(&120u16.to_le_bytes());
                p.extend_from_slice(&40u16.to_le_bytes());
                p
            }),
            (
                100,
                FrameType::Event,
                serde_json::to_vec(&json!({"id": 1})).unwrap(),
            ),
            (200, FrameType::Marker, b"checkpoint".to_vec()),
            (300, FrameType::Input, b"ls -la\n".to_vec()),
        ];
        let data = build_recording(&specs);
        let recording = Recording::from_bytes(&data).unwrap();

        assert_eq!(recording.frames.len(), 5);
        assert_eq!(recording.duration_ms, 300);

        // Verify each frame type decodes correctly.
        let d0 = decode_frame(&recording.frames[0]).unwrap();
        assert!(matches!(d0, DecodedFrame::Output(ref b) if b == b"hello world"));

        let d1 = decode_frame(&recording.frames[1]).unwrap();
        assert!(matches!(
            d1,
            DecodedFrame::Resize {
                cols: 120,
                rows: 40
            }
        ));

        let d2 = decode_frame(&recording.frames[2]).unwrap();
        let event = match d2 {
            DecodedFrame::Event(v) => v,
            _ => serde_json::Value::Null,
        };
        assert_eq!(event["id"], 1);

        let d3 = decode_frame(&recording.frames[3]).unwrap();
        assert!(matches!(d3, DecodedFrame::Marker(ref s) if s == "checkpoint"));

        let d4 = decode_frame(&recording.frames[4]).unwrap();
        assert!(matches!(d4, DecodedFrame::Input(ref b) if b == b"ls -la\n"));
    }

    // =========================================================================
    // Export Tests
    // =========================================================================

    fn build_test_recording_with_resize() -> Recording {
        let data = build_recording(&[
            (0, FrameType::Resize, {
                let mut p = Vec::new();
                p.extend_from_slice(&120u16.to_le_bytes());
                p.extend_from_slice(&40u16.to_le_bytes());
                p
            }),
            (100, FrameType::Output, b"$ hello world\r\n".to_vec()),
            (200, FrameType::Output, b"output line 2\r\n".to_vec()),
            (300, FrameType::Marker, b"checkpoint-1".to_vec()),
            (500, FrameType::Output, b"done\r\n".to_vec()),
        ]);
        Recording::from_bytes(&data).unwrap()
    }

    #[test]
    fn export_asciinema_header_and_events() {
        let rec = build_test_recording_with_resize();
        let opts = ExportOptions {
            redact: false,
            ..Default::default()
        };
        let mut buf = Vec::new();
        let count = export_asciinema(&rec, &opts, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = output.lines().collect();

        // Header line
        let header: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 120);
        assert_eq!(header["height"], 40);

        // Should have: 1 resize + 3 output + 1 marker = 5 events
        assert_eq!(count, 5);
        assert_eq!(lines.len(), 6); // header + 5 events

        // First event is a resize
        let ev1: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(ev1[1], "r");
        assert_eq!(ev1[2], "120x40");

        // Second event is output
        let ev2: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(ev2[1], "o");
        assert!(ev2[2].as_str().unwrap().contains("hello world"));

        // Marker event
        let ev4: serde_json::Value = serde_json::from_str(lines[4]).unwrap();
        assert_eq!(ev4[1], "m");
        assert!(ev4[2].as_str().unwrap().contains("checkpoint"));
    }

    #[test]
    fn export_asciinema_with_title() {
        let rec = build_test_recording_with_resize();
        let opts = ExportOptions {
            title: Some("Test Session".to_string()),
            redact: false,
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_asciinema(&rec, &opts, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();
        let header: serde_json::Value =
            serde_json::from_str(output.lines().next().unwrap()).unwrap();
        assert_eq!(header["title"], "Test Session");
    }

    #[test]
    fn export_asciinema_timing_relative() {
        let data = build_recording(&[
            (1000, FrameType::Output, b"first".to_vec()),
            (2500, FrameType::Output, b"second".to_vec()),
        ]);
        let rec = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            redact: false,
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_asciinema(&rec, &opts, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = output.lines().collect();

        let ev1: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        let ev2: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
        // First event at 0.0s (relative), second at 1.5s
        assert!((ev1[0].as_f64().unwrap() - 0.0).abs() < 0.001);
        assert!((ev2[0].as_f64().unwrap() - 1.5).abs() < 0.001);
    }

    #[test]
    fn export_asciinema_redaction() {
        let key = fake_openai_key();
        let data =
            build_recording(&[(0, FrameType::Output, format!("key={key} done").into_bytes())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            redact: true,
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_asciinema(&rec, &opts, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("[REDACTED]"));
        assert!(!output.contains(&key));
    }

    #[test]
    fn export_asciinema_extra_redact_patterns() {
        let data = build_recording(&[(0, FrameType::Output, b"value=fixture-123 ok".to_vec())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            redact: true,
            extra_redact_patterns: vec!["fixture-\\d+".to_string()],
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_asciinema(&rec, &opts, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("[REDACTED]"));
        assert!(!output.contains("fixture-123"));
    }

    #[test]
    fn export_html_self_contained() {
        let rec = build_test_recording_with_resize();
        let opts = ExportOptions {
            title: Some("Demo".to_string()),
            redact: false,
            ..Default::default()
        };
        let mut buf = Vec::new();
        let count = export_html(&rec, &opts, &mut buf).unwrap();
        let html = String::from_utf8(buf).unwrap();

        assert!(count > 0);
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("asciinema-player"));
        assert!(html.contains("Demo"));
        assert!(html.contains("120x40"));
        // Cast data should be embedded
        assert!(html.contains("cast-data"));
        assert!(html.contains("hello world"));
    }

    #[test]
    fn export_html_redacts_secrets() {
        let key = fake_anthropic_key();
        let data =
            build_recording(&[(0, FrameType::Output, format!("value={key} ok").into_bytes())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            redact: true,
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_html(&rec, &opts, &mut buf).unwrap();
        let html = String::from_utf8(buf).unwrap();
        assert!(!html.contains(&key));
        assert!(html.contains("[REDACTED]"));
    }

    #[test]
    fn configured_recording_exports_redact_custom_secrets_titles_and_markers() {
        let mut config = crate::config::RedactionConfig::default();
        config.patterns = vec!["ORBITCANARY[0-9]{6}".to_string()];
        config.placeholder = "<workspace-secret>".to_string();
        let redactor = config.build_redactor().expect("configured redactor");
        let custom = "ORBITCANARY867530";
        assert_eq!(crate::policy::Redactor::new().redact(custom), custom);
        let data = build_recording(&[
            (
                0,
                FrameType::Output,
                b"ORBIT\x1b[31mCANARY867530\nAKIAIOSFODNN7EXAMPLE".to_vec(),
            ),
            (100, FrameType::Marker, custom.as_bytes().to_vec()),
            (200, FrameType::Output, b"fixture-123".to_vec()),
            (
                300,
                FrameType::Output,
                b"safe \x1b[32mgreen\x1b[0m".to_vec(),
            ),
        ]);
        let rec = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            title: Some(custom.to_string()),
            extra_redact_patterns: vec!["fixture-[0-9]+".to_string()],
            ..Default::default()
        };
        let mut cast = Vec::new();
        assert_eq!(
            export_asciinema_with_redactor(&rec, &opts, &redactor, &mut cast).unwrap(),
            4
        );
        let cast = String::from_utf8(cast).unwrap();
        let lines: Vec<serde_json::Value> = cast
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["title"], "<workspace-secret>");
        assert_eq!(lines[1][2], "<workspace-secret>\n<workspace-secret>");
        assert_eq!(lines[2][1], "m");
        assert_eq!(lines[2][2], "<workspace-secret>");
        assert_eq!(lines[3][2], "<workspace-secret>");
        assert_eq!(lines[4][2], "safe \x1b[32mgreen\x1b[0m");
        assert!(!cast.contains("ORBIT"));
        assert!(!cast.contains("fixture-123"));

        let mut html = Vec::new();
        export_html_with_redactor(&rec, &opts, &redactor, &mut html).unwrap();
        let html = String::from_utf8(html).unwrap();
        assert!(!html.contains("ORBIT"));
        assert!(!html.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!html.contains("fixture-123"));
        assert!(html.contains("<title>&lt;workspace-secret&gt;</title>"));

        let raw_opts = ExportOptions {
            redact: false,
            ..opts
        };
        let mut raw = Vec::new();
        export_asciinema_with_redactor(&rec, &raw_opts, &redactor, &mut raw).unwrap();
        let raw = String::from_utf8(raw).unwrap();
        let raw_lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(raw_lines[0]["title"], custom);
        assert_eq!(
            raw_lines[1][2],
            "ORBIT\x1b[31mCANARY867530\nAKIAIOSFODNN7EXAMPLE"
        );
        assert_eq!(raw_lines[2][2], custom);
        assert_eq!(raw_lines[3][2], "fixture-123");
    }

    #[test]
    fn exported_cast_and_html_mask_split_output_and_preserve_unrelated_frames() {
        let data = build_recording(&[
            (0, FrameType::Output, b"public start ".to_vec()),
            (1, FrameType::Output, "prefix 密".as_bytes().to_vec()),
            (2, FrameType::Marker, b"public annotation".to_vec()),
            (
                3,
                FrameType::Output,
                "\x1b[31m鍵 suffix ".as_bytes().to_vec(),
            ),
            (4, FrameType::Output, b"partial WORKKEY-12".to_vec()),
            (5, FrameType::Output, b"345 hidden continuation ".to_vec()),
            (6, FrameType::Output, b"public end".to_vec()),
        ]);
        let recording = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            extra_redact_patterns: vec!["密鍵".to_string(), "WORKKEY-[0-9]+".to_string()],
            ..Default::default()
        };
        let mut cast = Vec::new();
        export_asciinema(&recording, &opts, &mut cast).unwrap();
        let mut html = Vec::new();
        export_html(&recording, &opts, &mut html).unwrap();
        for output in [cast, html] {
            let text = String::from_utf8(output).unwrap();
            assert!(text.contains("public start") && text.contains("public end"));
            assert!(text.contains("public annotation"));
            assert!(!text.contains("prefix") && !text.contains("suffix"));
            assert!(!text.contains('密') && !text.contains('鍵'));
            assert!(!text.contains("hidden continuation"));
        }
    }

    #[test]
    fn invisible_unicode_cannot_expose_a_title_marker_or_split_playback_secret() {
        let bytes = build_recording(&[
            (0, FrameType::Output, "独立 テキスト ".as_bytes().into()),
            (1, FrameType::Output, "token: INV\u{200b}".as_bytes().into()),
            (2, FrameType::Marker, "INV\u{200e}ISIBLE".as_bytes().into()),
            (3, FrameType::Output, b"ISIBLE end".to_vec()),
        ]);
        let rec = Recording::from_bytes(&bytes).unwrap();
        let opts = ExportOptions {
            title: Some("INV\u{200b}ISIBLE".into()),
            extra_redact_patterns: vec!["INVISIBLE".into()],
            ..Default::default()
        };
        let mut cast = Vec::new();
        export_asciinema(&rec, &opts, &mut cast).unwrap();
        let mut html = Vec::new();
        export_html(&rec, &opts, &mut html).unwrap();
        for bytes in [cast, html] {
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.contains("独立 テキスト"));
            assert!(!text.contains("INV") && !text.contains("ISIBLE"));
        }
    }

    #[test]
    fn recording_export_invalid_pattern_diagnostic_omits_literal_secret() {
        let rec = Recording::from_bytes(&[]).unwrap();
        let opts = ExportOptions {
            extra_redact_patterns: vec!["ORBITCANARY867530(".to_string()],
            ..Default::default()
        };
        let mut output = Vec::new();
        let error = export_asciinema(&rec, &opts, &mut output).unwrap_err();
        assert!(error.to_string().contains("index 0"));
        assert!(!error.to_string().contains("ORBIT"));
        assert!(
            output.is_empty(),
            "invalid policy must fail before emitting a header"
        );
    }

    #[test]
    fn export_empty_recording() {
        let rec = Recording::from_bytes(&[]).unwrap();
        let opts = ExportOptions::default();

        let mut cast_buf = Vec::new();
        let count = export_asciinema(&rec, &opts, &mut cast_buf).unwrap();
        assert_eq!(count, 0);
        let output = String::from_utf8(cast_buf).unwrap();
        // Should still have a header
        assert!(output.lines().count() >= 1);

        let mut html_buf = Vec::new();
        let html_count = export_html(&rec, &opts, &mut html_buf).unwrap();
        assert_eq!(html_count, 0);
    }

    #[test]
    fn export_no_redact_preserves_secrets() {
        let key = fake_openai_key();
        let data = build_recording(&[(0, FrameType::Output, key.as_bytes().to_vec())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            redact: false,
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_asciinema(&rec, &opts, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains(&key));
    }

    #[test]
    fn find_terminal_size_from_resize_frame() {
        let rec = build_test_recording_with_resize();
        let (cols, rows) = find_terminal_size(&rec, 80, 24);
        assert_eq!(cols, 120);
        assert_eq!(rows, 40);
    }

    #[test]
    fn find_terminal_size_uses_defaults() {
        let data = build_recording(&[(0, FrameType::Output, b"hi".to_vec())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let (cols, rows) = find_terminal_size(&rec, 80, 24);
        assert_eq!(cols, 80);
        assert_eq!(rows, 24);
    }

    #[test]
    fn html_escape_special_chars() {
        assert_eq!(html_escape("<script>"), "&lt;script&gt;");
        assert_eq!(html_escape("a&b"), "a&amp;b");
        assert_eq!(html_escape("\"hello\""), "&quot;hello&quot;");
    }

    #[test]
    fn parse_duration_ms_raw_ms() {
        assert_eq!(parse_duration_ms("5000").unwrap(), 5000);
        assert_eq!(parse_duration_ms("0").unwrap(), 0);
    }

    #[test]
    fn parse_duration_ms_rejects_empty_input() {
        let err = parse_duration_ms("   ").unwrap_err();
        assert!(
            err.to_string().contains("empty input"),
            "empty duration should be rejected, got: {err}"
        );
    }

    #[test]
    fn parse_duration_ms_rejects_raw_millisecond_overflow() {
        let max_ms = u64::MAX;
        let too_large = format!("{max_ms}0");
        let err = parse_duration_ms(&too_large).unwrap_err();
        assert!(
            err.to_string().contains("out of range"),
            "raw millisecond overflow should be rejected, got: {err}"
        );
    }

    #[test]
    fn parse_duration_ms_seconds() {
        assert_eq!(parse_duration_ms("90s").unwrap(), 90_000);
        assert_eq!(parse_duration_ms("1.5s").unwrap(), 1_500);
    }

    #[test]
    fn parse_duration_ms_minutes() {
        assert_eq!(parse_duration_ms("2m").unwrap(), 120_000);
        assert_eq!(parse_duration_ms("1m30s").unwrap(), 90_000);
    }

    #[test]
    fn parse_duration_ms_hours() {
        assert_eq!(parse_duration_ms("1h").unwrap(), 3_600_000);
        assert_eq!(parse_duration_ms("1h30m").unwrap(), 5_400_000);
    }

    #[test]
    fn parse_duration_ms_trailing_bare_number_as_seconds() {
        // "90" without unit is raw ms (parsed first), but "1m30" treats 30 as seconds
        assert_eq!(parse_duration_ms("1m30").unwrap(), 90_000);
    }

    #[test]
    fn parse_duration_ms_rejects_component_overflow() {
        let err = parse_duration_ms("18446744073709551615s").unwrap_err();
        assert!(
            err.to_string().contains("out of range"),
            "duration component overflow should be rejected, got: {err}"
        );
    }

    #[test]
    fn parse_duration_ms_rejects_total_overflow() {
        let err = parse_duration_ms("9223372036854776s9223372036854776s").unwrap_err();
        assert!(
            err.to_string().contains("out of range"),
            "duration total overflow should be rejected, got: {err}"
        );
    }

    // -----------------------------------------------------------------------
    // wa-z0e.6: Recording tests — format, roundtrip, playback, fuzz
    // -----------------------------------------------------------------------

    #[test]
    fn recording_info_counts_frame_types() {
        let data = build_recording(&[
            (0, FrameType::Output, b"a".to_vec()),
            (10, FrameType::Output, b"b".to_vec()),
            (20, FrameType::Event, b"{}".to_vec()),
            (30, FrameType::Marker, b"m".to_vec()),
            (40, FrameType::Input, b"x".to_vec()),
            (50, FrameType::Resize, {
                let mut p = Vec::new();
                p.extend_from_slice(&80u16.to_le_bytes());
                p.extend_from_slice(&24u16.to_le_bytes());
                p
            }),
        ]);
        let rec = Recording::from_bytes(&data).unwrap();
        let info = rec.info();

        assert_eq!(info.frame_count, 6);
        assert_eq!(info.output_frames, 2);
        assert_eq!(info.event_frames, 1);
        assert_eq!(info.marker_frames, 1);
        assert_eq!(info.input_frames, 1);
        assert_eq!(info.resize_frames, 1);
        assert_eq!(info.duration_ms, 50);
        assert_eq!(info.terminal_cols, 80);
        assert_eq!(info.terminal_rows, 24);
    }

    #[test]
    fn recording_info_empty() {
        let rec = Recording::from_bytes(&[]).unwrap();
        let info = rec.info();

        assert_eq!(info.frame_count, 0);
        assert_eq!(info.duration_ms, 0);
        assert_eq!(info.total_bytes, 0);
        // Defaults when no resize frame present
        assert_eq!(info.terminal_cols, 80);
        assert_eq!(info.terminal_rows, 24);
    }

    #[test]
    fn recording_info_total_bytes() {
        let data = build_recording(&[
            (0, FrameType::Output, b"hello".to_vec()),   // 5 bytes
            (10, FrameType::Output, b"world!".to_vec()), // 6 bytes
        ]);
        let rec = Recording::from_bytes(&data).unwrap();
        assert_eq!(rec.info().total_bytes, 11);
    }

    #[test]
    fn recording_load_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.war");
        let data = build_recording(&[
            (0, FrameType::Output, b"file test".to_vec()),
            (100, FrameType::Marker, b"end".to_vec()),
        ]);
        std::fs::write(&path, &data).unwrap();

        let rec = Recording::load(&path).unwrap();
        assert_eq!(rec.frames.len(), 2);
        assert_eq!(rec.duration_ms, 100);
    }

    #[test]
    fn recording_load_nonexistent_file_errors() {
        let result = Recording::load(std::path::Path::new("/tmp/nonexistent_wa_test.war"));
        assert!(result.is_err());
    }

    #[test]
    fn recording_load_rejects_oversized_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.war");
        let mut f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_RECORDING_BYTES + 1).unwrap();
        f.write_all(&[0u8]).unwrap();
        drop(f);

        let err = Recording::load(&path).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("exceeds max"),
            "oversize load should reject before read, got: {msg}"
        );
    }

    #[test]
    fn recording_from_bytes_uses_same_oversize_cap_as_file_load() {
        let err = checked_recording_len(
            "replay.from_bytes",
            "recording buffer",
            MAX_RECORDING_BYTES + 1,
        )
        .unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("recording buffer") && msg.contains("exceeds max"),
            "oversize buffer should reject before parse, got: {msg}"
        );
    }

    #[test]
    fn fuzz_invalid_frame_type_byte() {
        // Valid header length but invalid frame type byte (0)
        let mut data = vec![0u8; 14];
        data[8] = 0; // invalid frame type
        let result = Recording::from_bytes(&data);
        assert!(result.is_err());
    }

    #[test]
    fn fuzz_frame_type_byte_255() {
        let mut data = vec![0u8; 14];
        data[8] = 255; // invalid frame type
        let result = Recording::from_bytes(&data);
        assert!(result.is_err());
    }

    #[test]
    fn fuzz_valid_header_huge_payload_len() {
        // Header says payload is u32::MAX bytes but only 14 bytes of header present
        let mut data = vec![0u8; 14];
        data[8] = FrameType::Output as u8;
        data[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        let result = Recording::from_bytes(&data);
        assert!(result.is_err());
    }

    #[test]
    fn fuzz_single_byte_input() {
        // Should not panic
        let result = Recording::from_bytes(&[0x42]);
        assert!(result.is_err());
    }

    #[test]
    fn fuzz_all_zeros() {
        // 14 zero bytes = valid header size but frame_type 0 is invalid
        let result = Recording::from_bytes(&[0u8; 14]);
        assert!(result.is_err());
    }

    #[test]
    fn fuzz_random_noise_does_not_panic() {
        // Various garbage inputs that must not panic
        let inputs: Vec<&[u8]> = vec![
            &[],
            &[0xFF],
            &[0xFF; 13],
            &[0xFF; 14],
            &[0xFF; 100],
            b"NOT_A_RECORDING_FORMAT",
        ];
        for input in inputs {
            let _ = Recording::from_bytes(input);
        }
    }

    #[test]
    fn fuzz_partial_second_frame() {
        // First frame valid, second frame truncated
        let mut data = build_recording(&[(0, FrameType::Output, b"ok".to_vec())]);
        // Append partial header for second frame
        data.extend_from_slice(&[0u8; 10]);
        let result = Recording::from_bytes(&data);
        assert!(result.is_err());
    }

    #[test]
    fn decode_input_frame() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Input,
                flags: 0,
                payload_len: 3,
            },
            payload: b"ls\n".to_vec(),
        };
        let decoded = decode_frame(&frame).unwrap();
        assert!(matches!(decoded, DecodedFrame::Input(ref b) if b == b"ls\n"));
    }

    #[test]
    fn decode_resize_too_short_payload() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Resize,
                flags: 0,
                payload_len: 2, // Too short — need 4 bytes for cols+rows
            },
            payload: vec![0, 0],
        };
        let result = decode_frame(&frame);
        assert!(result.is_err());
    }

    #[test]
    fn decode_resize_rejects_trailing_payload_bytes() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Resize,
                flags: 0,
                payload_len: 5,
            },
            payload: vec![80, 0, 24, 0, 99],
        };
        let err = decode_frame(&frame).expect_err("resize payload with trailing bytes must fail");
        let message = err.to_string();
        assert!(
            message.contains("expected 4 bytes"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn decode_event_invalid_json() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Event,
                flags: 0,
                payload_len: 3,
            },
            payload: b"???".to_vec(),
        };
        let result = decode_frame(&frame);
        assert!(result.is_err());
    }

    #[test]
    fn seek_to_exact_frame_boundary() {
        let specs: Vec<_> = (0..5)
            .map(|i| (i * 100, FrameType::Output, format!("f{i}").into_bytes()))
            .collect();
        let data = build_recording(&specs);
        let recording = Recording::from_bytes(&data).unwrap();
        let mut player = Player::new(recording);
        let mut sink = CollectorSink::new();

        // Seek to exactly timestamp 200 → should land after frame at 200
        player.seek_to(200, &mut sink).unwrap();
        assert_eq!(player.position().frame_index, 3); // frames 0,1,2 replayed
    }

    #[test]
    fn seek_in_recording_with_mixed_frame_types() {
        let event_payload = serde_json::to_vec(&json!({"x": 1})).unwrap();
        let data = build_recording(&[
            (0, FrameType::Output, b"start".to_vec()),
            (50, FrameType::Event, event_payload),
            (100, FrameType::Marker, b"mid".to_vec()),
            (150, FrameType::Output, b"end".to_vec()),
        ]);
        let recording = Recording::from_bytes(&data).unwrap();
        let mut player = Player::new(recording);
        let mut sink = CollectorSink::new();

        player.seek_to(120, &mut sink).unwrap();
        // Should skip past frames 0,1,2 (timestamps 0,50,100)
        assert_eq!(player.position().frame_index, 3);
        // seek_to only replays Output frames silently — events/markers are skipped
        assert_eq!(sink.output, b"start");
        assert_eq!(sink.events.len(), 0);
        assert!(sink.markers.is_empty());
    }

    #[test]
    fn player_initial_state() {
        let data = build_recording(&[(0, FrameType::Output, b"x".to_vec())]);
        let recording = Recording::from_bytes(&data).unwrap();
        let player = Player::new(recording);

        assert_eq!(player.state(), PlayerState::Stopped);
        assert_eq!(player.position().frame_index, 0);
        assert_eq!(player.position().timestamp_ms, 0);
        assert_eq!(player.total_frames(), 1);
        assert_eq!(player.duration_ms(), 0);
    }

    #[test]
    fn play_empty_recording_finishes_immediately() {
        run_async_test(async {
            let recording = Recording::from_bytes(&[]).unwrap();
            let mut player = Player::new(recording);
            let mut sink = HeadlessSink;

            player.play_simple(&mut sink).await.unwrap();
            assert_eq!(player.state(), PlayerState::Finished);
        });
    }

    #[test]
    fn recording_large_payload() {
        let large = vec![b'Z'; 100_000];
        let data = build_recording(&[(0, FrameType::Output, large.clone())]);
        let rec = Recording::from_bytes(&data).unwrap();
        assert_eq!(rec.frames.len(), 1);
        assert_eq!(rec.frames[0].payload, large);
    }

    #[test]
    fn recording_preserves_frame_ordering() {
        // Non-monotonic timestamps should still be preserved
        let data = build_recording(&[
            (100, FrameType::Output, b"late".to_vec()),
            (50, FrameType::Output, b"early".to_vec()),
            (200, FrameType::Output, b"last".to_vec()),
        ]);
        let rec = Recording::from_bytes(&data).unwrap();
        assert_eq!(rec.frames.len(), 3);
        assert_eq!(rec.frames[0].header.timestamp_ms, 100);
        assert_eq!(rec.frames[1].header.timestamp_ms, 50);
        assert_eq!(rec.frames[2].header.timestamp_ms, 200);
    }

    #[test]
    fn recording_flags_preserved() {
        let frame = RecordingFrame {
            header: FrameHeader {
                timestamp_ms: 0,
                frame_type: FrameType::Output,
                flags: 0b0000_0001,
                payload_len: 3,
            },
            payload: b"gap".to_vec(),
        };
        let data = frame.encode();
        let rec = Recording::from_bytes(&data).unwrap();
        assert_eq!(rec.frames[0].header.flags, 1);
    }

    #[test]
    fn export_asciinema_skips_input_and_event_frames() {
        let data = build_recording(&[
            (0, FrameType::Output, b"$ ".to_vec()),
            (100, FrameType::Input, b"ls\n".to_vec()),
            (200, FrameType::Event, b"{}".to_vec()),
        ]);
        let rec = Recording::from_bytes(&data).unwrap();
        let opts = ExportOptions {
            redact: false,
            ..Default::default()
        };
        let mut buf = Vec::new();
        let count = export_asciinema(&rec, &opts, &mut buf).unwrap();
        // Only Output frames are exported; Input and Event are skipped
        assert_eq!(count, 1);
        let output = String::from_utf8(buf).unwrap();
        assert_eq!(output.lines().count(), 2); // header + 1 output event
    }

    #[test]
    fn play_simple_records_correct_final_position() {
        run_async_test(async {
            let data = build_recording(&[
                (0, FrameType::Output, b"a".to_vec()),
                (100, FrameType::Output, b"b".to_vec()),
                (500, FrameType::Output, b"c".to_vec()),
            ]);
            let recording = Recording::from_bytes(&data).unwrap();
            let mut player = Player::new(recording);
            player.set_speed(PlaybackSpeed::QUAD);
            let mut sink = CollectorSink::new();

            player.play_simple(&mut sink).await.unwrap();

            assert_eq!(player.position().frame_index, 3);
            assert_eq!(sink.output, b"abc");
        });
    }

    // =========================================================================
    // Batch: DarkBadger wa-1u90p.7.1 — trait & edge coverage
    // =========================================================================

    // --- PlayerState ---

    #[test]
    fn player_state_debug_clone_copy() {
        let s = PlayerState::Playing;
        let c = s; // Copy
        let cl = s;
        assert_eq!(s, c);
        assert_eq!(s, cl);
        let dbg = format!("{:?}", s);
        assert!(dbg.contains("Playing"));
    }

    #[test]
    fn player_state_eq_all_variants() {
        assert_eq!(PlayerState::Playing, PlayerState::Playing);
        assert_eq!(PlayerState::Paused, PlayerState::Paused);
        assert_eq!(PlayerState::Stopped, PlayerState::Stopped);
        assert_eq!(PlayerState::Finished, PlayerState::Finished);
        assert_ne!(PlayerState::Playing, PlayerState::Paused);
        assert_ne!(PlayerState::Stopped, PlayerState::Finished);
    }

    #[test]
    fn player_state_serde_all_variants() {
        let variants = [
            PlayerState::Playing,
            PlayerState::Paused,
            PlayerState::Stopped,
            PlayerState::Finished,
        ];
        for v in &variants {
            let json = serde_json::to_string(v).unwrap();
            let parsed: PlayerState = serde_json::from_str(&json).unwrap();
            assert_eq!(&parsed, v);
        }
    }

    // --- PlaybackPosition ---

    #[test]
    fn playback_position_debug_clone_copy() {
        let p = PlaybackPosition {
            frame_index: 42,
            timestamp_ms: 1000,
        };
        let c = p; // Copy
        let cl = p;
        assert_eq!(c.frame_index, 42);
        assert_eq!(cl.timestamp_ms, 1000);
        let dbg = format!("{:?}", p);
        assert!(dbg.contains("PlaybackPosition"));
    }

    // --- PlaybackSpeed ---

    #[test]
    fn playback_speed_debug_clone_copy() {
        let s = PlaybackSpeed::NORMAL;
        let c = s; // Copy
        let cl = s;
        assert_eq!(s, c);
        assert_eq!(s, cl);
        let dbg = format!("{:?}", s);
        assert!(dbg.contains("PlaybackSpeed"));
    }

    #[test]
    fn playback_speed_const_values() {
        assert_eq!(PlaybackSpeed::HALF.as_f32(), 0.5);
        assert_eq!(PlaybackSpeed::NORMAL.as_f32(), 1.0);
        assert_eq!(PlaybackSpeed::DOUBLE.as_f32(), 2.0);
        assert_eq!(PlaybackSpeed::QUAD.as_f32(), 4.0);
    }

    #[test]
    fn playback_speed_default_is_normal() {
        assert_eq!(PlaybackSpeed::default(), PlaybackSpeed::NORMAL);
    }

    #[test]
    fn playback_speed_new_zero_errors() {
        assert!(PlaybackSpeed::new(0.0).is_err());
        assert!(PlaybackSpeed::new(-1.0).is_err());
        assert!(PlaybackSpeed::new(f32::NAN).is_err());
    }

    #[test]
    fn playback_speed_new_positive_ok() {
        let s = PlaybackSpeed::new(3.5).unwrap();
        assert_eq!(s.as_f32(), 3.5);
    }

    // --- PlayerControl ---

    #[test]
    fn player_control_debug_clone_copy() {
        let c = PlayerControl::Play;
        let b = c; // Copy
        let d = c;
        assert_eq!(c, b);
        assert_eq!(c, d);
        let dbg = format!("{:?}", c);
        assert!(dbg.contains("Play"));
    }

    #[test]
    fn player_control_eq_all_variants() {
        assert_eq!(PlayerControl::Play, PlayerControl::Play);
        assert_eq!(PlayerControl::Pause, PlayerControl::Pause);
        assert_eq!(PlayerControl::Stop, PlayerControl::Stop);
        assert_eq!(
            PlayerControl::SetSpeed(PlaybackSpeed::DOUBLE),
            PlayerControl::SetSpeed(PlaybackSpeed::DOUBLE)
        );
        assert_ne!(PlayerControl::Play, PlayerControl::Pause);
    }

    // --- DecodedFrame ---

    #[test]
    fn decoded_frame_debug_clone_all_variants() {
        let variants: Vec<DecodedFrame> = vec![
            DecodedFrame::Output(b"hello".to_vec()),
            DecodedFrame::Resize { cols: 80, rows: 24 },
            DecodedFrame::Event(serde_json::json!({"key": "val"})),
            DecodedFrame::Marker("test".to_string()),
            DecodedFrame::Input(b"input".to_vec()),
        ];
        for v in &variants {
            let cloned = v.clone();
            let dbg = format!("{:?}", cloned);
            assert_ne!(dbg, "");
        }
    }

    // --- ExportFormat ---

    #[test]
    fn export_format_debug_clone_copy_eq() {
        let f = ExportFormat::Asciinema;
        let c = f; // Copy
        let cl = f;
        assert_eq!(f, c);
        assert_eq!(f, cl);
        assert_ne!(ExportFormat::Asciinema, ExportFormat::Html);
        let dbg = format!("{:?}", f);
        assert!(dbg.contains("Asciinema"));
    }

    // --- ExportOptions ---

    #[test]
    fn export_options_debug_clone() {
        let opts = ExportOptions::default();
        let cloned = opts.clone();
        assert_eq!(cloned.cols, 80);
        assert_eq!(cloned.rows, 24);
        assert!(cloned.redact);
        assert!(cloned.extra_redact_patterns.is_empty());
        assert!(cloned.title.is_none());
        let dbg = format!("{:?}", opts);
        assert!(dbg.contains("ExportOptions"));
    }

    #[test]
    fn export_options_clone_independence() {
        let mut opts = ExportOptions::default();
        opts.extra_redact_patterns.push("secret.*".to_string());
        let cloned = opts.clone();
        opts.extra_redact_patterns.clear();
        assert_eq!(cloned.extra_redact_patterns.len(), 1);
    }

    // --- RecordingInfo ---

    #[test]
    fn recording_info_debug_clone() {
        let data = build_recording(&[(0, FrameType::Output, b"hi".to_vec())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let info = rec.info();
        let cloned = info.clone();
        assert_eq!(cloned.frame_count, 1);
        assert_eq!(cloned.output_frames, 1);
        let dbg = format!("{:?}", info);
        assert!(dbg.contains("RecordingInfo"));
    }

    #[test]
    fn recording_info_serialize() {
        let data = build_recording(&[(0, FrameType::Output, b"hi".to_vec())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let info = rec.info();
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"frame_count\":1"));
        assert!(json.contains("\"output_frames\":1"));
    }

    // --- Recording ---

    #[test]
    fn recording_debug_clone() {
        let data = build_recording(&[(0, FrameType::Output, b"x".to_vec())]);
        let rec = Recording::from_bytes(&data).unwrap();
        let cloned = rec.clone();
        assert_eq!(cloned.frames.len(), 1);
        assert_eq!(cloned.duration_ms, rec.duration_ms);
        let dbg = format!("{:?}", rec);
        assert!(dbg.contains("Recording"));
    }

    // --- CollectorSink ---

    #[test]
    fn collector_sink_default() {
        let sink = CollectorSink::default();
        assert!(sink.output.is_empty());
        assert!(sink.events.is_empty());
        assert!(sink.markers.is_empty());
    }

    #[test]
    fn collector_sink_collects_all_types() {
        let mut sink = CollectorSink::new();
        sink.write_output(b"hello").unwrap();
        sink.show_event(&serde_json::json!({"a": 1})).unwrap();
        sink.show_marker("mark").unwrap();
        assert_eq!(sink.output, b"hello");
        assert_eq!(sink.events.len(), 1);
        assert_eq!(sink.markers, vec!["mark"]);
    }

    // --- HeadlessSink ---

    #[test]
    fn headless_sink_discards_all() {
        let mut sink = HeadlessSink;
        assert!(sink.write_output(b"data").is_ok());
        assert!(sink.show_event(&serde_json::json!(null)).is_ok());
        assert!(sink.show_marker("").is_ok());
    }

    // --- parse_duration_ms edge cases ---

    #[test]
    fn parse_duration_ms_zero() {
        assert_eq!(parse_duration_ms("0").unwrap(), 0);
        assert_eq!(parse_duration_ms("0s").unwrap(), 0);
    }

    #[test]
    fn parse_duration_ms_decimal_seconds() {
        assert_eq!(parse_duration_ms("1.5s").unwrap(), 1500);
        assert_eq!(parse_duration_ms("0.1s").unwrap(), 100);
    }

    #[test]
    fn parse_duration_ms_unknown_unit_errors() {
        assert!(parse_duration_ms("5d").is_err());
        assert!(parse_duration_ms("10x").is_err());
    }

    #[test]
    fn parse_duration_ms_whitespace_trimmed() {
        assert_eq!(parse_duration_ms("  90  ").unwrap(), 90);
        assert_eq!(parse_duration_ms("  2s  ").unwrap(), 2000);
    }

    // --- html_escape ---

    #[test]
    fn html_escape_empty_string() {
        assert_eq!(html_escape(""), "");
    }

    #[test]
    fn html_escape_no_special_chars() {
        assert_eq!(html_escape("hello world"), "hello world");
    }

    #[test]
    fn html_escape_all_special_chars() {
        assert_eq!(html_escape("&<>\"'"), "&amp;&lt;&gt;&quot;&#39;");
    }

    // --- find_terminal_size ---

    #[test]
    fn find_terminal_size_zero_dims_skipped() {
        let zero_payload = vec![0u8, 0, 0, 0]; // cols=0, rows=0
        let data = build_recording(&[(0, FrameType::Resize, zero_payload)]);
        let rec = Recording::from_bytes(&data).unwrap();
        let (cols, rows) = find_terminal_size(&rec, 80, 24);
        assert_eq!((cols, rows), (80, 24)); // falls through to defaults
    }
}
