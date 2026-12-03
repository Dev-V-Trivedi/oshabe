//! Meeting notes: record a call (microphone plus computer audio), transcribe
//! it as it happens, and summarise it afterwards.
//!
//! Everything runs on the device. Only text is saved, never audio.

pub mod capture;
pub mod detect;
pub mod store;
pub mod summary;
pub mod tidy;

use crate::managers::transcription::TranscriptionManager;
use crate::settings::get_settings;
use capture::{CaptureHandle, Track, TARGET_RATE};
use log::{debug, error, info, warn};
use serde::Serialize;
use specta::Type;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use store::MeetingStore;
use tauri::{AppHandle, Emitter, Manager};

/// Shortest and longest piece of audio sent to the speech model at once.
const MIN_FLUSH_SECS: f32 = 2.5;
const MAX_FLUSH_SECS: f32 = 14.0;
/// Pieces shorter than this are not worth transcribing.
const MIN_SPEECH_SECS: f32 = 0.6;
/// A pause this long ends a piece early (computer audio is silent between talk).
const GAP_FLUSH: Duration = Duration::from_millis(1_200);
/// Length of trailing quiet that marks a natural break.
const QUIET_TAIL_SECS: f32 = 0.55;
/// Below this RMS level a microphone piece is treated as silence.
const SILENCE_RMS: f32 = 0.005;
/// Below this RMS level a digital system-audio (Others) piece is treated as silence.
const SILENCE_RMS_SYSTEM: f32 = 0.0015;
/// Above this RMS level on a microphone chunk, active speech is occurring.
const VOICE_RMS_MIC: f32 = 0.010;
/// Above this RMS level on system loopback, active speech is occurring.
const VOICE_RMS_SYSTEM: f32 = 0.0025;
/// How far back to look for the other side's words when removing echo.
const ECHO_WINDOW_MS: i64 = 40_000;

#[derive(Debug, Clone, Serialize, Type)]
pub struct ActiveMeeting {
    pub id: i64,
    pub started_at: i64,
    /// False when only the microphone is being recorded.
    pub system_audio: bool,
    /// Machine-readable note for the UI (`system_audio_unavailable: ...`,
    /// `microphone_unavailable: ...`), if something is degraded.
    pub warning: Option<String>,
    /// True while recording is paused.
    pub paused: bool,
}

/// Live input levels (0 to 1) sent to the UI so people can see the app hears them.
#[derive(Debug, Clone, Serialize)]
struct LevelEvent {
    you: f32,
    others: f32,
    paused: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SegmentEvent {
    meeting_id: i64,
    track: String,
    start_ms: i64,
    text: String,
}

#[derive(Debug, Clone, Serialize)]
struct ErrorEvent {
    meeting_id: i64,
    message: String,
}

#[derive(Debug, Clone, Serialize)]
struct SummaryEvent {
    meeting_id: i64,
    ok: bool,
    message: String,
}

struct Running {
    info: ActiveMeeting,
    stop: Arc<AtomicBool>,
    captures: Vec<CaptureHandle>,
    worker: JoinHandle<usize>,
    paused: Arc<AtomicBool>,
    /// Total time spent paused, in milliseconds.
    paused_ms: Arc<AtomicI64>,
    pause_started: Option<Instant>,
}

pub struct MeetingManager {
    app: AppHandle,
    store: Arc<MeetingStore>,
    active: Mutex<Option<Running>>,
}

impl MeetingManager {
    pub fn new(app: &AppHandle) -> anyhow::Result<Self> {
        let dir = crate::portable::app_data_dir(app)?;
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(MeetingStore::open(&dir.join("meetings.db"))?);
        Ok(Self {
            app: app.clone(),
            store,
            active: Mutex::new(None),
        })
    }

    /// Apply the retention setting: remove finished meetings older than the
    /// chosen number of days. Does nothing when the setting is 0 (keep forever).
    pub fn purge_expired(&self) {
        let days = crate::settings::get_settings(&self.app).meeting_retention_days;
        if days == 0 {
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cutoff = now - i64::from(days) * 86_400;
        match self.store.purge_older_than(cutoff) {
            Ok(0) => {}
            Ok(n) => log::info!("Removed {} meetings older than {} days", n, days),
            Err(e) => log::warn!("Could not remove old meetings: {}", e),
        }
    }

    pub fn store(&self) -> Arc<MeetingStore> {
        Arc::clone(&self.store)
    }

    pub fn active(&self) -> Option<ActiveMeeting> {
        self.active.lock().ok().and_then(|a| {
            a.as_ref().map(|r| {
                let mut info = r.info.clone();
                info.paused = r.paused.load(Ordering::SeqCst);
                info
            })
        })
    }

    /// Stop listening for a while without ending the meeting.
    pub fn pause(&self) -> Result<(), String> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| "lock poisoned".to_string())?;
        let r = active
            .as_mut()
            .ok_or_else(|| "No meeting is being recorded".to_string())?;
        if !r.paused.swap(true, Ordering::SeqCst) {
            r.pause_started = Some(Instant::now());
        }
        drop(active);
        let _ = self.app.emit("meeting-paused", true);
        crate::tray::sync_tray(&self.app);
        Ok(())
    }

    pub fn resume(&self) -> Result<(), String> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| "lock poisoned".to_string())?;
        let r = active
            .as_mut()
            .ok_or_else(|| "No meeting is being recorded".to_string())?;
        if r.paused.swap(false, Ordering::SeqCst) {
            if let Some(t) = r.pause_started.take() {
                r.paused_ms
                    .fetch_add(t.elapsed().as_millis() as i64, Ordering::SeqCst);
            }
        }
        drop(active);
        let _ = self.app.emit("meeting-paused", false);
        crate::tray::sync_tray(&self.app);
        Ok(())
    }

    pub fn start(&self, title: Option<String>) -> Result<ActiveMeeting, String> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| "lock poisoned".to_string())?;
        if active.is_some() {
            return Err("A meeting is already being recorded".to_string());
        }

        let settings = get_settings(&self.app);
        if settings.selected_model.trim().is_empty() {
            return Err("no_model".to_string());
        }
        let tm = self.app.state::<Arc<TranscriptionManager>>();
        tm.initiate_model_load();

        let started_at = chrono::Utc::now().timestamp();
        let (title, is_default) = match title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        {
            Some(t) => (t, false),
            None => (
                format!("Meeting {}", chrono::Local::now().format("%Y-%m-%d %H:%M")),
                true,
            ),
        };
        let id = self
            .store
            .create(&title, is_default, started_at)
            .map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel();
        let mic = capture::start(Track::You, settings.selected_microphone.clone(), tx.clone());
        let system = capture::start(Track::Others, None, tx.clone());
        drop(tx);

        let mut captures = Vec::new();
        let mut warning = None;
        let mut system_audio = false;
        match mic {
            Ok(h) => captures.push(h),
            Err(e) => warning = Some(format!("microphone_unavailable: {e}")),
        }
        match system {
            Ok(h) => {
                captures.push(h);
                system_audio = true;
            }
            Err(e) => {
                warning.get_or_insert(format!("system_audio_unavailable: {e}"));
            }
        }
        if captures.is_empty() {
            let _ = self.store.delete(id);
            return Err(warning.unwrap_or_else(|| "Could not start recording".to_string()));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let paused_ms = Arc::new(AtomicI64::new(0));
        let worker = {
            let paused = Arc::clone(&paused);
            let paused_ms = Arc::clone(&paused_ms);
            let app = self.app.clone();
            let store = Arc::clone(&self.store);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("meeting-worker".to_string())
                .spawn(move || {
                    run_worker(app, store, id, rx, stop, paused, paused_ms, Instant::now())
                })
                .map_err(|e| e.to_string())?
        };

        let info = ActiveMeeting {
            id,
            started_at,
            system_audio,
            warning,
            paused: false,
        };
        info!(
            "Meeting {} started (system audio: {}, warning: {:?})",
            id, info.system_audio, info.warning
        );
        *active = Some(Running {
            info: info.clone(),
            stop,
            captures,
            worker,
            paused,
            paused_ms,
            pause_started: None,
        });
        let _ = self.app.emit("meeting-status", true);
        crate::tray::sync_tray(&self.app);
        Ok(info)
    }

    /// Stop recording, wait for the last piece to be transcribed and return the
    /// meeting id. Blocking: call from a blocking thread.
    pub fn stop(&self) -> Result<i64, String> {
        let running = self
            .active
            .lock()
            .map_err(|_| "lock poisoned".to_string())?
            .take()
            .ok_or_else(|| "No meeting is being recorded".to_string())?;
        let id = running.info.id;

        running.stop.store(true, Ordering::SeqCst);
        for capture in running.captures {
            capture.stop();
        }
        // Guard `worker.join()` with a tight 3-second cancel watchdog so an
        // in-flight slow CPU transcription can never stall Stop Meeting.
        let (join_tx, join_rx) = mpsc::channel();
        let cancel_app = self.app.clone();
        let cancel_id = id;
        let stop_watchdog = std::thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = join_rx.recv_timeout(Duration::from_secs(3)) {
                warn!(
                    "Meeting {}: stop waiting on in-flight transcription past 3s, cancelling it",
                    cancel_id
                );
                if let Some(tm) = cancel_app.try_state::<Arc<TranscriptionManager>>() {
                    tm.cancel_transcription();
                }
            }
        });
        let segments = match running.worker.join() {
            Ok(n) => n,
            Err(_) => {
                error!("Meeting worker panicked");
                0
            }
        };
        let _ = join_tx.send(());
        let _ = stop_watchdog.join();
        if segments == 0 {
            let _ = self.app.emit(
                "meeting-error",
                ErrorEvent {
                    meeting_id: id,
                    message: "no_speech".to_string(),
                },
            );
        }
        if let Err(e) = self.store.finish(id, chrono::Utc::now().timestamp()) {
            error!("Failed to close meeting {}: {}", id, e);
        }
        let _ = self.app.emit("meeting-status", false);
        crate::tray::sync_tray(&self.app);
        info!("Meeting {} stopped", id);
        Ok(id)
    }

    /// Make the summary in the background and tell the UI when it is done.
    pub fn summarize_in_background(&self, id: i64) {
        let app = self.app.clone();
        let store = Arc::clone(&self.store);
        tauri::async_runtime::spawn(async move {
            let event = match summary::summarize(&app, &store, id).await {
                Ok(()) => SummaryEvent {
                    meeting_id: id,
                    ok: true,
                    message: String::new(),
                },
                Err(message) => {
                    debug!("Meeting {} summary not made: {}", id, message);
                    SummaryEvent {
                        meeting_id: id,
                        ok: false,
                        message,
                    }
                }
            };
            let _ = app.emit("meeting-summary", event);
        });
    }
}

/// Audio waiting to be transcribed for one track.
struct TrackBuf {
    track: Track,
    samples: Vec<f32>,
    /// Meeting time of the first sample, in milliseconds.
    start_ms: i64,
    last_arrival: Instant,
}

impl TrackBuf {
    fn new(track: Track) -> Self {
        Self {
            track,
            samples: Vec::new(),
            start_ms: 0,
            last_arrival: Instant::now(),
        }
    }

    fn voice_threshold(&self) -> f32 {
        match self.track {
            Track::You => VOICE_RMS_MIC,
            Track::Others => VOICE_RMS_SYSTEM,
        }
    }

    fn push(&mut self, chunk: Vec<f32>, elapsed_ms: i64) {
        let chunk_rms = rms(&chunk);
        if self.samples.is_empty() && chunk_rms < self.voice_threshold() {
            return;
        }
        if self.samples.is_empty() {
            let chunk_ms = (chunk.len() as f64 * 1000.0 / TARGET_RATE as f64) as i64;
            self.start_ms = (elapsed_ms - chunk_ms).max(0);
        }
        self.samples.extend(chunk);
        self.last_arrival = Instant::now();
    }

    fn secs(&self) -> f32 {
        self.samples.len() as f32 / TARGET_RATE as f32
    }

    fn should_flush(&self, now: Instant) -> bool {
        if self.samples.is_empty() {
            return false;
        }
        let secs = self.secs();
        secs >= MAX_FLUSH_SECS
            || now.duration_since(self.last_arrival) >= GAP_FLUSH
            || (secs >= MIN_FLUSH_SECS && tail_is_quiet(&self.samples))
    }
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

fn tail_is_quiet(samples: &[f32]) -> bool {
    let n = (QUIET_TAIL_SECS * TARGET_RATE as f32) as usize;
    if samples.len() < n {
        return false;
    }
    let tail_rms = rms(&samples[samples.len() - n..]);
    if tail_rms < SILENCE_RMS {
        return true;
    }
    let overall_rms = rms(samples);
    overall_rms > 0.012 && tail_rms < overall_rms * 0.28
}

/// Normalize speech chunk peak toward 0.8 so audio transcribes clearly in Whisper.
/// Microphone audio (`Track::You`) caps gain at 2.5x and requires `peak >= 0.04`
/// so ambient room hiss is never amplified into hallucinations.
/// System loopback (`Track::Others`) is clean digital audio with no room hiss,
/// so quieter remote voices (`peak >= 0.008`) can safely be boosted up to 8.0x.
fn normalize_audio(samples: &mut [f32], track: Track) {
    let peak = samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    let (min_peak, max_gain) = match track {
        Track::You => (0.04f32, 2.5f32),
        Track::Others => (0.008f32, 8.0f32),
    };
    if peak >= min_peak && peak < 0.65 {
        let gain = (0.8 / peak).min(max_gain);
        for s in samples.iter_mut() {
            *s = (*s * gain).clamp(-1.0, 1.0);
        }
    }
}

fn is_unexpected_foreign_char(c: char) -> bool {
    matches!(
        c,
        '\u{0370}'..='\u{03FF}'
            | '\u{0400}'..='\u{04FF}'
            | '\u{0590}'..='\u{05FF}'
            | '\u{0600}'..='\u{06FF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7A3}'
    )
}

fn expects_latin_or_indic(selected_language: &str, romanize_output: bool) -> bool {
    let base = selected_language.split(['-', '_']).next().unwrap_or("auto");
    if romanize_output && base == "auto" {
        return true;
    }
    matches!(
        base,
        "en" | "hi" | "te" | "ta" | "mr" | "bn" | "gu" | "kn" | "ml" | "pa" | "ne"
    )
}

fn sanitize_meeting_text(text: &str, selected_language: &str, romanize_output: bool) -> String {
    let cleaned = text.replace('\u{FFFD}', "");
    if !expects_latin_or_indic(selected_language, romanize_output) {
        return cleaned;
    }
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let mut kept = Vec::with_capacity(words.len());
    let mut foreign_words = 0usize;
    for w in &words {
        if w.chars().any(is_unexpected_foreign_char) {
            foreign_words += 1;
        } else {
            kept.push(*w);
        }
    }
    if foreign_words > 0 && (foreign_words as f32 / words.len() as f32) >= 0.20 {
        return String::new();
    }
    if foreign_words >= 3 {
        return String::new();
    }
    kept.join(" ")
}

fn is_hallucination(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let stripped = lower.trim_matches(|c: char| !c.is_alphanumeric()).trim();
    if matches!(
        stripped,
        "" | "blank_audio"
            | "music"
            | "applause"
            | "laughter"
            | "silence"
            | "inaudible"
            | "thank you for watching"
            | "thanks for watching"
            | "subtitles by the amara.org community"
            | "translated by"
            | "karte hain"
            | "bhej dena"
            | "update bhej dena"
            | "karenge, phir update bhej dena"
            | "yeh abhi test ke liye hai"
            | "toh yeh abhi test ke liye hai"
            | "hinglish, english, hindi: okay, theek hai, let's check"
            | "telgish, telugu, english: okay, sare, let's check"
            | "english, hinglish, telgish: okay, let's check"
    ) || (lower.starts_with('[') && lower.ends_with(']'))
        || (lower.starts_with('(') && lower.ends_with(')'))
    {
        return true;
    }
    if lower.contains("phir update bhej dena")
        || lower.contains("yeh abhi test ke liye hai")
        || lower.contains("hinglish, english, hindi:")
        || lower.contains("telgish, telugu, english:")
        || lower.contains("english, hinglish, telgish:")
    {
        return true;
    }
    for w in text.split_whitespace() {
        if w.chars().count() > 35 {
            return true;
        }
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() >= 3 {
        let mut repeat_count = 1;
        for i in 1..words.len() {
            if words[i].eq_ignore_ascii_case(words[i - 1]) {
                repeat_count += 1;
                if repeat_count >= 3 {
                    return true;
                }
            } else {
                repeat_count = 1;
            }
        }
        for window in 1..=4usize {
            if words.len() < window * 2 {
                continue;
            }
            let mut start = 0;
            while start + window * 2 <= words.len() {
                let mut repeats = 1usize;
                let mut i = start + window;
                while i + window <= words.len()
                    && (0..window).all(|k| words[i + k].eq_ignore_ascii_case(words[i - window + k]))
                {
                    repeats += 1;
                    i += window;
                }
                if repeats >= 2 && ((repeats * window) as f32 / words.len() as f32) > 0.65 {
                    return true;
                }
                start += 1;
            }
        }
        if words.len() >= 6 {
            let mut unique = std::collections::HashSet::new();
            for w in &words {
                unique.insert(w.to_lowercase());
            }
            if (unique.len() as f32 / words.len() as f32) < 0.35 {
                return true;
            }
        }
    }
    false
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Without headphones the microphone hears the other side through the
/// speakers. Drop a "You" line whose words are almost all in what "Others"
/// just said.
fn is_echo(you_text: &str, recent_others: &[(i64, String)], start_ms: i64) -> bool {
    let you = words(you_text);
    if you.len() < 3 {
        return false;
    }
    let mut pool: Vec<String> = Vec::new();
    for (ms, text) in recent_others {
        if (start_ms - ms).abs() <= ECHO_WINDOW_MS {
            pool.extend(words(text));
        }
    }
    if pool.is_empty() {
        return false;
    }
    let hits = you.iter().filter(|w| pool.contains(w)).count();
    hits as f32 / you.len() as f32 >= 0.75
}

struct Worker {
    app: AppHandle,
    store: Arc<MeetingStore>,
    meeting_id: i64,
    recent_others: Vec<(i64, String)>,
    last_saved_text: String,
    error_reported: bool,
    saved: usize,
    /// Pieces in a row that took longer to transcribe than they lasted.
    slow_streak: u32,
    slow_reported: bool,
}

/// After stopping, allow at most this long to finish any final partial speech
/// chunk before returning immediately so Stop Meeting always feels instant.
const STOP_DRAIN_BUDGET: Duration = Duration::from_secs(4);
/// A piece is "slow" when transcribing it took this many times its length.
const SLOW_FACTOR: f32 = 1.2;

/// Did transcribing `audio_secs` of speech in `took_secs` fall behind real time?
fn is_slow(audio_secs: f32, took_secs: f32) -> bool {
    audio_secs > 0.0 && took_secs > audio_secs * SLOW_FACTOR
}

impl Worker {
    /// Log how fast the model is and warn once when it cannot keep up.
    fn note_speed(&mut self, audio_secs: f32, took_secs: f32) {
        info!(
            "Meeting {}: transcribed {:.1}s of audio in {:.1}s",
            self.meeting_id, audio_secs, took_secs
        );
        if is_slow(audio_secs, took_secs) {
            self.slow_streak += 1;
        } else {
            self.slow_streak = 0;
        }
        if self.slow_streak >= 2 && !self.slow_reported {
            self.slow_reported = true;
            let _ = self.app.emit(
                "meeting-error",
                ErrorEvent {
                    meeting_id: self.meeting_id,
                    message: "too_slow".to_string(),
                },
            );
        }
    }

    /// Wait for the model to finish loading, up to `deadline` if one is given
    /// (shutdown's own drain budget already bounds how long this may run), or
    /// 120s otherwise.
    fn wait_for_model(&self, tm: &TranscriptionManager, deadline: Option<Instant>) -> bool {
        if tm.is_model_loaded() {
            return true;
        }
        tm.initiate_model_load();
        let max_wait = deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(120));
        let attempts = max_wait.as_millis() / 500;
        for _ in 0..attempts {
            if tm.is_model_loaded() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        tm.is_model_loaded()
    }

    fn flush(&mut self, buf: &mut TrackBuf, deadline: Option<Instant>) {
        let mut samples = std::mem::take(&mut buf.samples);
        let silence_floor = match buf.track {
            Track::You => SILENCE_RMS,
            Track::Others => SILENCE_RMS_SYSTEM,
        };
        let min_rms = (buf.voice_threshold() * 0.5).max(silence_floor);
        if (samples.len() as f32 / TARGET_RATE as f32) < MIN_SPEECH_SECS || rms(&samples) < min_rms
        {
            return;
        }
        normalize_audio(&mut samples, buf.track);

        let tm = self.app.state::<Arc<TranscriptionManager>>();
        if !self.wait_for_model(&tm, deadline) {
            self.report("The speech model is not loaded".to_string());
            return;
        }

        let audio_secs = samples.len() as f32 / TARGET_RATE as f32;
        let started = Instant::now();
        let result = tm.transcribe(samples);
        self.note_speed(audio_secs, started.elapsed().as_secs_f32());
        let settings = get_settings(&self.app);
        let text = match result {
            Ok(t) => {
                let sanitized = sanitize_meeting_text(
                    t.trim(),
                    &settings.selected_language,
                    settings.romanize_output,
                );
                tidy::tidy_text(&sanitized)
            }
            Err(e) => {
                warn!("Meeting chunk failed: {}", e);
                self.report(e.to_string());
                return;
            }
        };
        if text.chars().filter(|c| c.is_alphanumeric()).count() < 2 || is_hallucination(&text) {
            return;
        }
        if text == self.last_saved_text {
            debug!("Dropped duplicate consecutive meeting segment: {}", text);
            return;
        }
        self.last_saved_text = text.clone();

        match buf.track {
            Track::Others => {
                self.recent_others.push((buf.start_ms, text.clone()));
                let cutoff = buf.start_ms - ECHO_WINDOW_MS * 2;
                self.recent_others.retain(|(ms, _)| *ms >= cutoff);
            }
            Track::You => {
                if is_echo(&text, &self.recent_others, buf.start_ms) {
                    debug!("Dropped echo from microphone: {}", text);
                    return;
                }
            }
        }

        if let Err(e) =
            self.store
                .add_segment(self.meeting_id, buf.track.as_str(), buf.start_ms, &text)
        {
            error!("Failed to save meeting segment: {}", e);
        } else {
            self.saved += 1;
        }
        let _ = self.app.emit(
            "meeting-segment",
            SegmentEvent {
                meeting_id: self.meeting_id,
                track: buf.track.as_str().to_string(),
                start_ms: buf.start_ms,
                text,
            },
        );
    }

    fn report(&mut self, message: String) {
        if self.error_reported {
            return;
        }
        self.error_reported = true;
        let _ = self.app.emit(
            "meeting-error",
            ErrorEvent {
                meeting_id: self.meeting_id,
                message,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    app: AppHandle,
    store: Arc<MeetingStore>,
    meeting_id: i64,
    rx: Receiver<(Track, Vec<f32>)>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    paused_ms: Arc<AtomicI64>,
    started: Instant,
) -> usize {
    let mut worker = Worker {
        app,
        store,
        meeting_id,
        recent_others: Vec::new(),
        last_saved_text: String::new(),
        error_reported: false,
        saved: 0,
        slow_streak: 0,
        slow_reported: false,
    };
    let mut bufs = [TrackBuf::new(Track::You), TrackBuf::new(Track::Others)];
    let mut level = [0.0f32; 2];
    let mut last_level_emit = Instant::now();
    let mut was_paused = false;
    let mut stop_seen_at: Option<Instant> = None;

    loop {
        if stop.load(Ordering::SeqCst) {
            stop_seen_at.get_or_insert_with(Instant::now);
            break;
        }
        let is_paused = paused.load(Ordering::SeqCst);
        if is_paused && !was_paused {
            // Transcribe what was said before the pause.
            for buf in bufs.iter_mut() {
                worker.flush(buf, None);
            }
        }
        was_paused = is_paused;

        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((track, chunk)) => {
                let idx = if track == Track::You { 0 } else { 1 };
                level[idx] = level[idx].max(rms(&chunk));
                if !is_paused {
                    let elapsed =
                        started.elapsed().as_millis() as i64 - paused_ms.load(Ordering::SeqCst);
                    bufs[idx].push(chunk, elapsed);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            // Every capture has stopped and the queue is drained.
            Err(RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        if now.duration_since(last_level_emit) >= Duration::from_millis(300) {
            last_level_emit = now;
            // Speech sits around 0.01 to 0.2 RMS; scale so normal talking fills the bar.
            let scale = |v: f32| (v * 8.0).min(1.0);
            let _ = worker.app.emit(
                "meeting-levels",
                LevelEvent {
                    you: scale(level[0]),
                    others: scale(level[1]),
                    paused: is_paused,
                },
            );
            level = [0.0; 2];
        }
        if !is_paused && !stop.load(Ordering::SeqCst) {
            for buf in bufs.iter_mut() {
                if buf.should_flush(now) {
                    worker.flush(buf, None);
                }
            }
        }
    }

    // Shutting down: flush any final partial buffer within the short drain budget.
    let deadline = stop_seen_at.map(|t| t + STOP_DRAIN_BUDGET);
    let (drain_tx, drain_rx) = mpsc::channel();
    let watchdog = deadline.map(|d| {
        let app = worker.app.clone();
        let meeting_id = worker.meeting_id;
        let timeout = d.saturating_duration_since(Instant::now());
        std::thread::spawn(move || match drain_rx.recv_timeout(timeout) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
            Err(RecvTimeoutError::Timeout) => {
                warn!(
                    "Meeting {}: drain exceeded budget, cancelling the stuck transcription",
                    meeting_id
                );
                if let Some(tm) = app.try_state::<Arc<TranscriptionManager>>() {
                    tm.cancel_transcription();
                }
            }
        })
    });
    for buf in bufs.iter_mut() {
        if let Some(d) = deadline {
            if Instant::now() >= d {
                break;
            }
        }
        worker.flush(buf, deadline);
    }
    let _ = drain_tx.send(());
    if let Some(w) = watchdog {
        let _ = w.join();
    }
    debug!("Meeting {} worker finished", meeting_id);
    worker.saved
}

/// Start meeting notes if idle, otherwise stop and summarise. Used by the
/// keyboard shortcut and the tray menu, so it never needs the window open.
pub fn toggle(app: &AppHandle) {
    use crate::audio_feedback::{play_feedback_sound, SoundType};
    let Some(manager) = app
        .try_state::<Arc<MeetingManager>>()
        .map(|s| Arc::clone(&s))
    else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if manager.active().is_some() {
            let stopper = Arc::clone(&manager);
            match tauri::async_runtime::spawn_blocking(move || stopper.stop()).await {
                Ok(Ok(id)) => {
                    play_feedback_sound(&app, SoundType::Stop);
                    manager.purge_expired();
                    manager.summarize_in_background(id);
                }
                Ok(Err(e)) => {
                    let _ = app.emit("meeting-error", e);
                }
                Err(e) => error!("Meeting stop task failed: {}", e),
            }
        } else {
            let starter = Arc::clone(&manager);
            match tauri::async_runtime::spawn_blocking(move || starter.start(None)).await {
                Ok(Ok(_)) => play_feedback_sound(&app, SoundType::Start),
                Ok(Err(e)) => {
                    let _ = app.emit("meeting-error", e);
                }
                Err(e) => error!("Meeting start task failed: {}", e),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_is_detected_when_words_match() {
        let others = vec![(
            10_000,
            "we should ship the update on friday morning".to_string(),
        )];
        assert!(is_echo("ship the update on friday", &others, 12_000));
    }

    #[test]
    fn real_replies_are_not_echo() {
        let others = vec![(
            10_000,
            "we should ship the update on friday morning".to_string(),
        )];
        assert!(!is_echo(
            "sounds good i will prepare the release notes",
            &others,
            12_000
        ));
    }

    #[test]
    fn short_replies_and_old_context_are_kept() {
        let others = vec![(10_000, "okay thanks".to_string())];
        assert!(!is_echo("okay thanks", &others, 12_000)); // too short to judge
        let old = vec![(0, "we should ship the update on friday".to_string())];
        assert!(!is_echo("ship the update on friday", &old, 200_000));
    }

    #[test]
    fn slow_detection_compares_against_real_time() {
        assert!(is_slow(10.0, 30.0));
        assert!(!is_slow(10.0, 8.0));
        assert!(!is_slow(10.0, 11.0)); // a little over is still fine
        assert!(!is_slow(0.0, 5.0));
    }

    #[test]
    fn silence_detection() {
        let mut s = vec![0.2f32; 16_000 * 11];
        s.extend(vec![0.0f32; 16_000]);
        assert!(tail_is_quiet(&s));
        assert!(!tail_is_quiet(&vec![0.2f32; 16_000]));
        assert!(rms(&[0.0; 100]) < SILENCE_RMS);
    }

    #[test]
    fn buffers_flush_on_length_and_gap() {
        let mut b = TrackBuf::new(Track::Others);
        assert!(!b.should_flush(Instant::now()));
        b.push(vec![0.3; 16_000], 5_000);
        assert_eq!(b.start_ms, 4_000);
        assert!(!b.should_flush(Instant::now()));
        assert!(b.should_flush(Instant::now() + Duration::from_secs(2)));
        let mut long = TrackBuf::new(Track::You);
        long.push(vec![0.3; (16_000.0 * MAX_FLUSH_SECS) as usize + 10], 40_000);
        assert!(long.should_flush(Instant::now()));
    }
}
