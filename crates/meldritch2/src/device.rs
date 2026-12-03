use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    mpsc::{Receiver, sync_channel},
};
use std::time::{Duration, Instant};

use serde::Serialize;

use cpal::{
    BufferSize, FromSample, Sample, SampleFormat, SupportedBufferSize,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use crate::{
    compiler::{ControlHandle, compile_at_rate},
    live::{LiveControl, LiveRuntime},
    live_notes::{LiveNoteConsumer, live_note_queue},
    midi::{MidiRouter, TimedMidiRouter},
    model::{Action, ApcValueBoard, ControlSurface, Graph, Navigation, Performance, Screen},
};

// Serum's per-process-call overhead makes 256-frame chunks miss real-time
// deadlines even when its DSP load is otherwise sustainable. Keep host calls
// at the VST3 adapter's maximum block and request the same device period.
const CHUNK_FRAMES: usize = crate::vst3::MAX_BLOCK_SIZE;
const MAX_LIVE_DSP_WORKERS: usize = 10;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

fn silence_if_stopping<T: Sample + FromSample<f64>>(
    stopping: &AtomicBool,
    output: &mut [T],
) -> bool {
    if !stopping.load(Ordering::Acquire) {
        return false;
    }
    output.fill(T::from_sample(0.0));
    true
}

fn requested_buffer_frames(supported: &SupportedBufferSize) -> u32 {
    match supported {
        SupportedBufferSize::Range { min, max } => (CHUNK_FRAMES as u32).clamp(*min, *max),
        SupportedBufferSize::Unknown => CHUNK_FRAMES as u32,
    }
}

fn live_dsp_workers() -> Result<usize, String> {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    match std::env::var("MELDRITCH_LIVE_WORKERS") {
        Ok(value) => value
            .parse::<usize>()
            .ok()
            .filter(|workers| (1..=64).contains(workers))
            .ok_or_else(|| "MELDRITCH_LIVE_WORKERS must be an integer from 1 through 64".into()),
        Err(std::env::VarError::NotPresent) => Ok(available.min(MAX_LIVE_DSP_WORKERS)),
        Err(error) => Err(format!("invalid MELDRITCH_LIVE_WORKERS: {error}")),
    }
}

fn stream_error_code(kind: cpal::ErrorKind) -> u8 {
    use cpal::ErrorKind;
    match kind {
        ErrorKind::DeviceBusy => 1,
        ErrorKind::DeviceChanged => 2,
        ErrorKind::DeviceNotAvailable => 3,
        ErrorKind::HostUnavailable => 4,
        ErrorKind::InvalidInput => 5,
        ErrorKind::PermissionDenied => 6,
        ErrorKind::RealtimeDenied => 7,
        ErrorKind::ResourceExhausted => 8,
        ErrorKind::StreamInvalidated => 9,
        ErrorKind::UnsupportedConfig => 10,
        ErrorKind::UnsupportedOperation => 11,
        ErrorKind::Xrun => 12,
        ErrorKind::BackendError => 13,
        ErrorKind::Other => 14,
        _ => 14,
    }
}

fn stream_error_label(code: u8) -> Option<&'static str> {
    match code {
        0 => None,
        1 => Some("audio device busy"),
        2 => Some("audio route changed"),
        3 => Some("audio device unavailable"),
        4 => Some("audio host unavailable"),
        5 => Some("invalid audio input"),
        6 => Some("audio device permission denied"),
        7 => Some("real-time scheduling denied"),
        8 => Some("audio resource exhausted"),
        9 => Some("audio stream invalidated"),
        10 => Some("unsupported audio configuration"),
        11 => Some("unsupported audio operation"),
        12 => Some("audio buffer underrun or overrun"),
        13 => Some("audio backend error"),
        _ => Some("other audio stream error"),
    }
}

fn record_stream_error(
    kind: cpal::ErrorKind,
    errors: &AtomicU64,
    xruns: &AtomicU64,
    first_error: &AtomicU8,
) {
    let _ = first_error.compare_exchange(
        0,
        stream_error_code(kind),
        Ordering::Release,
        Ordering::Relaxed,
    );
    errors.fetch_add(1, Ordering::Relaxed);
    if kind == cpal::ErrorKind::Xrun {
        xruns.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AudioTelemetry {
    pub buffer_underruns: u64,
    pub stream_errors: u64,
    pub timed_note_errors: u64,
    pub first_stream_error: Option<String>,
    pub sample_rate: u32,
    pub channels: u16,
    pub buffer_frames: u32,
    pub dsp_workers: usize,
}

/// Copy graph output to device channels without allocating. Mono graphs are
/// duplicated; stereo graphs alternate left/right on devices with more than two channels.
pub fn fill_interleaved<T: Sample + FromSample<f64>>(
    runtime: &mut LiveRuntime,
    output: &mut [T],
    channels: usize,
    left: &mut [f64],
    right: &mut [f64],
) {
    if channels == 0 || output.is_empty() {
        return;
    }
    let gain = runtime.output_gain();
    runtime.begin_buffer();
    for chunk in output.chunks_mut(left.len() * channels) {
        let frames = chunk.len().div_ceil(channels);
        debug_assert!(frames <= left.len() && frames <= right.len());
        runtime.process_stereo_prepared(&mut left[..frames], &mut right[..frames]);
        for (index, frame) in chunk.chunks_mut(channels).enumerate() {
            for (channel, sample) in frame.iter_mut().enumerate() {
                let value = if channel % 2 == 0 {
                    left[index]
                } else {
                    right[index]
                };
                *sample = T::from_sample((value * gain).clamp(-1.0, 1.0));
            }
        }
    }
}

/// Render queued notes through one device callback snapshot, including chunks.
pub fn fill_interleaved_timed<T: Sample + FromSample<f64>>(
    runtime: &mut LiveRuntime,
    consumer: &mut LiveNoteConsumer,
    active: &mut bool,
    output: &mut [T],
    channels: usize,
    scratch: &mut [f64],
    errors: &AtomicU64,
) {
    if channels == 0 || output.is_empty() {
        return;
    }
    let gain = runtime.output_gain();
    if runtime.begin_buffer() {
        // This queue is scoped to the original revision. A replacement uses
        // ordinary rendering until the output and MIDI route are reopened.
        *active = false;
    }
    for chunk in output.chunks_mut(scratch.len() * channels) {
        let frames = chunk.len().div_ceil(channels);
        debug_assert!(frames <= scratch.len());
        if *active {
            if consumer
                .render_prepared(runtime.current_mut(), &mut scratch[..frames])
                .is_err()
            {
                *active = false;
                errors.fetch_add(1, Ordering::Relaxed);
                runtime.process_prepared(&mut scratch[..frames]);
            }
        } else {
            runtime.process_prepared(&mut scratch[..frames]);
        }
        for (frame, value) in chunk.chunks_mut(channels).zip(&scratch[..frames]) {
            frame.fill(T::from_sample((value * gain).clamp(-1.0, 1.0)));
        }
    }
}

pub struct DeviceOutput {
    stream: cpal::Stream,
    started: AtomicBool,
    stopping: Arc<AtomicBool>,
    quiesced: Arc<AtomicBool>,
    returned_runtime: Mutex<Receiver<LiveRuntime>>,
    retired_runtime: Mutex<Option<LiveRuntime>>,
    control: LiveControl,
    pub(crate) master: Arc<AtomicU8>,
    controls: Vec<(ControlHandle, f64)>,
    screens: Vec<Screen>,
    navigation: Option<Navigation>,
    performance: Option<Performance>,
    actions: Vec<Action>,
    apc_mini: Option<String>,
    apc_value_board: Option<ApcValueBoard>,
    control_surfaces: Vec<ControlSurface>,
    focus_controls: Vec<(ControlHandle, f64)>,
    focus_selection: Arc<std::sync::atomic::AtomicUsize>,
    focus_pickup: Arc<std::sync::Mutex<crate::panel::PickupState>>,
    midi_router: MidiRouter,
    timed_midi_router: Option<TimedMidiRouter>,
    errors: Arc<AtomicU64>,
    xruns: Arc<AtomicU64>,
    timed_note_errors: Arc<AtomicU64>,
    first_error: Arc<AtomicU8>,
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub buffer_frames: u32,
    pub dsp_workers: usize,
}

pub fn output_device_names() -> Result<Vec<String>, String> {
    let host = cpal::default_host();
    let devices = host
        .output_devices()
        .map_err(|error| format!("failed to list output devices: {error}"))?;
    Ok(devices
        .map(|device| {
            device
                .description()
                .map(|description| description.name().to_owned())
                .unwrap_or_else(|_| "unknown output device".into())
        })
        .collect())
}

pub(crate) fn unique_name_match(
    names: &[String],
    requested: &str,
    device_kind: &str,
) -> Result<usize, String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Err(format!("{device_kind} device name must not be empty"));
    }
    let folded = requested.to_lowercase();
    let exact = names
        .iter()
        .enumerate()
        .filter(|(_, name)| name.to_lowercase() == folded)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let matches = if exact.is_empty() {
        names
            .iter()
            .enumerate()
            .filter(|(_, name)| name.to_lowercase().contains(&folded))
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
    } else {
        exact
    };
    match matches.as_slice() {
        [index] => Ok(*index),
        [] => Err(format!(
            "configured {device_kind} device '{requested}' was not found; available ports: {}", names.join(", ")
        )),
        _ => Err(format!(
            "configured {device_kind} device name '{requested}' is ambiguous; use a more specific name; matches: {}",
            matches.iter().map(|&index| names[index].as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

impl DeviceOutput {
    pub fn open_default(graph: &Graph) -> Result<Self, String> {
        Self::open(graph, None)
    }

    pub fn open_index(graph: &Graph, index: usize) -> Result<Self, String> {
        Self::open(graph, Some(index))
    }

    pub fn open_name(graph: &Graph, name: &str) -> Result<Self, String> {
        let index = unique_name_match(&output_device_names()?, name, "audio output")?;
        Self::open_index(graph, index)
    }

    fn open(graph: &Graph, index: Option<usize>) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = match index {
            Some(index) => host
                .output_devices()
                .map_err(|error| format!("failed to list output devices: {error}"))?
                .nth(index)
                .ok_or_else(|| format!("output device index {index} does not exist"))?,
            None => host
                .default_output_device()
                .ok_or("no default audio output device is available")?,
        };
        let device_name = device
            .description()
            .map(|description| description.name().to_owned())
            .unwrap_or_else(|_| "unknown output device".into());
        let supported = device
            .default_output_config()
            .map_err(|error| format!("failed to get output configuration: {error}"))?;
        let format = supported.sample_format();
        let requested_frames = requested_buffer_frames(supported.buffer_size());
        let mut config: cpal::StreamConfig = supported.into();
        config.buffer_size = BufferSize::Fixed(requested_frames);
        if config.channels == 0 {
            return Err("output device reported zero channels".into());
        }
        let mut machine = compile_at_rate(graph, f64::from(config.sample_rate))?;
        let dsp_workers = live_dsp_workers()?;
        machine.enable_live_parallelism(dsp_workers)?;
        let screens = machine.screens().to_vec();
        let navigation = graph.navigation.clone();
        let performance = graph.performance.clone();
        let actions = graph.actions.clone();
        let apc_mini = graph.devices.apc_mini.clone().or_else(|| {
            std::env::var_os("MELDRITCH_LAUNCHER_APP")?;
            if let Ok(name) = std::env::var("APC_MINI_MIDI") {
                return Some(name);
            }
            let name = "APC mini mk2:APC mini mk2 Control";
            let ports = crate::midi_device::input_port_names().ok()?;
            unique_name_match(&ports, name, "APC input").ok()?;
            Some(name.to_owned())
        });
        let apc_value_board = graph.apc_value_board.clone();
        let control_surfaces = graph.control_surfaces.clone();
        let controls: Vec<(ControlHandle, f64)> = machine
            .control_ids()
            .map(|id| {
                let handle = machine.control_handle(id).expect("compiled control");
                let value = machine
                    .effective_value(handle.target())
                    .expect("compiled parameter");
                (handle, value)
            })
            .collect();
        let focus_selection = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let focus_pickup = Arc::new(std::sync::Mutex::new(crate::panel::PickupState::default()));
        let focus_controls = performance
            .as_ref()
            .and_then(|performance| performance.control_focus.as_ref())
            .map(|focus| {
                focus
                    .controls
                    .iter()
                    .map(|id| {
                        controls
                            .iter()
                            .find(|(handle, _)| handle.id() == id)
                            .cloned()
                            .expect("validated performance focus control")
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| controls.clone());
        let midi_router = if let Some(focus) = performance
            .as_ref()
            .and_then(|performance| performance.control_focus.as_ref())
        {
            MidiRouter::from_machine(&machine).with_focus(
                focus_controls.clone(),
                Arc::clone(&focus_selection),
                Arc::clone(&focus_pickup),
                &focus.midi_ccs,
            )
        } else {
            MidiRouter::from_machine(&machine)
        };
        let (timed_midi_router, mut note_consumer) =
            if machine.midi_notes().is_empty() && !machine.has_poly_notes() {
                (None, None)
            } else {
                let (producer, consumer) = live_note_queue(&machine, 0);
                let router =
                    TimedMidiRouter::new(&machine, producer, config.sample_rate, requested_frames)
                        .map_err(|error| format!("invalid MIDI note clock: {error:?}"))?;
                (Some(router), Some(consumer))
            };
        let (runtime, control) = LiveRuntime::new(machine);
        let errors = Arc::new(AtomicU64::new(0));
        let xruns = Arc::new(AtomicU64::new(0));
        let timed_note_errors = Arc::new(AtomicU64::new(0));
        let first_error = Arc::new(AtomicU8::new(0));
        let stopping = Arc::new(AtomicBool::new(false));
        let quiesced = Arc::new(AtomicBool::new(false));
        let (return_runtime, returned_runtime) = sync_channel(1);
        let channels = usize::from(config.channels);
        let master = Arc::clone(&runtime.master);
        macro_rules! build {
            ($sample:ty) => {{
                let mut runtime = Some(runtime);
                let mut scratch = [0.0; CHUNK_FRAMES];
                let mut right_scratch = [0.0; CHUNK_FRAMES];
                let errors = Arc::clone(&errors);
                let xruns = Arc::clone(&xruns);
                let first_error = Arc::clone(&first_error);
                let note_errors = Arc::clone(&timed_note_errors);
                let callback_stopping = Arc::clone(&stopping);
                let callback_quiesced = Arc::clone(&quiesced);
                let mut note_active = true;
                device.build_output_stream(
                    config,
                    move |output: &mut [$sample], _| {
                        if silence_if_stopping(&callback_stopping, output) {
                            if let Some(runtime) = runtime.take() {
                                let _ = return_runtime.send(runtime);
                            }
                            callback_quiesced.store(true, Ordering::Release);
                            return;
                        }
                        let runtime = runtime
                            .as_mut()
                            .expect("stopped audio stream cannot be restarted");
                        if let Some(consumer) = &mut note_consumer {
                            fill_interleaved_timed(
                                runtime,
                                consumer,
                                &mut note_active,
                                output,
                                channels,
                                &mut scratch,
                                &note_errors,
                            );
                        } else {
                            fill_interleaved(
                                runtime,
                                output,
                                channels,
                                &mut scratch,
                                &mut right_scratch,
                            );
                        }
                    },
                    move |error| {
                        record_stream_error(error.kind(), &errors, &xruns, &first_error);
                    },
                    None,
                )
            }};
        }
        let result = match format {
            SampleFormat::F32 => build!(f32),
            SampleFormat::F64 => build!(f64),
            SampleFormat::I8 => build!(i8),
            SampleFormat::I16 => build!(i16),
            SampleFormat::I32 => build!(i32),
            SampleFormat::I64 => build!(i64),
            SampleFormat::U8 => build!(u8),
            SampleFormat::U16 => build!(u16),
            SampleFormat::U32 => build!(u32),
            SampleFormat::U64 => build!(u64),
            _ => return Err(format!("unsupported output sample format: {format}")),
        };
        let stream = result.map_err(|error| format!("failed to build output stream: {error}"))?;
        let buffer_frames = stream.buffer_size().unwrap_or(requested_frames);
        Ok(Self {
            stream,
            started: AtomicBool::new(false),
            stopping,
            quiesced,
            returned_runtime: Mutex::new(returned_runtime),
            retired_runtime: Mutex::new(None),
            control,
            master,
            controls,
            screens,
            navigation,
            performance,
            actions,
            apc_mini,
            apc_value_board,
            control_surfaces,
            focus_controls,
            focus_selection,
            focus_pickup,
            midi_router,
            timed_midi_router,
            errors,
            xruns,
            timed_note_errors,
            first_error,
            device_name,
            sample_rate: config.sample_rate,
            channels: config.channels,
            buffer_frames,
            dsp_workers,
        })
    }

    pub fn start(&self) -> Result<(), String> {
        if self.started.load(Ordering::Acquire) {
            return Err("output stream is already running".into());
        }
        if self
            .retired_runtime
            .lock()
            .map_err(|_| "retired audio runtime lock was poisoned".to_owned())?
            .is_some()
        {
            return Err("a stopped output stream cannot be restarted".into());
        }
        self.stopping.store(false, Ordering::Release);
        self.quiesced.store(false, Ordering::Release);
        self.stream
            .play()
            .map_err(|error| format!("failed to start output stream: {error}"))?;
        self.started.store(true, Ordering::Release);
        Ok(())
    }

    /// Stop plugin processing before asking the backend to pause its callback.
    /// This ordering prevents backend teardown from joining a callback that is
    /// still blocked inside a plugin's process function.
    pub fn stop(&self) -> Result<(), String> {
        if !self.started.load(Ordering::Acquire) {
            return Ok(());
        }
        self.stopping.store(true, Ordering::Release);
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while !self.quiesced.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return Err(format!(
                    "audio callback did not quiesce within {} seconds",
                    SHUTDOWN_TIMEOUT.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let runtime = self
            .returned_runtime
            .lock()
            .map_err(|_| "audio runtime return channel lock was poisoned".to_owned())?
            .recv_timeout(SHUTDOWN_TIMEOUT)
            .map_err(|error| format!("audio callback did not return its runtime: {error}"))?;
        *self
            .retired_runtime
            .lock()
            .map_err(|_| "retired audio runtime lock was poisoned".to_owned())? = Some(runtime);
        self.stream
            .pause()
            .map_err(|error| format!("failed to stop output stream: {error}"))?;
        self.started.store(false, Ordering::Release);
        Ok(())
    }

    pub fn control(&self) -> &LiveControl {
        &self.control
    }

    pub fn controls(&self) -> Vec<(ControlHandle, f64)> {
        self.controls.clone()
    }
    pub(crate) fn focus_controls(&self) -> Vec<(ControlHandle, f64)> {
        self.focus_controls.clone()
    }
    pub(crate) fn focus_selection(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.focus_selection)
    }
    pub(crate) fn focus_pickup(&self) -> Arc<std::sync::Mutex<crate::panel::PickupState>> {
        Arc::clone(&self.focus_pickup)
    }
    pub fn screens(&self) -> &[Screen] {
        &self.screens
    }
    pub fn navigation(&self) -> Option<&Navigation> {
        self.navigation.as_ref()
    }
    /// Add opt-in parameter banks after the application’s main APC bank.
    pub fn add_launcher_fader_banks(&mut self) {
        let panel = crate::panel::Panel::new(self.controls.clone());
        let groups = panel.groups(&self.screens, self.performance.as_ref(), 8);
        let Some(mapping) = self
            .performance
            .as_mut()
            .and_then(|performance| performance.apc.as_mut())
            .filter(|mapping| mapping.fader_banks.len() == 1)
        else {
            return;
        };
        for group in groups {
            let ids = group
                .indices
                .iter()
                .map(|&index| &panel.rows()[index])
                .filter(|row| row.id() != mapping.master_control && row.range().0 < row.range().1)
                .map(|row| row.id())
                .collect::<Vec<_>>();
            for chunk in ids.chunks(8) {
                if chunk
                    .iter()
                    .all(|id| mapping.fader_controls.iter().any(|existing| existing == id))
                {
                    continue;
                }
                mapping.fader_banks.push(std::array::from_fn(|index| {
                    chunk.get(index).copied().unwrap_or_default().to_owned()
                }));
            }
        }
    }

    pub fn performance(&self) -> Option<&Performance> {
        self.performance.as_ref()
    }
    pub fn actions(&self) -> &[Action] {
        &self.actions
    }
    pub fn apc_mini(&self) -> Option<&str> {
        self.apc_mini.as_deref()
    }
    pub fn apc_value_board(&self) -> Option<&ApcValueBoard> {
        self.apc_value_board.as_ref()
    }
    pub fn control_surfaces(&self) -> &[ControlSurface] {
        &self.control_surfaces
    }
    pub fn midi_router(&self) -> MidiRouter {
        self.midi_router.clone()
    }
    pub fn take_timed_midi_router(&mut self) -> Option<TimedMidiRouter> {
        self.timed_midi_router.take()
    }
    pub fn timed_note_errors(&self) -> u64 {
        self.timed_note_errors.load(Ordering::Relaxed)
    }
    pub fn stream_errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    pub fn buffer_underruns(&self) -> u64 {
        self.xruns.load(Ordering::Relaxed)
    }

    pub fn first_stream_error(&self) -> Option<&'static str> {
        stream_error_label(self.first_error.load(Ordering::Acquire))
    }

    pub fn audio_telemetry(&self) -> AudioTelemetry {
        AudioTelemetry {
            buffer_underruns: self.buffer_underruns(),
            stream_errors: self.stream_errors(),
            timed_note_errors: self.timed_note_errors(),
            first_stream_error: self.first_stream_error().map(str::to_owned),
            sample_rate: self.sample_rate,
            channels: self.channels,
            buffer_frames: self.buffer_frames,
            dsp_workers: self.dsp_workers,
        }
    }
}

impl Drop for DeviceOutput {
    fn drop(&mut self) {
        // Normal CLI paths report stop failures explicitly. This fallback
        // preserves teardown ordering for early returns and unwinding.
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CHUNK_FRAMES, fill_interleaved, fill_interleaved_timed, record_stream_error,
        requested_buffer_frames, silence_if_stopping, stream_error_label, unique_name_match,
    };
    use crate::{
        compiler::compile,
        live::LiveRuntime,
        live_notes::live_note_queue,
        lua,
        midi::TimedMidiRouter,
        timed::{TimedNotePlan, TimedNoteState},
    };
    use cpal::SupportedBufferSize;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

    #[test]
    fn stopping_callback_silences_output_without_touching_the_graph() {
        let stopping = AtomicBool::new(false);
        let mut output = [0.5_f32; 4];
        assert!(!silence_if_stopping(&stopping, &mut output));
        assert_eq!(output, [0.5; 4]);

        stopping.store(true, Ordering::Release);
        assert!(silence_if_stopping(&stopping, &mut output));
        assert_eq!(output, [0.0; 4]);
    }

    #[test]
    fn configured_device_names_prefer_exact_and_require_unique_matches() {
        let names = vec![
            "Built-in Audio".to_owned(),
            "Output Alpha Analog Stereo".to_owned(),
            "Output Alpha Pro Audio".to_owned(),
        ];
        assert_eq!(
            unique_name_match(&names, "built-IN AUDIO", "audio output"),
            Ok(0)
        );
        assert_eq!(
            unique_name_match(&names, "Analog Stereo", "audio output"),
            Ok(1)
        );
        let error = unique_name_match(&names, "Output Alpha", "audio output").unwrap_err();
        assert!(error.contains("ambiguous"));
        assert!(error.contains("Output Alpha Analog Stereo"));
        assert!(error.contains("Output Alpha Pro Audio"));
        assert!(
            unique_name_match(&names, "missing", "audio output")
                .unwrap_err()
                .contains("was not found")
        );
    }

    #[test]
    fn stream_error_recording_keeps_first_kind_without_formatting() {
        let errors = AtomicU64::new(0);
        let xruns = AtomicU64::new(0);
        let first = AtomicU8::new(0);
        record_stream_error(cpal::ErrorKind::Xrun, &errors, &xruns, &first);
        record_stream_error(cpal::ErrorKind::DeviceNotAvailable, &errors, &xruns, &first);
        assert_eq!(errors.load(Ordering::Relaxed), 2);
        assert_eq!(xruns.load(Ordering::Relaxed), 1);
        assert_eq!(
            stream_error_label(first.load(Ordering::Acquire)),
            Some("audio buffer underrun or overrun")
        );
    }

    #[test]
    fn vst3_device_period_prefers_1024_and_clamps_to_backend_limits() {
        assert_eq!(requested_buffer_frames(&SupportedBufferSize::Unknown), 1024);
        assert_eq!(
            requested_buffer_frames(&SupportedBufferSize::Range { min: 64, max: 4096 }),
            1024
        );
        assert_eq!(
            requested_buffer_frames(&SupportedBufferSize::Range { min: 64, max: 512 }),
            512
        );
        assert_eq!(
            requested_buffer_frames(&SupportedBufferSize::Range {
                min: 2048,
                max: 4096
            }),
            2048
        );
    }

    #[test]
    fn mono_values_fill_all_channels_across_chunks() {
        let graph = lua::read(include_str!("../tests/fixtures/lua/engine/01-basic.lua")).unwrap();
        let (mut runtime, _) = LiveRuntime::new(compile(&graph).unwrap());
        let mut scratch = [0.0; CHUNK_FRAMES];
        let mut right = [0.0; CHUNK_FRAMES];
        let mut output = vec![0.0_f32; 301 * 2];
        fill_interleaved(&mut runtime, &mut output, 2, &mut scratch, &mut right);
        assert!(output.iter().all(|sample| *sample == 0.125));
        runtime.master.store(0, Ordering::Relaxed);
        fill_interleaved(&mut runtime, &mut output, 2, &mut scratch, &mut right);
        assert!(output.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn integer_conversion_and_sine_phase_cross_chunk_boundary() {
        let graph = lua::read(include_str!("../tests/fixtures/lua/engine/08-sine.lua")).unwrap();
        let (mut runtime, _) = LiveRuntime::new(compile(&graph).unwrap());
        let mut scratch = [0.0; CHUNK_FRAMES];
        let mut right = [0.0; CHUNK_FRAMES];
        let mut output = vec![0_i16; CHUNK_FRAMES + 4];
        fill_interleaved(&mut runtime, &mut output, 1, &mut scratch, &mut right);
        assert_eq!(output[0], 0);
        assert!((i32::from(output[1]) - 8192).abs() <= 1);
        assert_eq!(output[CHUNK_FRAMES], 0);
        assert!((i32::from(output[CHUNK_FRAMES + 1]) - 8192).abs() <= 1);
    }

    #[test]
    fn timestamped_midi_renders_through_real_chunked_output_boundary() {
        let graph = lua::read(include_str!(
            "../tests/fixtures/lua/engine/47-device-timed-midi.lua"
        ))
        .unwrap();
        let machine = compile(&graph).unwrap();
        let (producer, mut consumer) = live_note_queue(&machine, 0);
        let mut midi = TimedMidiRouter::new(&machine, producer, 48_000, 3).unwrap();
        for (time, message) in [
            (0, [0x90, 69, 100]),
            (5_355, [0x90, 81, 100]),
            (5_980, [0x80, 81, 0]),
            (6_300, [0x80, 69, 0]),
        ] {
            assert_eq!(midi.dispatch(time, &message), Ok(true));
        }
        let (mut runtime, _) = LiveRuntime::new(machine);
        let mut reference = compile(&graph).unwrap();
        let mut plan = TimedNotePlan::prepare(
            &reference,
            0,
            &[
                TimedNoteState {
                    frame: 3,
                    channel: 1,
                    pitch_hz: 440.0,
                    gate: true,
                },
                TimedNoteState {
                    frame: 260,
                    channel: 1,
                    pitch_hz: 880.0,
                    gate: true,
                },
                TimedNoteState {
                    frame: 290,
                    channel: 1,
                    pitch_hz: 440.0,
                    gate: true,
                },
                TimedNoteState {
                    frame: 305,
                    channel: 1,
                    pitch_hz: 440.0,
                    gate: false,
                },
            ],
        )
        .unwrap();
        let mut expected = [0.0; 300];
        plan.render_next(&mut reference, &mut expected).unwrap();
        let mut output = [f64::NAN; 600];
        let mut scratch = [0.0; CHUNK_FRAMES];
        let mut active = true;
        let errors = AtomicU64::new(0);
        fill_interleaved_timed(
            &mut runtime,
            &mut consumer,
            &mut active,
            &mut output,
            2,
            &mut scratch,
            &errors,
        );
        for (frame, pair) in output.chunks_exact(2).enumerate() {
            assert!((pair[0] - expected[frame]).abs() < 1e-12, "frame {frame}");
            assert_eq!(pair[0], pair[1]);
        }
        assert_eq!(midi.first_unrendered_frame(), 300);
        assert_eq!(errors.load(Ordering::Relaxed), 0);

        assert_eq!(midi.dispatch(7_000, &[0xB0, 7, 127]), Ok(true));
        reference
            .control_handle("level")
            .unwrap()
            .publish(1.0)
            .unwrap();
        let mut next_expected = [0.0; 16];
        plan.render_next(&mut reference, &mut next_expected)
            .unwrap();
        let mut next = [f64::NAN; 16];
        fill_interleaved_timed(
            &mut runtime,
            &mut consumer,
            &mut active,
            &mut next,
            1,
            &mut scratch,
            &errors,
        );
        for (frame, actual) in next.iter().enumerate() {
            assert!(
                (actual - next_expected[frame]).abs() < 1e-12,
                "next frame {frame}"
            );
        }
        assert_eq!(midi.first_unrendered_frame(), 316);
        assert_eq!(errors.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn graph_replacement_disables_old_timed_queue_without_callback_drop() {
        let graph = lua::read(include_str!(
            "../tests/fixtures/lua/engine/47-device-timed-midi.lua"
        ))
        .unwrap();
        let machine = compile(&graph).unwrap();
        let (_, mut consumer) = live_note_queue(&machine, 0);
        let (mut runtime, control) = LiveRuntime::new(machine);
        let replacement =
            lua::read(include_str!("../tests/fixtures/lua/engine/01-basic.lua")).unwrap();
        control.submit(&replacement).unwrap();
        let mut active = true;
        let mut scratch = [0.0; CHUNK_FRAMES];
        let mut output = [f64::NAN; 16];
        let errors = AtomicU64::new(0);
        fill_interleaved_timed(
            &mut runtime,
            &mut consumer,
            &mut active,
            &mut output,
            1,
            &mut scratch,
            &errors,
        );
        assert_eq!(output, [0.125; 16]);
        assert!(!active);
        assert_eq!(errors.load(Ordering::Relaxed), 0);
        assert_eq!(consumer.cursor(), 0);
    }

    #[test]
    fn timed_midi_velocity_routes_through_explicit_graph_modulation() {
        let graph = lua::read(include_str!(
            "../tests/fixtures/lua/engine/50-midi-velocity.lua"
        ))
        .unwrap();
        let messages = [
            (0, [0x90, 69, 64]),
            (42, [0x90, 69, 32]),
            (84, [0x90, 81, 127]),
            (167, [0x80, 81, 0]),
            (250, [0x80, 69, 0]),
        ];
        let machine = compile(&graph).unwrap();
        let (producer, mut consumer) = live_note_queue(&machine, 0);
        let mut midi = TimedMidiRouter::new(&machine, producer, 48_000, 3).unwrap();
        for (time, message) in messages {
            assert_eq!(midi.dispatch(time, &message), Ok(true));
        }
        let (mut runtime, _) = LiveRuntime::new(machine);
        let mut whole = [f64::NAN; 20];
        let mut scratch = [0.0; CHUNK_FRAMES];
        let mut active = true;
        let errors = AtomicU64::new(0);
        fill_interleaved_timed(
            &mut runtime,
            &mut consumer,
            &mut active,
            &mut whole,
            1,
            &mut scratch,
            &errors,
        );
        assert_eq!(errors.load(Ordering::Relaxed), 0);
        let mut envelope = 0.0;
        let mut slewed_velocity = 0.0;
        for (frame, sample) in whole.iter().enumerate() {
            let cycles = if frame < 7 {
                440.0 * frame as f64
            } else if frame < 11 {
                440.0 * 7.0 + 880.0 * (frame - 7) as f64
            } else {
                440.0 * 7.0 + 880.0 * 4.0 + 440.0 * (frame - 11) as f64
            };
            let velocity: f64 = match frame {
                0..=2 => 1.0,
                3..=4 => 64.0 / 127.0,
                5..=6 | 11.. => 32.0 / 127.0,
                7..=10 => 1.0,
            };
            let gate_open = (3..15).contains(&frame);
            envelope += if gate_open { 0.01 } else { 0.005 } * (f64::from(gate_open) - envelope);
            slewed_velocity += 0.01 * (velocity - slewed_velocity);
            let expected = 0.25
                * envelope
                * slewed_velocity
                * (std::f64::consts::TAU * cycles / 48_000.0).sin();
            assert!(
                (sample - expected).abs() < 1e-12,
                "frame {frame}: {sample} != {expected}"
            );
        }

        let mut split_machine = compile(&graph).unwrap();
        let (producer, mut split_consumer) = live_note_queue(&split_machine, 0);
        let mut split_midi = TimedMidiRouter::new(&split_machine, producer, 48_000, 3).unwrap();
        for (time, message) in messages {
            assert_eq!(split_midi.dispatch(time, &message), Ok(true));
        }
        let mut a = [0.0; 6];
        let mut b = [0.0; 6];
        let mut c = [0.0; 8];
        split_consumer
            .render_next(&mut split_machine, &mut a)
            .unwrap();
        split_consumer
            .render_next(&mut split_machine, &mut b)
            .unwrap();
        split_consumer
            .render_next(&mut split_machine, &mut c)
            .unwrap();
        assert_eq!(whole[..6], a);
        assert_eq!(whole[6..12], b);
        assert_eq!(whole[12..], c);
    }

    #[test]
    fn playable_note_edges_do_not_jump_at_gate_changes() {
        for script in [
            include_str!("../tests/fixtures/lua/engine/50-midi-velocity.lua"),
            include_str!("../tests/fixtures/lua/engine/53-tui-keys.lua"),
        ] {
            let graph = lua::read(script).unwrap();
            let mut machine = compile(&graph).unwrap();
            let (producer, mut consumer) = live_note_queue(&machine, 0);
            let mut midi = TimedMidiRouter::new(&machine, producer, 48_000, 3).unwrap();
            assert_eq!(midi.dispatch(0, &[0x90, 69, 127]), Ok(true));
            assert_eq!(midi.dispatch(50_000, &[0x80, 69, 0]), Ok(true));

            let mut samples = [0.0; 4096];
            for chunk in samples.chunks_mut(1024) {
                consumer.render_next(&mut machine, chunk).unwrap();
            }
            let release_frame = 2403;
            assert!(
                samples[release_frame - 100..release_frame]
                    .iter()
                    .any(|sample| sample.abs() > 0.2)
            );
            for edge in [3, release_frame] {
                let step = (samples[edge] - samples[edge - 1]).abs();
                assert!(step < 0.02, "frame {edge}: edge jump {step}");
            }
            assert!(samples[4095].abs() < 0.001);
        }
    }
}
