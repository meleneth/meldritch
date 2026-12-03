//! Shared authored pattern state and audio-domain sequencer transport.

use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use crate::event_bridge::{EventKind, EventPayload, EventSource};

/// Bounded prepared capacity; interfaces are free to project smaller viewports.
pub const MAX_TRACKS: usize = 32;
pub const MAX_STEPS: usize = 128;
/// Index 255 remains the lock-free "none" sentinel.
pub const MAX_PATTERNS: usize = 255;
const NONE: u8 = u8::MAX;
pub const MAX_NOTE_EVENTS: usize = 256;
pub const MAX_NOTE_VOICES: usize = 4;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct NoteEvent {
    pub id: u32,
    pub step: u8,
    pub pitch: u8,
    pub velocity: u8,
    pub duration: u8,
    pub legato: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct NoteEditorSettings {
    pub mono: bool,
    pub keyed: bool,
    pub tonic: u8,
    pub minor: bool,
    pub transpose: i8,
    pub clock_divider: Option<u8>,
}

impl NoteEditorSettings {
    const MAJOR: [i16; 7] = [0, 2, 4, 5, 7, 9, 11];
    const MINOR: [i16; 7] = [0, 2, 3, 5, 7, 8, 10];

    fn scale(self) -> [i16; 7] {
        if self.minor { Self::MINOR } else { Self::MAJOR }
    }

    // Keep the octave relative to C when lifting MIDI notes into degree space.
    pub(crate) fn degree(self, midi: u8) -> Option<i16> {
        let relative = i16::from(midi) - i16::from(self.tonic);
        let pitch_class = relative.rem_euclid(12);
        self.scale()
            .iter()
            .position(|&pitch| pitch == pitch_class)
            .map(|degree| relative.div_euclid(12) * 7 + degree as i16)
    }

    pub(crate) fn pitch(self, degree: i16) -> Option<u8> {
        let midi = i16::from(self.tonic)
            + degree.div_euclid(7) * 12
            + self.scale()[degree.rem_euclid(7) as usize];
        u8::try_from(midi).ok().filter(|&midi| midi < 128)
    }
}

#[derive(Clone, Copy, Debug)]
struct NoteEditor {
    reference: NoteEditorSettings,
    settings: NoteEditorSettings,
}

#[derive(Clone, Debug)]
struct LogicalTrackGroup {
    tracks: Vec<usize>,
    default_pitch: Option<u8>,
}

#[derive(Clone, Copy, Debug)]
pub struct Pattern {
    pub velocities: [[f32; MAX_STEPS]; MAX_TRACKS],
    pub pitches_hz: [[f32; MAX_STEPS]; MAX_TRACKS],
    pub gates: [[f32; MAX_STEPS]; MAX_TRACKS],
    /// Stable displacement from the nominal step in fractions of one step.
    /// Negative values are scheduled with one-step lookahead.
    pub offsets: [[f32; MAX_STEPS]; MAX_TRACKS],
    /// Authored loop length for each track. The executor wraps every track
    /// independently; this is musical state, not a viewport size.
    pub lengths: [u8; MAX_TRACKS],
    /// Tracks compiled from bounded logical note lanes. Scene changes insert
    /// one low sample before their first note so envelopes retrigger cleanly.
    pub note_tracks: [bool; MAX_TRACKS],
    clock_dividers: [Option<u8>; MAX_TRACKS],
}

impl Default for Pattern {
    fn default() -> Self {
        Self {
            velocities: [[0.0; MAX_STEPS]; MAX_TRACKS],
            pitches_hz: [[440.0; MAX_STEPS]; MAX_TRACKS],
            gates: [[0.5; MAX_STEPS]; MAX_TRACKS],
            offsets: [[0.0; MAX_STEPS]; MAX_TRACKS],
            lengths: [16; MAX_TRACKS],
            note_tracks: [false; MAX_TRACKS],
            clock_dividers: [None; MAX_TRACKS],
        }
    }
}

#[derive(Debug)]
struct PublishedPattern {
    names: Vec<String>,
    authored: Vec<Pattern>,
    memberships: Vec<[u8; MAX_TRACKS]>,
    note_events: BTreeMap<(usize, usize), Vec<NoteEvent>>,
    note_editors: BTreeMap<usize, NoteEditor>,
    pending_revision: bool,
}

#[derive(Clone, Debug, Default)]
struct TimelineArrangement {
    name: String,
    entries: Vec<(u64, usize)>,
    stop_step: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArrangementStatus {
    pub name: String,
    pub current_section: String,
    pub upcoming_section: Option<String>,
    pub current_scene: String,
    pub pending_scene: Option<String>,
    pub bar: u64,
    pub beat: u32,
    pub total_bars: Option<u64>,
    pub finished: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipStatus {
    pub track: String,
    pub clip: Option<String>,
    pub position: usize,
    pub length: usize,
}

/// Control-side state shared by Lua, TUI, MIDI and the compiled audio runtime.
#[derive(Debug)]
pub struct SequencerControl {
    pub name: String,
    pub steps: usize,
    pub steps_per_beat: u32,
    pub bpm: std::sync::atomic::AtomicU64,
    track_names: Mutex<Vec<String>>,
    track_count: AtomicU8,
    pattern: Mutex<PublishedPattern>,
    logical_tracks: Mutex<BTreeMap<usize, LogicalTrackGroup>>,
    command: AtomicU8,
    playing: AtomicBool,
    current_step: AtomicU8,
    active_pattern: AtomicU8,
    queued_pattern: AtomicU8,
    viewed_pattern: AtomicU8,
    muted: [AtomicBool; MAX_TRACKS],
    soloed: [AtomicBool; MAX_TRACKS],
    selected_track: AtomicU8,
    selected_step: AtomicU8,
    step_bank: AtomicU8,
    step_zoom: AtomicU8,
    key_root: AtomicU8,
    key_track: AtomicU8,
    status: Mutex<String>,
    arrangement: Mutex<Vec<(usize, u32)>>,
    timeline: Mutex<TimelineArrangement>,
    timeline_section: AtomicU8,
    scene_quantization: AtomicU8,
    queued_clips: [AtomicU8; MAX_TRACKS],
    active_clip_overrides: [AtomicU8; MAX_TRACKS],
    clip_quantizations: [AtomicU8; MAX_TRACKS],
    clip_positions: [AtomicU8; MAX_TRACKS],
    arrangement_finished: AtomicBool,
    position_steps: std::sync::atomic::AtomicU64,
    events: Arc<EventSource>,
}

impl SequencerControl {
    pub fn new(
        name: String,
        bpm: f64,
        steps: usize,
        steps_per_beat: u32,
    ) -> Result<Arc<Self>, String> {
        if !(1..=MAX_STEPS).contains(&steps) {
            return Err(format!("sequencer steps must be 1..={MAX_STEPS}"));
        }
        if steps_per_beat == 0 || !bpm.is_finite() || bpm <= 0.0 {
            return Err("sequencer requires positive BPM and resolution".into());
        }
        let events = EventSource::new(
            name.clone(),
            &[
                EventKind::StepAdvanced,
                EventKind::NoteOn,
                EventKind::NoteOff,
                EventKind::VoiceTriggered,
                EventKind::PatternChanged,
            ],
        );
        let mut initial = Pattern::default();
        initial.lengths.fill(steps as u8);
        Ok(Arc::new(Self {
            name,
            steps,
            steps_per_beat,
            bpm: std::sync::atomic::AtomicU64::new(bpm.to_bits()),
            track_names: Mutex::new(Vec::new()),
            track_count: AtomicU8::new(0),
            pattern: Mutex::new(PublishedPattern {
                names: vec!["Default".into()],
                authored: vec![initial],
                memberships: vec![[0; MAX_TRACKS]],
                note_events: BTreeMap::new(),
                note_editors: BTreeMap::new(),
                pending_revision: true,
            }),
            logical_tracks: Mutex::new(BTreeMap::new()),
            command: AtomicU8::new(1),
            playing: AtomicBool::new(true),
            current_step: AtomicU8::new(0),
            active_pattern: AtomicU8::new(0),
            queued_pattern: AtomicU8::new(NONE),
            viewed_pattern: AtomicU8::new(0),
            muted: std::array::from_fn(|_| AtomicBool::new(false)),
            soloed: std::array::from_fn(|_| AtomicBool::new(false)),
            selected_track: AtomicU8::new(0),
            selected_step: AtomicU8::new(0),
            step_bank: AtomicU8::new(0),
            step_zoom: AtomicU8::new(1),
            key_root: AtomicU8::new(36),
            key_track: AtomicU8::new(0),
            status: Mutex::new("Ready".into()),
            arrangement: Mutex::new(Vec::new()),
            timeline: Mutex::new(TimelineArrangement::default()),
            timeline_section: AtomicU8::new(0),
            scene_quantization: AtomicU8::new(0),
            queued_clips: std::array::from_fn(|_| AtomicU8::new(NONE)),
            active_clip_overrides: std::array::from_fn(|_| AtomicU8::new(NONE)),
            clip_quantizations: std::array::from_fn(|_| AtomicU8::new(0)),
            clip_positions: std::array::from_fn(|_| AtomicU8::new(0)),
            arrangement_finished: AtomicBool::new(false),
            position_steps: std::sync::atomic::AtomicU64::new(0),
            events,
        }))
    }
    pub fn add_track(&self, name: String) -> Result<usize, String> {
        let mut names = self
            .track_names
            .lock()
            .map_err(|_| "sequencer track state poisoned")?;
        if names.len() >= MAX_TRACKS {
            return Err(format!("sequencer permits at most {MAX_TRACKS} tracks"));
        }
        if names.iter().any(|n| n == &name) {
            return Err(format!("duplicate sequencer track '{name}'"));
        }
        names.push(name);
        self.track_count.store(names.len() as u8, Ordering::Release);
        Ok(names.len() - 1)
    }
    pub fn track_names(&self) -> Vec<String> {
        self.track_names
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }
    pub fn track_count(&self) -> usize {
        usize::from(self.track_count.load(Ordering::Acquire))
    }
    pub fn set_steps(&self, track: usize, values: &[f32]) -> Result<(), String> {
        self.set_pattern_steps(self.viewed_pattern(), track, values)
    }
    pub fn define_pattern(&self, name: String) -> Result<usize, String> {
        if name.is_empty() {
            return Err("pattern name must be nonempty".into());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        if let Some(index) = state.names.iter().position(|candidate| candidate == &name) {
            return Ok(index);
        }
        if state.names.len() == 1 && state.names[0] == "Default" {
            state.names[0] = name;
            return Ok(0);
        }
        if state.names.len() >= MAX_PATTERNS {
            return Err(format!("sequencer permits at most {MAX_PATTERNS} patterns"));
        }
        state.names.push(name);
        let mut pattern = Pattern::default();
        pattern.lengths.fill(self.steps as u8);
        state.authored.push(pattern);
        let index = state.authored.len() as u8 - 1;
        state.memberships.push([index; MAX_TRACKS]);
        Ok(state.names.len() - 1)
    }
    pub fn pattern_names(&self) -> Vec<String> {
        self.pattern
            .lock()
            .map(|s| s.names.clone())
            .unwrap_or_default()
    }

    pub fn set_scene_membership(
        &self,
        scene: usize,
        clips: &[(usize, Option<usize>)],
    ) -> Result<(), String> {
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        if scene >= state.authored.len()
            || clips.iter().any(|(track, clip)| {
                *track >= self.track_count()
                    || clip.is_some_and(|clip| clip >= state.authored.len())
            })
        {
            return Err("scene membership references an unknown scene, track, or clip".into());
        }
        let membership = state.memberships.get_mut(scene).ok_or("unknown scene")?;
        membership.fill(NONE);
        for (track, clip) in clips {
            membership[*track] = clip.map_or(NONE, |clip| clip as u8);
        }
        Ok(())
    }

    pub fn clip_status(&self) -> Vec<ClipStatus> {
        let Ok(state) = self.pattern.lock() else {
            return Vec::new();
        };
        let scene = self.active_pattern();
        let Some(membership) = state.memberships.get(scene) else {
            return Vec::new();
        };
        let tracks = self.track_names();
        tracks
            .into_iter()
            .enumerate()
            .map(|(track, name)| {
                let live = self.active_clip_overrides[track].load(Ordering::Acquire);
                let clip = if live == NONE {
                    membership[track]
                } else {
                    live
                };
                let source = (clip != NONE).then_some(usize::from(clip));
                let length = source
                    .and_then(|clip| state.authored.get(clip))
                    .map_or(1, |pattern| usize::from(pattern.lengths[track]).max(1));
                ClipStatus {
                    track: name,
                    clip: source
                        .and_then(|clip| state.names.get(clip))
                        .map(|name| name.strip_prefix("clip:").unwrap_or(name).to_owned()),
                    position: usize::from(self.clip_positions[track].load(Ordering::Acquire)) + 1,
                    length,
                }
            })
            .collect()
    }

    pub fn queue_clip(
        &self,
        track: usize,
        pattern: usize,
        quantization: usize,
    ) -> Result<(), String> {
        let state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        if track >= self.track_count()
            || pattern >= state.authored.len()
            || quantization == 0
            || quantization > MAX_STEPS
        {
            return Err(format!(
                "clip launch requires a known track and clip with quantization in 1..={MAX_STEPS}"
            ));
        }
        self.clip_quantizations[track].store(quantization as u8, Ordering::Release);
        self.queued_clips[track].store(pattern as u8, Ordering::Release);
        self.set_status(format!(
            "Clip queued: {} / {}",
            self.track_names()[track],
            state.names[pattern]
        ));
        Ok(())
    }

    pub fn queued_clip(&self, track: usize) -> Option<usize> {
        self.queued_clips.get(track).and_then(|value| {
            let value = value.load(Ordering::Acquire);
            (value != NONE).then_some(usize::from(value))
        })
    }

    pub fn active_clip(&self, track: usize) -> Option<usize> {
        if track >= self.track_count() {
            return None;
        }
        let live = self.active_clip_overrides[track].load(Ordering::Acquire);
        if live != NONE {
            return Some(usize::from(live));
        }
        let state = self.pattern.lock().ok()?;
        let clip = *state.memberships.get(self.active_pattern())?.get(track)?;
        (clip != NONE).then_some(usize::from(clip))
    }

    pub fn clip_choices(&self, track: usize) -> Vec<usize> {
        if track >= self.track_count() {
            return Vec::new();
        }
        let Ok(timeline) = self.timeline.lock() else {
            return Vec::new();
        };
        let scene_patterns: Vec<_> = timeline.entries.iter().map(|(_, scene)| *scene).collect();
        drop(timeline);
        let Ok(state) = self.pattern.lock() else {
            return Vec::new();
        };
        let mut choices = Vec::new();
        for scene in scene_patterns {
            let Some(membership) = state.memberships.get(scene) else {
                continue;
            };
            let clip = membership[track];
            if clip != NONE && !choices.contains(&usize::from(clip)) {
                choices.push(usize::from(clip));
            }
        }
        choices
    }
    pub fn set_pattern_steps(
        &self,
        pattern: usize,
        track: usize,
        values: &[f32],
    ) -> Result<(), String> {
        if values.is_empty() || values.len() > MAX_STEPS {
            return Err(format!("pattern row length must be 1..={MAX_STEPS}"));
        }
        if values
            .iter()
            .any(|velocity| !velocity.is_finite() || !(0.0..=1.0).contains(velocity))
        {
            return Err("step velocities must be finite values in 0..1".into());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let target = state.authored.get_mut(pattern).ok_or("unknown pattern")?;
        if track >= self.track_names().len() {
            return Err("track is out of range".into());
        }
        target.velocities[track].fill(0.0);
        target.offsets[track].fill(0.0);
        target.velocities[track][..values.len()].copy_from_slice(values);
        target.lengths[track] = values.len() as u8;
        state.pending_revision = true;
        Ok(())
    }
    pub fn set_pattern_offsets(
        &self,
        pattern: usize,
        track: usize,
        values: &[f32],
    ) -> Result<(), String> {
        if track >= self.track_names().len() {
            return Err("track is out of range".into());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let target = state.authored.get_mut(pattern).ok_or("unknown pattern")?;
        let length = usize::from(target.lengths[track]);
        if values.len() != length
            || values
                .iter()
                .any(|offset| !offset.is_finite() || !(-0.49..=0.49).contains(offset))
        {
            return Err(format!(
                "timing offsets must match the track length and be finite step fractions in -0.49..0.49"
            ));
        }
        target.offsets[track].fill(0.0);
        target.offsets[track][..length].copy_from_slice(values);
        state.pending_revision = true;
        Ok(())
    }
    pub fn set_pattern_notes(
        &self,
        pattern: usize,
        track: usize,
        pitches: &[f32],
        gates: &[f32],
        velocities: &[f32],
    ) -> Result<(), String> {
        if pitches.is_empty()
            || pitches.len() > MAX_STEPS
            || gates.len() != pitches.len()
            || velocities.len() != pitches.len()
        {
            return Err(format!(
                "melodic pattern requires 1..={MAX_STEPS} equally sized pitch, gate, and velocity values"
            ));
        }
        if pitches
            .iter()
            .any(|v| !v.is_finite() || *v < 1.0 || *v > 24_000.0)
        {
            return Err("step pitches must be finite values in 1..24000 Hz".into());
        }
        if gates
            .iter()
            .any(|v| !v.is_finite() || !(0.0..=MAX_STEPS as f32).contains(v))
        {
            return Err(format!(
                "step gates must be finite durations in 0..={MAX_STEPS} steps"
            ));
        }
        self.set_pattern_steps(pattern, track, velocities)?;
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let target = state.authored.get_mut(pattern).ok_or("unknown pattern")?;
        target.pitches_hz[track][..pitches.len()].copy_from_slice(pitches);
        target.gates[track][..gates.len()].copy_from_slice(gates);
        target.lengths[track] = pitches.len() as u8;
        state.pending_revision = true;
        Ok(())
    }

    pub fn set_note_events(
        &self,
        pattern: usize,
        tracks: &[usize],
        length: usize,
        events: &[NoteEvent],
    ) -> Result<(), String> {
        if tracks.is_empty() || tracks.len() > MAX_NOTE_VOICES {
            return Err(format!(
                "piano roll requires 1..={MAX_NOTE_VOICES} sequencer voices"
            ));
        }
        if !(1..=MAX_STEPS).contains(&length) || events.len() > MAX_NOTE_EVENTS {
            return Err(format!(
                "piano roll requires 1..={MAX_STEPS} steps and at most {MAX_NOTE_EVENTS} notes"
            ));
        }
        let track_count = self.track_count();
        if tracks.iter().any(|track| *track >= track_count) {
            return Err("piano roll references an unknown sequencer voice".into());
        }
        if self
            .logical_tracks
            .lock()
            .map_err(|_| "sequencer logical track state poisoned")?
            .get(&tracks[0])
            .is_some_and(|group| group.tracks != tracks)
        {
            return Err("logical note track voice membership changed".into());
        }
        let mut ids = std::collections::BTreeSet::new();
        if events.iter().any(|event| {
            event.id == 0
                || !ids.insert(event.id)
                || usize::from(event.step) >= length
                || event.velocity == 0
                || event.duration == 0
                || usize::from(event.step) + usize::from(event.duration) > length
        }) {
            return Err("notes require unique positive IDs, MIDI pitch 0..127, velocity 1..127, and a positive duration contained by the pattern".into());
        }

        let mut ordered = events.to_vec();
        ordered.sort_by_key(|event| (event.step, event.id));
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let editor = state.note_editors.get(&tracks[0]).copied();
        let target = state.authored.get_mut(pattern).ok_or("unknown pattern")?;
        Self::write_note_lanes(target, tracks, length, &ordered, editor)?;
        state.note_events.insert((pattern, tracks[0]), ordered);
        state.pending_revision = true;
        drop(state);
        let mut logical_tracks = self
            .logical_tracks
            .lock()
            .map_err(|_| "sequencer logical track state poisoned")?;
        let group = logical_tracks
            .entry(tracks[0])
            .or_insert_with(|| LogicalTrackGroup {
                tracks: tracks.to_vec(),
                default_pitch: None,
            });
        if group.default_pitch.is_none() {
            group.default_pitch = events.first().map(|event| event.pitch);
        }
        Ok(())
    }

    fn write_note_lanes(
        target: &mut Pattern,
        tracks: &[usize],
        length: usize,
        events: &[NoteEvent],
        editor: Option<NoteEditor>,
    ) -> Result<(), String> {
        let voice_count = if editor.is_some_and(|editor| editor.settings.mono) {
            1
        } else {
            tracks.len()
        };
        let mut available = vec![0usize; tracks.len()];
        let mut active = vec![None::<(usize, usize)>; tracks.len()];
        let mut assignments = Vec::<(usize, NoteEvent, usize)>::with_capacity(events.len());
        for event in events {
            let start = usize::from(event.step);
            let voice = if let Some(voice) = available
                .iter()
                .take(voice_count)
                .position(|available| *available <= start)
            {
                voice
            } else if editor.is_some_and(|editor| editor.settings.mono) {
                return Err(format!(
                    "Mono requires non-overlapping notes (step {})",
                    start + 1
                ));
            } else {
                let Some((voice, (_, previous))) = active
                    .iter()
                    .enumerate()
                    .filter_map(|(voice, active)| active.map(|active| (voice, active)))
                    .min_by_key(|(voice, (started, _))| (*started, *voice))
                else {
                    return Err("piano roll voice allocator has no active voice".into());
                };
                let previous_start = usize::from(assignments[previous].1.step);
                if previous_start == start {
                    return Err(format!(
                        "piano roll chord at step {} exceeds its {} simultaneous voices",
                        start + 1,
                        voice_count
                    ));
                }
                assignments[previous].2 = start - previous_start;
                voice
            };
            available[voice] = start + usize::from(event.duration);
            let assignment = assignments.len();
            active[voice] = Some((start, assignment));
            assignments.push((voice, *event, usize::from(event.duration)));
        }

        let assignments = assignments
            .into_iter()
            .map(|(voice, event, duration)| {
                let pitch = if let Some(editor) = editor.filter(|editor| editor.settings.keyed) {
                    editor
                        .reference
                        .degree(event.pitch)
                        .filter(|&degree| editor.settings.pitch(degree).is_some())
                        .and_then(|degree| {
                            editor
                                .settings
                                .pitch(degree + i16::from(editor.settings.transpose))
                        })
                        .ok_or_else(|| {
                            format!("Note {} falls outside the key or MIDI range", event.id)
                        })?
                } else {
                    event.pitch
                };
                Ok((voice, event, duration, pitch))
            })
            .collect::<Result<Vec<_>, String>>()?;
        for &track in tracks {
            target.velocities[track].fill(0.0);
            target.pitches_hz[track].fill(440.0);
            target.gates[track].fill(0.5);
            target.offsets[track].fill(0.0);
            target.lengths[track] = length as u8;
            target.note_tracks[track] = true;
            target.clock_dividers[track] = editor.and_then(|editor| editor.settings.clock_divider);
        }
        for (voice, event, sounding_duration, pitch) in assignments {
            let track = tracks[voice];
            let step = usize::from(event.step);
            target.pitches_hz[track][step] =
                (440.0 * 2.0_f64.powf((f64::from(pitch) - 69.0) / 12.0)) as f32;
            target.velocities[track][step] = f32::from(event.velocity) / 127.0;
            target.gates[track][step] = sounding_duration as f32;
        }
        Ok(())
    }

    pub(crate) fn note_editor(
        &self,
        track: usize,
    ) -> Option<(NoteEditorSettings, NoteEditorSettings)> {
        let state = self.pattern.lock().ok()?;
        let editor = state.note_editors.get(&track)?;
        Some((editor.reference, editor.settings))
    }

    pub(crate) fn initialize_note_editor_lengths(&self, tracks: &[usize], default_length: usize) {
        if let Ok(mut state) = self.pattern.lock() {
            for index in 0..state.authored.len() {
                if !state.note_events.contains_key(&(index, tracks[0])) {
                    for &track in tracks {
                        state.authored[index].lengths[track] = default_length as u8;
                    }
                    state.pending_revision = true;
                }
            }
        }
    }

    pub(crate) fn lock_note_editor_length(
        &self,
        tracks: &[usize],
        length: usize,
    ) -> Result<(), String> {
        if !(1..=MAX_STEPS).contains(&length) {
            return Err("Invalid step count".into());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        if state
            .note_events
            .iter()
            .filter(|((_, track), _)| *track == tracks[0])
            .flat_map(|(_, events)| events)
            .any(|note| usize::from(note.step) + usize::from(note.duration) > length)
        {
            return Err("Remove or shorten notes outside the new step count first".into());
        }
        for pattern in &mut state.authored {
            for &track in tracks {
                pattern.lengths[track] = length as u8;
            }
        }
        state.pending_revision = true;
        Ok(())
    }

    pub(crate) fn initialize_note_editor(&self, tracks: &[usize]) {
        if self.note_editor(tracks[0]).is_some() {
            return;
        }
        let settings = self.pattern.lock().ok().and_then(|state| {
            let pitches = state
                .note_events
                .iter()
                .filter(|((_, track), _)| *track == tracks[0])
                .flat_map(|(_, events)| events.iter().map(|note| note.pitch))
                .collect::<std::collections::BTreeSet<_>>();
            (0..24)
                .map(|key| NoteEditorSettings {
                    tonic: key % 12,
                    minor: key >= 12,
                    keyed: true,
                    ..Default::default()
                })
                .find(|settings| {
                    pitches
                        .iter()
                        .all(|&pitch| settings.degree(pitch).is_some())
                })
        });
        if let Some(settings) = settings {
            let _ = self.configure_note_editor(tracks, settings);
        }
    }

    pub(crate) fn configure_note_editor(
        &self,
        tracks: &[usize],
        settings: NoteEditorSettings,
    ) -> Result<(), String> {
        if tracks.is_empty()
            || settings.tonic >= 12
            || !(-7..=7).contains(&settings.transpose)
            || settings
                .clock_divider
                .is_some_and(|divisor| !(1..=16).contains(&divisor))
        {
            return Err("Invalid note editor settings".into());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let previous = state.note_editors.get(&tracks[0]);
        let reference = previous
            .filter(|editor| editor.settings.keyed)
            .map_or(settings, |editor| editor.reference);
        let editor = NoteEditor {
            reference,
            settings,
        };
        let mut revisions = Vec::new();
        for (&(index, track), notes) in &state.note_events {
            if track != tracks[0] {
                continue;
            }
            let mut pattern = state.authored[index];
            let length = usize::from(pattern.lengths[track]);
            Self::write_note_lanes(&mut pattern, tracks, length, notes, Some(editor))?;
            revisions.push((index, pattern));
        }
        for (index, pattern) in revisions {
            state.authored[index] = pattern;
        }
        state.note_editors.insert(tracks[0], editor);
        state.pending_revision = true;
        Ok(())
    }

    pub(crate) fn note_editor_position(&self, track: usize) -> u8 {
        self.clip_positions[track].load(Ordering::Acquire)
    }

    pub fn note_events(&self, pattern: usize, first_track: usize) -> Vec<NoteEvent> {
        self.pattern
            .lock()
            .ok()
            .and_then(|state| state.note_events.get(&(pattern, first_track)).cloned())
            .unwrap_or_default()
    }

    pub fn pattern_length(&self, pattern: usize, track: usize) -> Option<usize> {
        if track >= MAX_TRACKS {
            return None;
        }
        self.pattern
            .lock()
            .ok()
            .and_then(|state| {
                state
                    .authored
                    .get(pattern)
                    .map(|pattern| pattern.lengths[track])
            })
            .map(usize::from)
    }

    pub(crate) fn logical_note_tracks(&self) -> BTreeMap<usize, Vec<usize>> {
        self.logical_tracks
            .lock()
            .map(|groups| {
                groups
                    .iter()
                    .map(|(&first, group)| (first, group.tracks.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn logical_track(&self, first_track: usize) -> Option<LogicalTrackGroup> {
        self.logical_tracks
            .lock()
            .ok()
            .and_then(|groups| groups.get(&first_track).cloned())
    }

    fn midi_pitch(frequency: f32) -> u8 {
        (69.0 + 12.0 * (frequency / 440.0).log2())
            .round()
            .clamp(0.0, 127.0) as u8
    }

    fn toggle_logical_note(
        &self,
        pattern: usize,
        track: usize,
        step: usize,
    ) -> Result<bool, String> {
        let Some(group) = self.logical_track(track) else {
            return Ok(false);
        };
        let length = self
            .pattern_length(pattern, track)
            .ok_or_else(|| "unknown logical note pattern".to_owned())?;
        if step >= length {
            return Err("sequencer step is beyond the pattern length".into());
        }
        let mut events = self.note_events(pattern, track);
        if events.iter().any(|event| usize::from(event.step) == step) {
            events.retain(|event| usize::from(event.step) != step);
        } else {
            let id = events
                .iter()
                .map(|event| event.id)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| "note ID space exhausted".to_owned())?;
            let fallback = self
                .pattern_at(pattern)
                .map(|pattern| Self::midi_pitch(pattern.pitches_hz[track][step]));
            events.push(NoteEvent {
                id,
                step: step as u8,
                pitch: group.default_pitch.or(fallback).unwrap_or(60),
                velocity: 127,
                duration: 1,
                legato: false,
            });
        }
        self.set_note_events(pattern, &group.tracks, length, &events)?;
        Ok(true)
    }

    pub fn edit_note_events<F>(
        &self,
        pattern: usize,
        tracks: &[usize],
        length: usize,
        edit: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&mut Vec<NoteEvent>) -> Result<(), String>,
    {
        let mut events = self.note_events(pattern, tracks[0]);
        edit(&mut events)?;
        self.set_note_events(pattern, tracks, length, &events)
    }
    pub fn toggle(&self, track: usize, step: usize) -> Result<(), String> {
        if track >= self.track_names().len() || step >= MAX_STEPS {
            return Err("sequencer cell is out of range".into());
        }
        if self.toggle_logical_note(self.viewed_pattern(), track, step)? {
            return Ok(());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let viewed = self.viewed_pattern();
        let length = usize::from(state.authored[viewed].lengths[track]);
        if step >= length {
            return Err(format!(
                "step {} is beyond this track's {length}-step pattern",
                step + 1
            ));
        }
        let enabled = state.authored[viewed].velocities[track][step] <= 0.0;
        state.authored[viewed].velocities[track][step] = if enabled { 1.0 } else { 0.0 };
        state.pending_revision = true;
        self.set_status(format!(
            "{} step {} {}",
            self.track_names().get(track).cloned().unwrap_or_default(),
            step + 1,
            if enabled { "on" } else { "off" }
        ));
        Ok(())
    }
    pub fn toggle_pattern(&self, pattern: usize, track: usize, step: usize) -> Result<(), String> {
        if track >= self.track_names().len() || step >= MAX_STEPS {
            return Err("sequencer cell is out of range".into());
        }
        if self.toggle_logical_note(pattern, track, step)? {
            return Ok(());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let target = state.authored.get_mut(pattern).ok_or("unknown pattern")?;
        let length = usize::from(target.lengths[track]);
        if step >= length {
            return Err("sequencer step is beyond the pattern length".into());
        }
        target.velocities[track][step] = if target.velocities[track][step] > 0.0 {
            0.0
        } else {
            1.0
        };
        state.pending_revision = true;
        Ok(())
    }
    pub fn clear_track(&self, track: usize) -> Result<(), String> {
        if let Some(group) = self.logical_track(track) {
            let viewed = self.viewed_pattern();
            let length = self
                .pattern_length(viewed, track)
                .ok_or_else(|| "unknown logical note pattern".to_owned())?;
            self.set_note_events(viewed, &group.tracks, length, &[])?;
            self.set_status(format!(
                "Cleared {}",
                self.track_names().get(track).cloned().unwrap_or_default()
            ));
            return Ok(());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let viewed = self.viewed_pattern();
        let length = usize::from(state.authored[viewed].lengths[track]);
        state.authored[viewed].velocities[track][..length].fill(0.0);
        state.pending_revision = true;
        self.set_status(format!(
            "Cleared {}",
            self.track_names().get(track).cloned().unwrap_or_default()
        ));
        Ok(())
    }
    pub fn copy_pattern(&self, from: usize, to: usize) -> Result<(), String> {
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let source = *state.authored.get(from).ok_or("unknown source pattern")?;
        let target = state.authored.get_mut(to).ok_or("unknown target pattern")?;
        *target = source;
        let copied = state
            .note_events
            .iter()
            .filter(|((pattern, _), _)| *pattern == from)
            .map(|((_, track), events)| (*track, events.clone()))
            .collect::<Vec<_>>();
        state.note_events.retain(|(pattern, _), _| *pattern != to);
        for (track, events) in copied {
            state.note_events.insert((to, track), events);
        }
        state.pending_revision = true;
        Ok(())
    }
    pub fn copy_pattern_track(&self, from: usize, to: usize, track: usize) -> Result<(), String> {
        if track >= self.track_names().len() {
            return Err("track is out of range".into());
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let source = *state.authored.get(from).ok_or("unknown source pattern")?;
        let target = state.authored.get_mut(to).ok_or("unknown target pattern")?;
        target.velocities[track] = source.velocities[track];
        target.pitches_hz[track] = source.pitches_hz[track];
        target.gates[track] = source.gates[track];
        target.offsets[track] = source.offsets[track];
        target.lengths[track] = source.lengths[track];
        target.note_tracks[track] = source.note_tracks[track];
        let copied = state.note_events.get(&(from, track)).cloned();
        state.note_events.remove(&(to, track));
        if let Some(events) = copied {
            state.note_events.insert((to, track), events);
        }
        state.pending_revision = true;
        Ok(())
    }
    pub fn duplicate_pattern(&self, from: usize, name: String) -> Result<usize, String> {
        if self
            .pattern_names()
            .iter()
            .any(|candidate| candidate == &name)
        {
            return Err(format!("pattern '{name}' already exists"));
        }
        let target = self.define_pattern(name)?;
        self.copy_pattern(from, target)?;
        self.viewed_pattern.store(target as u8, Ordering::Release);
        Ok(target)
    }
    pub fn rotate_track(&self, track: usize, amount: i32) -> Result<(), String> {
        if track >= self.track_names().len() {
            return Err("track is out of range".into());
        }
        if let Some(group) = self.logical_track(track) {
            let viewed = self.viewed_pattern();
            let length = self
                .pattern_length(viewed, track)
                .ok_or_else(|| "unknown logical note pattern".to_owned())?;
            let mut events = self.note_events(viewed, track);
            for event in &mut events {
                event.step = (i32::from(event.step) + amount).rem_euclid(length as i32) as u8;
                let remaining = length - usize::from(event.step);
                event.duration = event.duration.min(remaining as u8);
            }
            return self.set_note_events(viewed, &group.tracks, length, &events);
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let viewed = self.viewed_pattern();
        let pattern = state
            .authored
            .get_mut(viewed)
            .ok_or("unknown viewed pattern")?;
        let length = usize::from(pattern.lengths[track]);
        if length == 0 {
            return Err("track pattern has no steps".into());
        }
        let right = amount.rem_euclid(length as i32) as usize;
        pattern.velocities[track][..length].rotate_right(right);
        pattern.pitches_hz[track][..length].rotate_right(right);
        pattern.gates[track][..length].rotate_right(right);
        pattern.offsets[track][..length].rotate_right(right);
        state.pending_revision = true;
        Ok(())
    }
    pub fn set_pattern_length(
        &self,
        pattern: usize,
        track: usize,
        length: usize,
    ) -> Result<(), String> {
        if !(1..=MAX_STEPS).contains(&length) {
            return Err(format!("pattern length must be 1..={MAX_STEPS}"));
        }
        if track >= self.track_names().len() {
            return Err("track is out of range".into());
        }
        if let Some(group) = self.logical_track(track) {
            let mut events = self.note_events(pattern, track);
            events.retain(|event| usize::from(event.step) < length);
            for event in &mut events {
                event.duration = event.duration.min((length - usize::from(event.step)) as u8);
            }
            return self.set_note_events(pattern, &group.tracks, length, &events);
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        state
            .authored
            .get_mut(pattern)
            .ok_or("unknown pattern")?
            .lengths[track] = length as u8;
        state.pending_revision = true;
        Ok(())
    }
    pub fn set_note(
        &self,
        track: usize,
        step: usize,
        pitch_hz: f32,
        velocity: f32,
        gate_steps: f32,
    ) -> Result<(), String> {
        if track >= self.track_count() || step >= MAX_STEPS {
            return Err("sequencer note target is out of range".into());
        }
        if !pitch_hz.is_finite()
            || !(1.0..=24_000.0).contains(&pitch_hz)
            || !velocity.is_finite()
            || !(0.0..=1.0).contains(&velocity)
            || !gate_steps.is_finite()
            || !(0.0..=MAX_STEPS as f32).contains(&gate_steps)
        {
            return Err("sequencer note values are invalid".into());
        }
        if let Some(group) = self.logical_track(track) {
            let pattern = self.viewed_pattern();
            let length = self
                .pattern_length(pattern, track)
                .ok_or_else(|| "unknown logical note pattern".to_owned())?;
            if step >= length {
                return Err("sequencer note is beyond the track pattern length".into());
            }
            let pitch = Self::midi_pitch(pitch_hz);
            let mut events = self.note_events(pattern, track);
            if velocity == 0.0 {
                events.retain(|event| usize::from(event.step) != step || event.pitch != pitch);
            } else if let Some(event) = events
                .iter_mut()
                .find(|event| usize::from(event.step) == step && event.pitch == pitch)
            {
                event.velocity = (velocity * 127.0).round().clamp(1.0, 127.0) as u8;
                event.duration = gate_steps.round().clamp(1.0, (length - step) as f32) as u8;
            } else {
                let id = events
                    .iter()
                    .map(|event| event.id)
                    .max()
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| "note ID space exhausted".to_owned())?;
                events.push(NoteEvent {
                    id,
                    step: step as u8,
                    pitch,
                    velocity: (velocity * 127.0).round().clamp(1.0, 127.0) as u8,
                    duration: gate_steps.round().clamp(1.0, (length - step) as f32) as u8,
                    legato: false,
                });
            }
            return self.set_note_events(pattern, &group.tracks, length, &events);
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let pattern = state
            .authored
            .get_mut(self.viewed_pattern())
            .ok_or("unknown viewed pattern")?;
        if step >= usize::from(pattern.lengths[track]) {
            return Err("sequencer note is beyond the track pattern length".into());
        }
        pattern.pitches_hz[track][step] = pitch_hz;
        pattern.velocities[track][step] = velocity;
        pattern.gates[track][step] = gate_steps;
        state.pending_revision = true;
        self.set_status(if velocity > 0.0 {
            format!(
                "{} note {}: {:.2} Hz, velocity {:.2}, gate {:.2}",
                self.track_names().get(track).cloned().unwrap_or_default(),
                step + 1,
                pitch_hz,
                velocity,
                gate_steps
            )
        } else {
            format!(
                "{} note {} cleared",
                self.track_names().get(track).cloned().unwrap_or_default(),
                step + 1
            )
        });
        Ok(())
    }
    pub fn pattern(&self) -> Pattern {
        let active = self.viewed_pattern();
        self.pattern
            .lock()
            .ok()
            .and_then(|s| s.authored.get(active).copied())
            .unwrap_or_default()
    }
    pub fn pattern_at(&self, index: usize) -> Option<Pattern> {
        self.pattern
            .lock()
            .ok()
            .and_then(|s| s.authored.get(index).copied())
    }
    pub fn active_pattern(&self) -> usize {
        usize::from(self.active_pattern.load(Ordering::Acquire))
    }
    pub fn viewed_pattern(&self) -> usize {
        usize::from(self.viewed_pattern.load(Ordering::Acquire))
    }
    pub fn view_pattern(&self, index: usize) -> Result<(), String> {
        if index >= self.pattern_names().len() {
            return Err("unknown pattern".into());
        }
        self.viewed_pattern.store(index as u8, Ordering::Release);
        self.set_status(format!("Viewing {}", self.pattern_names()[index]));
        Ok(())
    }
    pub fn queued_pattern(&self) -> Option<usize> {
        let value = self.queued_pattern.load(Ordering::Acquire);
        (value != NONE).then_some(usize::from(value))
    }
    pub fn queue_pattern(&self, index: usize) -> Result<(), String> {
        self.queue_pattern_quantized(index, 0)
    }
    pub fn queue_pattern_quantized(&self, index: usize, quantization: usize) -> Result<(), String> {
        if index >= self.pattern_names().len() {
            return Err("unknown pattern".into());
        }
        if quantization > MAX_STEPS {
            return Err(format!(
                "pattern quantization must be 0..={MAX_STEPS} steps"
            ));
        }
        self.scene_quantization
            .store(quantization as u8, Ordering::Release);
        self.queued_pattern.store(index as u8, Ordering::Release);
        self.set_status(format!("Queued {}", self.pattern_names()[index]));
        Ok(())
    }
    pub fn queued_pattern_quantization(&self) -> usize {
        usize::from(self.scene_quantization.load(Ordering::Acquire))
    }
    pub fn set_arrangement(&self, sections: &[(usize, u32)]) -> Result<(), String> {
        if sections.is_empty()
            || sections
                .iter()
                .any(|(pattern, repeats)| *pattern >= self.pattern_names().len() || *repeats == 0)
        {
            return Err("arrangement requires known patterns with positive repeats".into());
        }
        *self
            .arrangement
            .lock()
            .map_err(|_| "sequencer arrangement state poisoned")? = sections.to_vec();
        self.active_pattern
            .store(sections[0].0 as u8, Ordering::Release);
        Ok(())
    }

    pub fn set_timeline_arrangement(
        &self,
        name: String,
        entries: &[(u64, usize)],
        stop_step: Option<u64>,
    ) -> Result<(), String> {
        let patterns = self.pattern_names().len();
        if name.is_empty()
            || entries.is_empty()
            || entries[0].0 != 0
            || entries.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || entries.iter().any(|(_, scene)| *scene >= patterns)
            || stop_step.is_some_and(|stop| stop <= entries.last().unwrap().0)
        {
            return Err("timeline arrangement requires a name, bar-1 scene, ordered positions, known scenes, and a later stop".into());
        }
        *self
            .timeline
            .lock()
            .map_err(|_| "sequencer timeline state poisoned")? = TimelineArrangement {
            name,
            entries: entries.to_vec(),
            stop_step,
        };
        self.timeline_section.store(0, Ordering::Release);
        self.arrangement_finished.store(false, Ordering::Release);
        self.active_pattern
            .store(entries[0].1 as u8, Ordering::Release);
        Ok(())
    }

    pub fn queue_scene(&self, pattern: usize, quantization: usize) -> Result<(), String> {
        if pattern >= self.pattern_names().len() || quantization == 0 || quantization > MAX_STEPS {
            return Err(format!(
                "scene launch requires a known scene and quantization in 1..={MAX_STEPS}"
            ));
        }
        self.scene_quantization
            .store(quantization as u8, Ordering::Release);
        self.queued_pattern.store(pattern as u8, Ordering::Release);
        self.set_status(format!("Scene queued: {}", self.pattern_names()[pattern]));
        Ok(())
    }

    pub fn arrangement_status(&self) -> Option<ArrangementStatus> {
        let timeline = self.timeline.lock().ok()?.clone();
        if timeline.entries.is_empty() {
            return None;
        }
        let names = self.pattern_names();
        let section = usize::from(self.timeline_section.load(Ordering::Acquire))
            .min(timeline.entries.len() - 1);
        let position = self.position_steps.load(Ordering::Acquire);
        let steps_per_bar = u64::from(self.steps_per_beat) * 4;
        let active = self.active_pattern();
        let pending = self.queued_pattern.load(Ordering::Acquire);
        Some(ArrangementStatus {
            name: timeline.name,
            current_section: names
                .get(timeline.entries[section].1)
                .cloned()
                .unwrap_or_else(|| "?".into()),
            upcoming_section: timeline
                .entries
                .get(section + 1)
                .and_then(|(_, scene)| names.get(*scene))
                .cloned(),
            current_scene: names.get(active).cloned().unwrap_or_else(|| "?".into()),
            pending_scene: (pending != NONE)
                .then(|| names.get(usize::from(pending)).cloned())
                .flatten(),
            bar: position / steps_per_bar + 1,
            beat: ((position % steps_per_bar) / u64::from(self.steps_per_beat)) as u32 + 1,
            total_bars: timeline.stop_step.map(|step| step / steps_per_bar),
            finished: self.arrangement_finished.load(Ordering::Acquire),
        })
    }
    pub fn selected_track(&self) -> usize {
        usize::from(self.selected_track.load(Ordering::Acquire))
    }
    pub fn selected_step(&self) -> usize {
        usize::from(self.selected_step.load(Ordering::Acquire))
    }
    pub fn step_bank(&self) -> usize {
        usize::from(self.step_bank.load(Ordering::Acquire))
    }
    pub fn step_zoom(&self) -> usize {
        usize::from(self.step_zoom.load(Ordering::Acquire))
    }
    pub fn key_root(&self) -> u8 {
        self.key_root.load(Ordering::Acquire)
    }
    pub fn set_key_root(&self, root: u8) -> Result<(), String> {
        if root > 120 {
            return Err("sequencer key root must be a MIDI note in 0..120".into());
        }
        self.key_root.store(root, Ordering::Release);
        Ok(())
    }
    pub fn set_key_track(&self, track: usize) -> Result<(), String> {
        if track >= self.track_count() {
            return Err("sequencer key track is out of range".into());
        }
        self.key_track.store(track as u8, Ordering::Release);
        Ok(())
    }
    fn transpose_key(&self, semitones: i8) -> Result<(), String> {
        let previous = self.key_root();
        let next = (i16::from(previous) + i16::from(semitones)).clamp(0, 120) as u8;
        let actual = i16::from(next) - i16::from(previous);
        if actual == 0 {
            return Ok(());
        }
        let track = usize::from(self.key_track.load(Ordering::Acquire));
        if let Some(group) = self.logical_track(track) {
            let patterns = self.pattern_names().len();
            for pattern in 0..patterns {
                let Some(length) = self.pattern_length(pattern, track) else {
                    continue;
                };
                let mut events = self.note_events(pattern, track);
                for event in &mut events {
                    event.pitch = (i16::from(event.pitch) + i16::from(actual)).clamp(0, 127) as u8;
                }
                self.set_note_events(pattern, &group.tracks, length, &events)?;
            }
            self.key_root.store(next, Ordering::Release);
            self.set_status(format!("Key root MIDI {next}"));
            return Ok(());
        }
        let ratio = 2.0_f32.powf(actual as f32 / 12.0);
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        for pattern in &mut state.authored {
            for step in 0..usize::from(pattern.lengths[track]) {
                if pattern.velocities[track][step] > 0.0 {
                    pattern.pitches_hz[track][step] =
                        (pattern.pitches_hz[track][step] * ratio).clamp(1.0, 24_000.0);
                }
            }
        }
        state.pending_revision = true;
        self.key_root.store(next, Ordering::Release);
        self.set_status(format!("Key root MIDI {next}"));
        Ok(())
    }
    pub fn select_track(&self, track: usize) -> Result<(), String> {
        if track >= self.track_names().len() {
            return Err("track is out of range".into());
        }
        self.selected_track.store(track as u8, Ordering::Release);
        Ok(())
    }
    pub fn set_step_bank(&self, bank: usize) -> Result<(), String> {
        let length = self.pattern().lengths[self.selected_track()] as usize;
        if bank * 8 >= length {
            return Err("step bank is out of range".into());
        }
        self.step_bank.store(bank as u8, Ordering::Release);
        let selected = self.selected_step();
        if selected / 8 != bank {
            self.selected_step
                .store((bank * 8) as u8, Ordering::Release);
        }
        Ok(())
    }
    pub fn toggle_mute(&self, track: usize) -> Result<(), String> {
        let cell = self.muted.get(track).ok_or("track is out of range")?;
        cell.store(!cell.load(Ordering::Acquire), Ordering::Release);
        Ok(())
    }
    pub fn set_muted(&self, track: usize, muted: bool) -> Result<(), String> {
        let cell = self.muted.get(track).ok_or("track is out of range")?;
        cell.store(muted, Ordering::Release);
        Ok(())
    }
    pub fn toggle_solo(&self, track: usize) -> Result<(), String> {
        let cell = self.soloed.get(track).ok_or("track is out of range")?;
        cell.store(!cell.load(Ordering::Acquire), Ordering::Release);
        Ok(())
    }
    pub fn muted(&self, track: usize) -> bool {
        self.muted
            .get(track)
            .is_some_and(|v| v.load(Ordering::Acquire))
    }
    pub fn soloed(&self, track: usize) -> bool {
        self.soloed
            .get(track)
            .is_some_and(|v| v.load(Ordering::Acquire))
    }
    pub fn track_enabled(&self, track: usize) -> bool {
        let any_solo = self.soloed.iter().any(|v| v.load(Ordering::Acquire));
        !self.muted(track) && (!any_solo || self.soloed(track))
    }
    pub fn status(&self) -> String {
        self.status.lock().map(|v| v.clone()).unwrap_or_default()
    }
    pub fn position_steps(&self) -> u64 {
        self.position_steps.load(Ordering::Acquire)
    }
    pub fn event_source(&self) -> &Arc<EventSource> {
        &self.events
    }
    fn set_status(&self, value: String) {
        if let Ok(mut status) = self.status.lock() {
            *status = value
        }
    }
    pub fn execute(&self, command: &str) -> Result<(), String> {
        if command == "transport" {
            self.toggle_transport();
            return Ok(());
        }
        if command == "start" {
            self.start();
            return Ok(());
        }
        if command == "stop" {
            self.stop();
            return Ok(());
        }
        if command == "restart" {
            self.restart();
            return Ok(());
        }
        if command == "clear" {
            return self.clear_track(self.selected_track());
        }
        if command == "zoom:in" || command == "zoom:out" {
            let current = self.step_zoom();
            let next = if command.ends_with("in") {
                (current / 2).max(1)
            } else {
                (current * 2).min(8)
            };
            self.step_zoom.store(next as u8, Ordering::Release);
            self.set_status(format!("Piano roll zoom: {next} step(s) per cell"));
            return Ok(());
        }
        if command == "key:up" || command == "key:down" {
            return self.transpose_key(if command.ends_with("up") { 1 } else { -1 });
        }
        if command == "length:increase" || command == "length:decrease" {
            let pattern = self.viewed_pattern();
            let track = self.selected_track();
            let current = usize::from(self.pattern().lengths[track]);
            let next = if command.ends_with("increase") {
                (current + 8).min(MAX_STEPS)
            } else {
                current.saturating_sub(8).max(8)
            };
            self.set_pattern_length(pattern, track, next)?;
            self.set_status(format!("Pattern length: {next} steps"));
            return Ok(());
        }
        if command == "view:next" || command == "view:previous" {
            let length = usize::from(self.pattern().lengths[self.selected_track()]);
            let banks_per_view = self.step_zoom();
            let max_bank = ((length.saturating_sub(1)) / (8 * banks_per_view)) * banks_per_view;
            let next = if command.ends_with("next") {
                (self.step_bank() + banks_per_view).min(max_bank)
            } else {
                self.step_bank().saturating_sub(banks_per_view)
            };
            return self.set_step_bank(next);
        }
        if command == "copy:next" {
            let active = self.viewed_pattern();
            let count = self.pattern_names().len();
            if count < 2 {
                return Err("copy:next requires at least two patterns".into());
            }
            let target = (active + 1) % count;
            self.copy_pattern(active, target)?;
            self.set_status(format!(
                "Copied {} to {}",
                self.pattern_names()[active],
                self.pattern_names()[target]
            ));
            return Ok(());
        }
        if command == "duplicate" {
            let viewed = self.viewed_pattern();
            let names = self.pattern_names();
            let base = format!("{} Copy", names[viewed]);
            let mut name = base.clone();
            let mut suffix = 2;
            while names.contains(&name) {
                name = format!("{base} {suffix}");
                suffix += 1;
            }
            let created = self.duplicate_pattern(viewed, name.clone())?;
            self.set_status(format!("Duplicated as {name}"));
            self.viewed_pattern.store(created as u8, Ordering::Release);
            return Ok(());
        }
        if let Some(value) = command.strip_prefix("bank:") {
            return self.set_step_bank(value.parse().map_err(|_| "invalid bank")?);
        }
        if command == "page:next" {
            let length = usize::from(self.pattern().lengths[self.selected_track()]);
            return self.set_step_bank((self.step_bank() + 2).min((length - 1) / 8));
        }
        if command == "page:previous" {
            return self.set_step_bank(self.step_bank().saturating_sub(2));
        }
        if command == "bank:next" {
            let length = usize::from(self.pattern().lengths[self.selected_track()]);
            return self.set_step_bank((self.step_bank() + 1).min((length - 1) / 8));
        }
        if command == "bank:previous" {
            return self.set_step_bank(self.step_bank().saturating_sub(1));
        }
        if command == "pattern:next" || command == "pattern:previous" {
            let count = self.pattern_names().len();
            let viewed = self.viewed_pattern();
            let next = if command.ends_with("next") {
                (viewed + 1) % count
            } else {
                (viewed + count - 1) % count
            };
            return self.view_pattern(next);
        }
        if command == "rotate:left" {
            return self.rotate_track(self.selected_track(), -1);
        }
        if command == "rotate:right" {
            return self.rotate_track(self.selected_track(), 1);
        }
        if let Some(value) = command.strip_prefix("toggle:") {
            let column: usize = value.parse().map_err(|_| "invalid step column")?;
            if !(1..=8).contains(&column) {
                return Err("step column must be 1..8".into());
            }
            let step = self.step_bank() * 8 + column - 1;
            self.selected_step.store(step as u8, Ordering::Release);
            return self.toggle(self.selected_track(), step);
        }
        if command == "track:up" {
            return self.select_track(self.selected_track().saturating_sub(1));
        }
        if command == "track:down" {
            return self.select_track(
                (self.selected_track() + 1).min(self.track_names().len().saturating_sub(1)),
            );
        }
        if command == "step:previous" || command == "step:next" {
            let length = usize::from(self.pattern().lengths[self.selected_track()]);
            let current = self.selected_step().min(length - 1);
            let step = if command.ends_with("next") {
                (current + 1) % length
            } else {
                (current + length - 1) % length
            };
            self.selected_step.store(step as u8, Ordering::Release);
            self.step_bank.store((step / 8) as u8, Ordering::Release);
            return Ok(());
        }
        for (prefix, action) in [("track:", 0), ("mute:", 1), ("solo:", 2), ("pattern:", 3)] {
            if let Some(value) = command.strip_prefix(prefix) {
                let index: usize = value.parse().map_err(|_| "invalid command index")?;
                return match action {
                    0 => self.select_track(index),
                    1 => self.toggle_mute(index),
                    2 => self.toggle_solo(index),
                    _ => self.queue_pattern(index),
                };
            }
        }
        if command == "mute" {
            return self.toggle_mute(self.selected_track());
        }
        if command == "solo" {
            return self.toggle_solo(self.selected_track());
        }
        let edit = |velocity: f32, pitch: f32, gate: f32| -> Result<(), String> {
            let mut state = self
                .pattern
                .lock()
                .map_err(|_| "sequencer pattern state poisoned")?;
            let active = self.viewed_pattern();
            let track = self.selected_track();
            let step = self.selected_step();
            let pattern = state.authored.get_mut(active).ok_or("unknown pattern")?;
            pattern.velocities[track][step] =
                (pattern.velocities[track][step] + velocity).clamp(0.0, 1.0);
            pattern.pitches_hz[track][step] =
                (pattern.pitches_hz[track][step] * pitch).clamp(1.0, 24_000.0);
            pattern.gates[track][step] =
                (pattern.gates[track][step] + gate).clamp(0.0, MAX_STEPS as f32);
            state.pending_revision = true;
            Ok(())
        };
        match command {
            "velocity:up" => edit(0.1, 1.0, 0.0),
            "velocity:down" => edit(-0.1, 1.0, 0.0),
            "pitch:up" => edit(0.0, 2.0_f32.powf(1.0 / 12.0), 0.0),
            "pitch:down" => edit(0.0, 2.0_f32.powf(-1.0 / 12.0), 0.0),
            "gate:up" => edit(0.0, 1.0, 0.1),
            "gate:down" => edit(0.0, 1.0, -0.1),
            _ => Err(format!("unknown performance command '{command}'")),
        }
    }
    pub fn save_project(&self, path: &std::path::Path) -> Result<(), String> {
        let state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        let quote = |value: &str| format!("{value:?}");
        let tracks = self.track_names();
        let mut lua = String::from(
            "-- Meldritch 2 canonical musical project; generated deliberately.\nreturn {\n  version = 2,\n  tracks = {",
        );
        for name in &tracks {
            lua.push_str(&format!("{},", quote(name)));
        }
        lua.push_str("},\n");
        lua.push_str(&format!(
            "  active_pattern = {},\n  viewed_pattern = {},\n",
            quote(&state.names[self.active_pattern()]),
            quote(&state.names[self.viewed_pattern()])
        ));
        lua.push_str("  patterns = {\n");
        for (name, pattern) in state.names.iter().zip(&state.authored) {
            lua.push_str(&format!("    {{ id = {}, tracks = {{\n", quote(name)));
            for (track, track_name) in tracks.iter().enumerate() {
                let length = usize::from(pattern.lengths[track]);
                lua.push_str(&format!(
                    "      [{}] = {{ length = {length}, events = {{",
                    quote(track_name)
                ));
                for step in 0..length {
                    let velocity = pattern.velocities[track][step];
                    if velocity > 0.0 {
                        lua.push_str(&format!(
                            "{{step={},velocity={velocity:?},pitch={:?},gate={:?},offset={:?}}},",
                            step + 1,
                            pattern.pitches_hz[track][step],
                            pattern.gates[track][step],
                            pattern.offsets[track][step]
                        ));
                    }
                }
                lua.push_str("} },\n");
            }
            lua.push_str("    } },\n");
        }
        lua.push_str("  },\n  arrangement = {");
        if let Ok(arrangement) = self.arrangement.lock() {
            for (pattern, repeats) in arrangement.iter().copied() {
                if let Some(name) = state.names.get(pattern) {
                    lua.push_str(&format!("{{pattern={},repeats={repeats}}},", quote(name)));
                }
            }
        }
        lua.push_str("},\n}\n");
        drop(state);
        let temporary = path.with_extension("lua.tmp");
        use std::io::Write;
        let mut file = std::fs::File::create(&temporary).map_err(|e| e.to_string())?;
        file.write_all(lua.as_bytes()).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&temporary, path).map_err(|e| e.to_string())?;
        self.set_status(format!("Saved {}", path.display()));
        Ok(())
    }
    pub fn load_project(&self, path: &std::path::Path) -> Result<(), String> {
        use mlua::{Lua, Table};
        let source =
            std::fs::read_to_string(path).map_err(|e| format!("load {}: {e}", path.display()))?;
        let vm = Lua::new();
        let saved: Table = vm
            .load(&source)
            .set_name(path.to_string_lossy())
            .eval()
            .map_err(|e| format!("evaluate saved Lua project: {e}"))?;
        if saved.get::<u32>("version").map_err(|e| e.to_string())? != 2 {
            return Err("saved Lua project version is incompatible".into());
        }
        let saved_tracks: Vec<String> = saved
            .get::<Table>("tracks")
            .map_err(|e| e.to_string())?
            .sequence_values()
            .collect::<mlua::Result<_>>()
            .map_err(|e| e.to_string())?;
        let track_names = self.track_names();
        if saved_tracks != track_names {
            return Err(format!(
                "saved project track identities {:?} do not match loaded program {:?}",
                saved_tracks, track_names
            ));
        }
        let tracks = track_names.len();
        let mut names = Vec::new();
        let mut patterns = Vec::new();
        let saved_patterns: Table = saved.get("patterns").map_err(|e| e.to_string())?;
        for item in saved_patterns.sequence_values::<Table>() {
            let item = item.map_err(|e| e.to_string())?;
            let name: String = item.get("id").map_err(|e| e.to_string())?;
            if name.is_empty() || names.contains(&name) {
                return Err("saved patterns require unique nonempty names".into());
            }
            let mut pattern = Pattern::default();
            let rows: Table = item.get("tracks").map_err(|e| e.to_string())?;
            for (track, track_name) in track_names.iter().enumerate().take(tracks) {
                let row: Table = rows.get(track_name.as_str()).map_err(|_| {
                    format!("saved pattern '{name}' is missing track '{track_name}'")
                })?;
                let length: usize = row.get("length").map_err(|e| e.to_string())?;
                if !(1..=MAX_STEPS).contains(&length) {
                    return Err(format!(
                        "saved pattern '{name}' track '{track_name}' has invalid length {length}"
                    ));
                }
                pattern.lengths[track] = length as u8;
                let events: Table = row.get("events").map_err(|e| e.to_string())?;
                for event in events.sequence_values::<Table>() {
                    let event = event.map_err(|e| e.to_string())?;
                    let step: usize = event.get("step").map_err(|e| e.to_string())?;
                    let velocity: f32 = event.get("velocity").map_err(|e| e.to_string())?;
                    let pitch: f32 = event.get("pitch").map_err(|e| e.to_string())?;
                    let gate: f32 = event.get("gate").map_err(|e| e.to_string())?;
                    let offset: f32 = event
                        .get::<Option<f32>>("offset")
                        .map_err(|e| e.to_string())?
                        .unwrap_or(0.0);
                    if step == 0
                        || step > length
                        || !velocity.is_finite()
                        || !(0.0..=1.0).contains(&velocity)
                        || !pitch.is_finite()
                        || !(1.0..=24_000.0).contains(&pitch)
                        || !gate.is_finite()
                        || !(0.0..=MAX_STEPS as f32).contains(&gate)
                        || !offset.is_finite()
                        || !(-0.49..=0.49).contains(&offset)
                    {
                        return Err(format!(
                            "saved pattern '{name}' track '{track_name}' contains an invalid event"
                        ));
                    }
                    pattern.velocities[track][step - 1] = velocity;
                    pattern.pitches_hz[track][step - 1] = pitch;
                    pattern.gates[track][step - 1] = gate;
                    pattern.offsets[track][step - 1] = offset;
                }
            }
            names.push(name);
            patterns.push(pattern)
        }
        if names.is_empty() || names.len() > MAX_PATTERNS {
            return Err(format!(
                "saved project requires 1..={MAX_PATTERNS} patterns"
            ));
        }
        let active_name: String = saved.get("active_pattern").map_err(|e| e.to_string())?;
        let viewed_name: String = saved.get("viewed_pattern").map_err(|e| e.to_string())?;
        let active = names
            .iter()
            .position(|name| name == &active_name)
            .ok_or_else(|| format!("saved active pattern target '{active_name}' is missing"))?;
        let viewed = names
            .iter()
            .position(|name| name == &viewed_name)
            .ok_or_else(|| format!("saved viewed pattern target '{viewed_name}' is missing"))?;
        let mut arrangement = Vec::new();
        if let Some(sections) = saved
            .get::<Option<Table>>("arrangement")
            .map_err(|e| e.to_string())?
        {
            for section in sections.sequence_values::<Table>() {
                let section = section.map_err(|e| e.to_string())?;
                let target: String = section.get("pattern").map_err(|e| e.to_string())?;
                let repeats: u32 = section.get("repeats").map_err(|e| e.to_string())?;
                let target = names
                    .iter()
                    .position(|name| name == &target)
                    .ok_or_else(|| format!("saved arrangement target '{target}' is missing"))?;
                if repeats == 0 {
                    return Err("arrangement repeats must be positive".into());
                }
                arrangement.push((target, repeats));
            }
        }
        let mut state = self
            .pattern
            .lock()
            .map_err(|_| "sequencer pattern state poisoned")?;
        state.names = names;
        state.authored = patterns;
        state.memberships = (0..state.authored.len())
            .map(|index| [index as u8; MAX_TRACKS])
            .collect();
        state.note_events.clear();
        state.pending_revision = true;
        self.active_pattern.store(active as u8, Ordering::Release);
        self.viewed_pattern.store(viewed as u8, Ordering::Release);
        self.queued_pattern.store(NONE, Ordering::Release);
        *self
            .arrangement
            .lock()
            .map_err(|_| "sequencer arrangement state poisoned")? = arrangement;
        self.set_status(format!("Reloaded {}", path.display()));
        Ok(())
    }
    pub fn publish_bpm(&self, bpm: f64) -> Result<(), String> {
        if !bpm.is_finite() || bpm <= 0.0 {
            return Err("BPM must be positive".into());
        }
        self.bpm.store(bpm.to_bits(), Ordering::Release);
        Ok(())
    }
    pub fn bpm(&self) -> f64 {
        f64::from_bits(self.bpm.load(Ordering::Acquire))
    }
    pub fn start(&self) {
        self.command.store(1, Ordering::Release);
    }
    pub fn stop(&self) {
        self.command.store(2, Ordering::Release);
    }
    pub fn restart(&self) {
        self.command.store(3, Ordering::Release);
    }
    pub fn toggle_transport(&self) {
        if self.playing() {
            self.stop()
        } else {
            self.start()
        }
    }
    pub fn playing(&self) -> bool {
        self.playing.load(Ordering::Acquire)
    }
    pub fn current_step(&self) -> usize {
        self.current_step.load(Ordering::Acquire) as usize
    }
}

#[derive(Debug)]
pub(crate) struct SequencerRuntime {
    control: Arc<SequencerControl>,
    pattern: Pattern,
    step: usize,
    frames_until_step: f64,
    triggered: [bool; MAX_TRACKS],
    initialized: bool,
    gates: [f64; MAX_TRACKS],
    pitches: [f64; MAX_TRACKS],
    velocities: [f64; MAX_TRACKS],
    audible_notes: [bool; MAX_TRACKS],
    arrangement: Vec<(usize, u32)>,
    arrangement_section: usize,
    arrangement_repeats: u32,
    timeline: TimelineArrangement,
    sample_position: u64,
    active_pattern: usize,
    clip_launch_steps: [usize; MAX_TRACKS],
    note_clocks: [Option<NoteClock>; MAX_TRACKS],
    scheduled: [[Option<ScheduledEvent>; 2]; MAX_TRACKS],
}

#[derive(Clone, Copy, Debug)]
struct NoteClock {
    divisor: u8,
    phase: u16,
    step: usize,
}

impl NoteClock {
    fn advance(&mut self) -> Option<usize> {
        crate::units::counter::divide_pulse(&mut self.phase, u16::from(self.divisor)).then(|| {
            let step = self.step;
            self.step = self.step.wrapping_add(1);
            step
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct ScheduledEvent {
    due: u64,
    pitch: f64,
    velocity: f64,
    gate_frames: f64,
}

impl SequencerRuntime {
    pub fn new(control: Arc<SequencerControl>) -> Self {
        let arrangement = control
            .arrangement
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        let active_pattern = control.active_pattern();
        let timeline = control
            .timeline
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        Self {
            control,
            pattern: Pattern::default(),
            step: 0,
            frames_until_step: 0.0,
            triggered: [false; MAX_TRACKS],
            initialized: false,
            gates: [0.0; MAX_TRACKS],
            pitches: [440.0; MAX_TRACKS],
            velocities: [0.0; MAX_TRACKS],
            audible_notes: [false; MAX_TRACKS],
            arrangement,
            arrangement_section: 0,
            arrangement_repeats: 0,
            timeline,
            sample_position: 0,
            active_pattern,
            clip_launch_steps: [0; MAX_TRACKS],
            note_clocks: [None; MAX_TRACKS],
            scheduled: [[None; 2]; MAX_TRACKS],
        }
    }
    fn clear_scheduled(&mut self) {
        self.scheduled.fill([None; 2]);
    }
    fn clear_scheduled_track(&mut self, track: usize) {
        self.scheduled[track].fill(None);
    }
    fn schedule_step(&mut self, track: usize, step: usize, due: u64, step_frames: f64) {
        let velocity = self.pattern.velocities[track][step] as f64;
        if velocity <= 0.0 {
            return;
        }
        let event = ScheduledEvent {
            due,
            pitch: self.pattern.pitches_hz[track][step] as f64,
            velocity,
            gate_frames: self.pattern.gates[track][step] as f64 * step_frames,
        };
        let slot = self.scheduled[track]
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("two bounded timing regions permit at most two pending events per track");
        *slot = Some(event);
    }
    fn dispatch_due(&mut self, sample_position: u64) {
        for track in 0..self.control.track_count() {
            for slot in &mut self.scheduled[track] {
                let Some(event) = *slot else { continue };
                if event.due > sample_position {
                    continue;
                }
                *slot = None;
                self.pitches[track] = event.pitch;
                self.velocities[track] = event.velocity;
                self.gates[track] = event.gate_frames;
                self.triggered[track] = true;
                if self.control.track_enabled(track) {
                    self.audible_notes[track] = true;
                    self.control
                        .events
                        .publish(EventKind::NoteOn, sample_position, || EventPayload::Note {
                            track: track as u8,
                            pitch: event.pitch,
                            velocity: event.velocity,
                        });
                    self.control
                        .events
                        .publish(EventKind::VoiceTriggered, sample_position, || {
                            EventPayload::Note {
                                track: track as u8,
                                pitch: event.pitch,
                                velocity: event.velocity,
                            }
                        });
                }
            }
        }
    }
    pub fn begin_frame(&mut self, sample_rate: f64) {
        let sample_position = self.sample_position;
        self.sample_position = self.sample_position.wrapping_add(1);
        for track in 0..self.control.track_count() {
            self.gates[track] = (self.gates[track] - 1.0).max(0.0);
            if self.audible_notes[track]
                && (self.gates[track] == 0.0 || !self.control.track_enabled(track))
            {
                self.audible_notes[track] = false;
                let pitch = self.pitches[track];
                self.control
                    .events
                    .publish(EventKind::NoteOff, sample_position, || EventPayload::Note {
                        track: track as u8,
                        pitch,
                        velocity: 0.0,
                    });
            }
        }
        match self.control.command.swap(0, Ordering::AcqRel) {
            1 => {
                self.control.playing.store(true, Ordering::Release);
                if !self.initialized {
                    self.frames_until_step = 0.0;
                }
            }
            2 => {
                self.control.playing.store(false, Ordering::Release);
                self.clear_scheduled();
                self.gates.fill(0.0);
            }
            3 => {
                self.step = 0;
                self.clip_launch_steps.fill(0);
                self.note_clocks.fill(None);
                self.frames_until_step = 0.0;
                self.clear_scheduled();
                self.gates.fill(0.0);
                self.control.position_steps.store(0, Ordering::Release);
                self.control.timeline_section.store(0, Ordering::Release);
                self.control
                    .arrangement_finished
                    .store(false, Ordering::Release);
                for track in 0..self.control.track_count() {
                    self.control.queued_clips[track].store(NONE, Ordering::Release);
                    self.control.active_clip_overrides[track].store(NONE, Ordering::Release);
                    self.control.clip_positions[track].store(0, Ordering::Release);
                }
                if let Some((_, scene)) = self.timeline.entries.first() {
                    self.control
                        .active_pattern
                        .store(*scene as u8, Ordering::Release);
                }
                self.control.playing.store(true, Ordering::Release);
            }
            _ => {}
        }
        self.triggered.fill(false);
        if !self.control.playing.load(Ordering::Acquire) {
            return;
        }
        if self.frames_until_step <= 0.0 {
            let position = self.control.position_steps.load(Ordering::Acquire);
            if self.timeline.stop_step.is_some_and(|stop| position >= stop) {
                self.control.playing.store(false, Ordering::Release);
                self.control
                    .arrangement_finished
                    .store(true, Ordering::Release);
                self.gates.fill(0.0);
                self.audible_notes.fill(false);
                self.clear_scheduled();
                return;
            }
            if let Some((section, (_, scene))) = self
                .timeline
                .entries
                .iter()
                .enumerate()
                .find(|(_, (at, _))| *at == position)
            {
                self.control
                    .timeline_section
                    .store(section as u8, Ordering::Release);
                self.control
                    .active_pattern
                    .store(*scene as u8, Ordering::Release);
            }
            let cycle = self.pattern.lengths[..self.control.track_count()]
                .iter()
                .zip(self.pattern.clock_dividers)
                .map(|(&length, divisor)| usize::from(length) * usize::from(divisor.unwrap_or(1)))
                .max()
                .unwrap_or(1)
                .max(1);
            let boundary = self.initialized && self.step > 0 && self.step.is_multiple_of(cycle);
            if boundary {
                if !self.arrangement.is_empty() {
                    self.arrangement_repeats += 1;
                    let repeats = self.arrangement[self.arrangement_section].1;
                    if self.arrangement_repeats >= repeats
                        && self.arrangement_section + 1 < self.arrangement.len()
                    {
                        self.arrangement_section += 1;
                        self.arrangement_repeats = 0;
                        self.control.active_pattern.store(
                            self.arrangement[self.arrangement_section].0 as u8,
                            Ordering::Release,
                        );
                    }
                }
            }
            let quantization = usize::from(self.control.scene_quantization.load(Ordering::Acquire));
            if (quantization == 0 && boundary)
                || (quantization > 0 && position.is_multiple_of(quantization as u64))
            {
                let queued = self.control.queued_pattern.swap(NONE, Ordering::AcqRel);
                if queued != NONE {
                    self.control.active_pattern.store(queued, Ordering::Release);
                }
            }
            let active_pattern = self.control.active_pattern();
            let scene_changed = active_pattern != self.active_pattern;
            let mut pattern_reloaded = false;
            if let Ok(mut state) = self.control.pattern.try_lock() {
                if (state.pending_revision || scene_changed || !self.initialized)
                    && let Some(next) = state.authored.get(active_pattern)
                {
                    self.pattern = *next;
                    state.pending_revision = false;
                    pattern_reloaded = true;
                }
            }
            if pattern_reloaded {
                self.clear_scheduled();
            }
            if scene_changed {
                self.gates.fill(0.0);
                self.active_pattern = active_pattern;
                self.step = 0;
                self.clip_launch_steps.fill(0);
                self.note_clocks.fill(None);
                for track in 0..self.control.track_count() {
                    self.control.active_clip_overrides[track].store(NONE, Ordering::Release);
                }
                self.control
                    .events
                    .publish(EventKind::PatternChanged, sample_position, || {
                        EventPayload::Pattern {
                            pattern: active_pattern as u8,
                        }
                    });
            }
            let mut clip_launched = [false; MAX_TRACKS];
            for track in 0..self.control.track_count() {
                let queued = self.control.queued_clips[track].load(Ordering::Acquire);
                let quantization =
                    usize::from(self.control.clip_quantizations[track].load(Ordering::Acquire));
                if queued != NONE
                    && quantization > 0
                    && position.is_multiple_of(quantization as u64)
                    && let Ok(state) = self.control.pattern.try_lock()
                    && let Some(source) = state.authored.get(usize::from(queued))
                {
                    self.pattern.velocities[track] = source.velocities[track];
                    self.pattern.pitches_hz[track] = source.pitches_hz[track];
                    self.pattern.gates[track] = source.gates[track];
                    self.pattern.offsets[track] = source.offsets[track];
                    self.pattern.lengths[track] = source.lengths[track];
                    clip_launched[track] = true;
                    self.clip_launch_steps[track] = self.step;
                    self.control.queued_clips[track].store(NONE, Ordering::Release);
                    self.control.active_clip_overrides[track].store(queued, Ordering::Release);
                }
                if clip_launched[track] {
                    self.clear_scheduled_track(track);
                }
            }
            let cycle = self.pattern.lengths[..self.control.track_count()]
                .iter()
                .copied()
                .map(usize::from)
                .max()
                .unwrap_or(1)
                .max(1);
            let display_step = self.step % cycle;
            self.control
                .current_step
                .store(display_step as u8, Ordering::Release);
            let bpm = self.control.bpm().max(1.0);
            let step_frames = sample_rate * 60.0 / (bpm * self.control.steps_per_beat as f64);
            let step = display_step;
            let position = self.control.position_steps.load(Ordering::Relaxed);
            self.control
                .events
                .publish(EventKind::StepAdvanced, sample_position, || {
                    EventPayload::Step {
                        step: step as u8,
                        pattern: active_pattern as u8,
                        position,
                    }
                });
            let next_position = position.saturating_add(1);
            let next_is_timeline_boundary = self
                .timeline
                .entries
                .iter()
                .any(|(at, _)| *at == next_position)
                || self.timeline.stop_step == Some(next_position);
            for track in 0..self.control.track_count() {
                let length = usize::from(self.pattern.lengths[track]).max(1);
                let undivided_step = self.step.wrapping_sub(self.clip_launch_steps[track]);
                let mut track_step = undivided_step;
                let mut track_frames = step_frames;
                if let Some(divisor) = self.pattern.clock_dividers[track] {
                    let clock = &mut self.note_clocks[track];
                    if clip_launched[track] || clock.is_none_or(|clock| clock.divisor != divisor) {
                        let step = if clip_launched[track] {
                            0
                        } else {
                            clock.map_or(undivided_step, |clock| clock.step)
                        };
                        *clock = Some(NoteClock {
                            divisor,
                            phase: 0,
                            step,
                        });
                    }
                    let Some(next) = clock.as_mut().and_then(NoteClock::advance) else {
                        continue;
                    };
                    track_step = next;
                    track_frames *= f64::from(divisor);
                } else {
                    self.note_clocks[track] = None;
                }
                let track_step = track_step % length;
                self.control.clip_positions[track].store(track_step as u8, Ordering::Release);
                let offset = self.pattern.offsets[track][track_step] as f64;
                if offset >= 0.0 || pattern_reloaded || clip_launched[track] {
                    let displaced = (offset.max(0.0) * track_frames).round() as u64
                        + u64::from(scene_changed && self.pattern.note_tracks[track]);
                    self.schedule_step(
                        track,
                        track_step,
                        sample_position.saturating_add(displaced),
                        track_frames,
                    );
                }
                if !next_is_timeline_boundary {
                    let next_step = (track_step + 1) % length;
                    let next_offset = self.pattern.offsets[track][next_step] as f64;
                    if next_offset < 0.0 {
                        let displaced = ((1.0 + next_offset) * track_frames).round() as u64;
                        self.schedule_step(
                            track,
                            next_step,
                            sample_position.saturating_add(displaced),
                            track_frames,
                        );
                    }
                }
            }
            self.step = self.step.wrapping_add(1);
            self.control.position_steps.fetch_add(1, Ordering::AcqRel);
            self.frames_until_step += step_frames;
            self.initialized = true;
        }
        self.dispatch_due(sample_position);
        self.frames_until_step -= 1.0;
    }
    pub fn trigger(&self, track: usize) -> f64 {
        if !self.control.track_enabled(track) {
            return 0.0;
        }
        if self.triggered[track] {
            self.velocities[track]
        } else {
            0.0
        }
    }
    pub(crate) fn track_count(&self) -> usize {
        self.control.track_count()
    }
    pub fn pitch(&self, track: usize) -> f64 {
        self.pitches[track]
    }
    pub fn gate(&self, track: usize) -> f64 {
        if self.control.track_enabled(track) && self.gates[track] > 0.0 {
            1.0
        } else {
            0.0
        }
    }
    pub fn velocity(&self, track: usize) -> f64 {
        if self.control.track_enabled(track) {
            self.velocities[track]
        } else {
            0.0
        }
    }
    pub fn enabled(&self, track: usize) -> f64 {
        f64::from(self.control.track_enabled(track))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Arc<SequencerControl>, SequencerRuntime) {
        let control = SequencerControl::new("test".into(), 120.0, 16, 4).unwrap();
        control.add_track("Kick".into()).unwrap();
        control.add_track("Snare".into()).unwrap();
        control
            .set_steps(
                0,
                &[
                    1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                ],
            )
            .unwrap();
        control
            .set_steps(
                1,
                &[
                    1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                ],
            )
            .unwrap();
        (Arc::clone(&control), SequencerRuntime::new(control))
    }
    #[test]
    fn boundaries_are_sample_accurate_and_simultaneous() {
        let (_, mut runtime) = fixture();
        let mut events = Vec::new();
        for frame in 0..250 {
            runtime.begin_frame(800.0);
            if runtime.trigger(0) > 0.0 {
                events.push((frame, 0));
            }
            if runtime.trigger(1) > 0.0 {
                events.push((frame, 1));
            }
        }
        assert_eq!(events, vec![(0, 0), (0, 1), (200, 0)]);
    }
    #[test]
    fn positive_and_negative_offsets_are_sample_accurate_and_ordered() {
        let control = SequencerControl::new("groove".into(), 60.0, 4, 4).unwrap();
        control.add_track("A".into()).unwrap();
        control.add_track("B".into()).unwrap();
        control
            .set_pattern_steps(0, 0, &[0.4, 0.6, 0.8, 1.0])
            .unwrap();
        control
            .set_pattern_offsets(0, 0, &[0.2, -0.2, 0.0, 0.48])
            .unwrap();
        control
            .set_pattern_steps(0, 1, &[0.0, 0.6, 0.8, 0.0])
            .unwrap();
        control
            .set_pattern_offsets(0, 1, &[0.0, -0.2, 0.0, 0.0])
            .unwrap();
        let mut runtime = SequencerRuntime::new(control);
        let mut events = Vec::new();
        for frame in 0..110 {
            runtime.begin_frame(100.0);
            for track in 0..2 {
                if runtime.trigger(track) > 0.0 {
                    events.push((frame, track, runtime.trigger(track)));
                }
            }
        }
        assert_eq!(
            events,
            [
                (5, 0, 0.4_f32 as f64),
                (20, 0, 0.6_f32 as f64),
                (20, 1, 0.6_f32 as f64),
                (50, 0, 0.8_f32 as f64),
                (50, 1, 0.8_f32 as f64),
                (87, 0, 1.0),
                (105, 0, 0.4_f32 as f64),
            ]
        );
    }
    #[test]
    fn negative_loop_offsets_use_lookahead_but_scene_starts_clamp_to_the_boundary() {
        let control = SequencerControl::new("boundaries".into(), 60.0, 4, 4).unwrap();
        control.add_track("Pulse".into()).unwrap();
        let first = control.define_pattern("First".into()).unwrap();
        let next = control.define_pattern("Next".into()).unwrap();
        control
            .set_pattern_steps(first, 0, &[0.25, 0.0, 0.0, 0.0])
            .unwrap();
        control
            .set_pattern_offsets(first, 0, &[-0.2, 0.0, 0.0, 0.0])
            .unwrap();
        control
            .set_pattern_steps(next, 0, &[0.75, 0.0, 0.0, 0.0])
            .unwrap();
        control
            .set_pattern_offsets(next, 0, &[-0.2, 0.0, 0.0, 0.0])
            .unwrap();
        control
            .set_timeline_arrangement("Main".into(), &[(0, first), (8, next)], Some(12))
            .unwrap();
        let mut runtime = SequencerRuntime::new(control);
        let mut events = Vec::new();
        for frame in 0..260 {
            runtime.begin_frame(100.0);
            if runtime.trigger(0) > 0.0 {
                events.push((frame, runtime.trigger(0)));
            }
        }
        assert_eq!(events, [(0, 0.25), (95, 0.25), (200, 0.75)]);
    }
    #[test]
    fn tempo_stop_restart_and_boundary_edits_are_coherent() {
        let (control, mut runtime) = fixture();
        runtime.begin_frame(800.0);
        control.stop();
        for _ in 0..200 {
            runtime.begin_frame(800.0);
            assert_eq!(runtime.trigger(0), 0.0);
        }
        control
            .set_steps(
                0,
                &[
                    0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                ],
            )
            .unwrap();
        control.publish_bpm(240.0).unwrap();
        control.restart();
        runtime.begin_frame(800.0);
        assert_eq!(runtime.trigger(0), 0.0);
        for _ in 0..49 {
            runtime.begin_frame(800.0);
        }
        runtime.begin_frame(800.0);
        assert_eq!(runtime.trigger(0), 1.0);
    }
    #[test]
    fn melodic_pitch_gate_velocity_and_note_off_are_sample_accurate() {
        let control = SequencerControl::new("melody".into(), 120.0, 16, 4).unwrap();
        control.add_track("Bass".into()).unwrap();
        let mut pitches = [440.0; 16];
        let mut gates = [0.5; 16];
        let mut velocities = [0.0; 16];
        pitches[0] = 110.0;
        gates[0] = 0.25;
        velocities[0] = 0.7;
        control
            .set_pattern_notes(0, 0, &pitches, &gates, &velocities)
            .unwrap();
        let mut runtime = SequencerRuntime::new(control);
        let mut observed = Vec::new();
        for frame in 0..101 {
            runtime.begin_frame(800.0);
            if runtime.trigger(0) > 0.0 || runtime.gate(0) > 0.0 {
                observed.push((
                    frame,
                    runtime.trigger(0),
                    runtime.pitch(0),
                    runtime.gate(0),
                    runtime.velocity(0),
                ));
            }
        }
        assert_eq!(observed.len(), 25);
        assert_eq!(observed[0], (0, 0.7_f32 as f64, 110.0, 1.0, 0.7_f32 as f64));
        assert_eq!(observed[1].1, 0.0);
        assert_eq!(runtime.gate(0), 0.0);
    }

    #[test]
    fn note_events_validate_boundaries_and_compile_chords_to_voice_tracks() {
        let control = SequencerControl::new("notes".into(), 120.0, 16, 4).unwrap();
        for name in ["Voice 1", "Voice 2"] {
            control.add_track(name.into()).unwrap();
        }
        let notes = [
            NoteEvent {
                id: 1,
                step: 0,
                pitch: 48,
                velocity: 127,
                duration: 4,
                legato: false,
            },
            NoteEvent {
                id: 2,
                step: 0,
                pitch: 55,
                velocity: 64,
                duration: 2,
                legato: false,
            },
        ];
        control.set_note_events(0, &[0, 1], 16, &notes).unwrap();
        assert_eq!(control.note_events(0, 0), notes);
        let pattern = control.pattern_at(0).unwrap();
        assert_eq!(pattern.velocities[0][0], 1.0);
        assert_eq!(pattern.velocities[1][0], 64.0 / 127.0);
        assert_eq!(pattern.gates[0][0], 4.0);
        assert!((pattern.pitches_hz[0][0] - 130.812_79).abs() < 0.001);

        let mut invalid = notes[0];
        invalid.id = 0;
        assert!(control.set_note_events(0, &[0, 1], 16, &[invalid]).is_err());
        invalid.id = 3;
        invalid.velocity = 0;
        assert!(control.set_note_events(0, &[0, 1], 16, &[invalid]).is_err());
        invalid.velocity = 100;
        invalid.step = 15;
        invalid.duration = 2;
        assert!(control.set_note_events(0, &[0, 1], 16, &[invalid]).is_err());
    }

    #[test]
    fn note_editor_keeps_degrees_and_divides_the_track_clock() {
        let control = SequencerControl::new("editor".into(), 120.0, 16, 4).unwrap();
        for name in ["First", "Second"] {
            control.add_track(name.into()).unwrap();
        }
        let first = NoteEvent {
            id: 1,
            step: 0,
            pitch: 60,
            velocity: 127,
            duration: 1,
            legato: false,
        };
        let second = NoteEvent {
            id: 2,
            step: 1,
            pitch: 64,
            ..first
        };
        let tracks = [0, 1];
        control
            .set_note_events(0, &tracks, 24, &[first, second])
            .unwrap();
        control.initialize_note_editor(&tracks);
        let (reference, mut settings) = control.note_editor(0).unwrap();
        assert_eq!(reference.degree(64), Some(37));
        settings.tonic = 2;
        settings.transpose = 3;
        settings.mono = true;
        settings.clock_divider = Some(2);
        control.configure_note_editor(&tracks, settings).unwrap();
        let authored = control.pattern_at(0).unwrap();
        assert_eq!(SequencerControl::midi_pitch(authored.pitches_hz[0][0]), 67);
        assert_eq!(SequencerControl::midi_pitch(authored.pitches_hz[0][1]), 71);
        assert_eq!(control.note_events(0, 0), [first, second]);
        assert_eq!(control.pattern_length(0, 0), Some(24));
        assert!(
            control
                .set_note_events(0, &tracks, 1, &[first, second])
                .is_err()
        );
        assert!(
            control
                .set_note_events(0, &tracks, 24, &[first, NoteEvent { step: 0, ..second }])
                .is_err()
        );
        let mut runtime = SequencerRuntime::new(control);
        let mut triggers = Vec::new();
        for sample in 0..40 {
            runtime.begin_frame(100.0);
            if runtime.trigger(0) > 0.0 {
                triggers.push(sample);
            }
        }
        assert_eq!(triggers, [0, 25]);
    }

    #[test]
    fn repeated_pitches_overlap_and_voice_stealing_is_oldest_first() {
        let control = SequencerControl::new("voices".into(), 120.0, 8, 4).unwrap();
        control.add_track("A".into()).unwrap();
        control.add_track("B".into()).unwrap();
        let notes = [
            NoteEvent {
                id: 1,
                step: 0,
                pitch: 60,
                velocity: 100,
                duration: 6,
                legato: false,
            },
            NoteEvent {
                id: 2,
                step: 1,
                pitch: 60,
                velocity: 90,
                duration: 6,
                legato: false,
            },
            NoteEvent {
                id: 3,
                step: 2,
                pitch: 67,
                velocity: 80,
                duration: 2,
                legato: false,
            },
        ];
        control.set_note_events(0, &[0, 1], 8, &notes).unwrap();
        let pattern = control.pattern_at(0).unwrap();
        assert_eq!(
            pattern.gates[0][0], 2.0,
            "oldest voice is truncated at steal"
        );
        assert_eq!(pattern.gates[1][1], 6.0);
        assert!(pattern.velocities[0][2] > 0.0);

        let oversized_chord = [
            NoteEvent {
                id: 4,
                step: 0,
                pitch: 48,
                velocity: 100,
                duration: 1,
                legato: false,
            },
            NoteEvent {
                id: 5,
                step: 0,
                pitch: 52,
                velocity: 100,
                duration: 1,
                legato: false,
            },
            NoteEvent {
                id: 6,
                step: 0,
                pitch: 55,
                velocity: 100,
                duration: 1,
                legato: false,
            },
        ];
        assert!(
            control
                .set_note_events(0, &[0, 1], 8, &oversized_chord)
                .is_err()
        );
    }

    #[test]
    fn note_duration_stop_and_quantized_pattern_switch_clear_gates() {
        let control = SequencerControl::new("lifecycle".into(), 60.0, 4, 4).unwrap();
        control.add_track("Voice".into()).unwrap();
        control.define_pattern("First".into()).unwrap();
        let next = control.define_pattern("Next".into()).unwrap();
        for (pattern, pitch) in [(0, 60), (next, 72)] {
            control
                .set_note_events(
                    pattern,
                    &[0],
                    4,
                    &[NoteEvent {
                        id: 1,
                        step: 0,
                        pitch,
                        velocity: 100,
                        duration: 3,
                        legato: false,
                    }],
                )
                .unwrap();
        }
        let mut runtime = SequencerRuntime::new(Arc::clone(&control));
        runtime.begin_frame(4.0);
        assert_eq!(runtime.gate(0), 1.0);
        control.queue_pattern_quantized(next, 1).unwrap();
        runtime.begin_frame(4.0);
        assert_eq!(control.active_pattern(), next);
        assert_eq!(runtime.gate(0), 0.0, "switch boundary emits a low gate");
        runtime.begin_frame(4.0);
        assert_eq!(runtime.gate(0), 1.0);
        assert!((runtime.pitch(0) - 523.251).abs() < 0.01);
        control.stop();
        runtime.begin_frame(4.0);
        assert_eq!(runtime.gate(0), 0.0);
        control.restart();
        runtime.begin_frame(4.0);
        assert_eq!(runtime.gate(0), 1.0);
    }
    #[test]
    fn queued_patterns_switch_only_at_boundary_for_sixteen_and_sixty_four_steps() {
        for steps in [16, 64] {
            let control = SequencerControl::new("patterns".into(), 120.0, steps, 4).unwrap();
            control.add_track("T".into()).unwrap();
            let first_index = control.define_pattern("First".into()).unwrap();
            let second = control.define_pattern("Second".into()).unwrap();
            let mut first = vec![0.0; steps];
            first[0] = 0.25;
            let mut next = vec![0.0; steps];
            next[0] = 0.75;
            control.set_pattern_steps(first_index, 0, &first).unwrap();
            control.set_pattern_steps(second, 0, &next).unwrap();
            let mut runtime = SequencerRuntime::new(Arc::clone(&control));
            runtime.begin_frame(8.0);
            assert_eq!(runtime.trigger(0), 0.25);
            control.queue_pattern(second).unwrap();
            for _ in 0..steps - 1 {
                runtime.begin_frame(8.0);
                assert_eq!(control.active_pattern(), 0);
            }
            runtime.begin_frame(8.0);
            assert_eq!(control.active_pattern(), second);
            assert_eq!(runtime.trigger(0), 0.75);
        }
    }
    #[test]
    fn authored_arrangement_advances_after_requested_pattern_repeats() {
        let control = SequencerControl::new("arrangement".into(), 120.0, 16, 4).unwrap();
        control.add_track("T".into()).unwrap();
        let foundation = control.define_pattern("Foundation".into()).unwrap();
        let broken = control.define_pattern("Broken".into()).unwrap();
        let mut first = [0.0; 16];
        first[0] = 0.25;
        let mut second = [0.0; 16];
        second[0] = 0.75;
        control.set_pattern_steps(foundation, 0, &first).unwrap();
        control.set_pattern_steps(broken, 0, &second).unwrap();
        control
            .set_arrangement(&[(foundation, 2), (broken, 1)])
            .unwrap();
        let mut runtime = SequencerRuntime::new(Arc::clone(&control));
        let mut starts = Vec::new();
        for _ in 0..49 {
            runtime.begin_frame(8.0);
            if runtime.trigger(0) > 0.0 {
                starts.push(runtime.trigger(0));
            }
        }
        assert_eq!(starts, [0.25, 0.25, 0.75, 0.75]);
        assert_eq!(control.active_pattern(), broken);
    }
    #[test]
    fn mute_and_solo_preserve_pattern_and_have_coherent_precedence() {
        let (control, mut runtime) = fixture();
        let before = control.pattern();
        control.toggle_mute(0).unwrap();
        runtime.begin_frame(800.0);
        assert_eq!(runtime.trigger(0), 0.0);
        assert_eq!(control.pattern().velocities, before.velocities);
        control.toggle_solo(1).unwrap();
        assert!(!control.track_enabled(0));
        assert!(control.track_enabled(1));
        control.toggle_mute(1).unwrap();
        assert!(!control.track_enabled(1));
        control.toggle_solo(1).unwrap();
        assert!(!control.track_enabled(0));
        control.toggle_mute(0).unwrap();
        assert!(control.track_enabled(0));
    }
    #[test]
    fn independent_lengths_wrap_and_duplicated_patterns_do_not_alias() {
        let control = SequencerControl::new("polymeter".into(), 120.0, 64, 4).unwrap();
        control.add_track("Three".into()).unwrap();
        control.add_track("Five".into()).unwrap();
        let source = control.define_pattern("Source".into()).unwrap();
        control
            .set_pattern_steps(source, 0, &[1.0, 0.0, 0.0])
            .unwrap();
        control
            .set_pattern_steps(source, 1, &[1.0, 0.0, 0.0, 0.0, 0.0])
            .unwrap();
        let copy = control.duplicate_pattern(source, "Copy".into()).unwrap();
        control.toggle(0, 1).unwrap();
        assert_eq!(control.pattern_at(source).unwrap().velocities[0][1], 0.0);
        assert_eq!(control.pattern_at(copy).unwrap().velocities[0][1], 1.0);
        control.queue_pattern(source).unwrap();
        let mut runtime = SequencerRuntime::new(control);
        let mut three = Vec::new();
        let mut five = Vec::new();
        for frame in 0..16 {
            runtime.begin_frame(8.0);
            if runtime.trigger(0) > 0.0 {
                three.push(frame);
            }
            if runtime.trigger(1) > 0.0 {
                five.push(frame);
            }
        }
        assert_eq!(three, [0, 3, 6, 9, 12, 15]);
        assert_eq!(five, [0, 5, 10, 15]);
    }

    #[test]
    fn timeline_scenes_launch_on_exact_steps_and_stop_cleanly() {
        let control = SequencerControl::new("timeline".into(), 120.0, 128, 4).unwrap();
        control.add_track("Pulse".into()).unwrap();
        let a = control.define_pattern("A".into()).unwrap();
        let b = control.define_pattern("B".into()).unwrap();
        control.set_pattern_steps(a, 0, &[0.25, 0.0, 0.0]).unwrap();
        control
            .set_pattern_steps(b, 0, &[0.75, 0.0, 0.0, 0.0, 0.0])
            .unwrap();
        control
            .set_timeline_arrangement("Test".into(), &[(0, a), (8, b)], Some(16))
            .unwrap();
        let mut runtime = SequencerRuntime::new(Arc::clone(&control));
        let mut starts = Vec::new();
        for frame in 0..17 {
            runtime.begin_frame(8.0);
            if runtime.trigger(0) > 0.0 {
                starts.push((frame, runtime.trigger(0)));
            }
        }
        assert_eq!(
            starts,
            [(0, 0.25), (3, 0.25), (6, 0.25), (8, 0.75), (13, 0.75)]
        );
        assert_eq!(control.arrangement_status().unwrap().current_section, "B");
        assert!(control.arrangement_status().unwrap().finished);
        assert!(!control.playing());
        assert_eq!(runtime.gate(0), 0.0);
    }

    #[test]
    fn live_scene_override_is_quantized_and_next_timeline_entry_reclaims_ownership() {
        let control = SequencerControl::new("override".into(), 120.0, 32, 4).unwrap();
        control.add_track("T".into()).unwrap();
        let scheduled = control.define_pattern("Scheduled".into()).unwrap();
        let live = control.define_pattern("Live".into()).unwrap();
        let next = control.define_pattern("Next".into()).unwrap();
        for (pattern, velocity) in [(scheduled, 0.2), (live, 0.6), (next, 0.9)] {
            control.set_pattern_steps(pattern, 0, &[velocity]).unwrap();
        }
        control
            .set_timeline_arrangement("Main".into(), &[(0, scheduled), (12, next)], Some(20))
            .unwrap();
        let mut runtime = SequencerRuntime::new(Arc::clone(&control));
        runtime.begin_frame(8.0);
        control.queue_scene(live, 4).unwrap();
        for _ in 0..3 {
            runtime.begin_frame(8.0);
            assert_eq!(control.active_pattern(), scheduled);
        }
        runtime.begin_frame(8.0);
        assert_eq!(control.active_pattern(), live);
        for _ in 0..8 {
            runtime.begin_frame(8.0);
        }
        assert_eq!(control.active_pattern(), next);
    }

    #[test]
    fn quantized_clip_launch_starts_locally_at_zero_and_preserves_other_tracks() {
        let control = SequencerControl::new("clips".into(), 120.0, 32, 4).unwrap();
        control.add_track("A".into()).unwrap();
        control.add_track("B".into()).unwrap();
        let scene = control.define_pattern("Scene".into()).unwrap();
        let alternate = control.define_pattern("clip:Alternate A".into()).unwrap();
        control
            .set_pattern_steps(scene, 0, &[0.2, 0.0, 0.0])
            .unwrap();
        control
            .set_pattern_steps(scene, 1, &[0.4, 0.0, 0.0, 0.0, 0.0])
            .unwrap();
        control
            .set_pattern_steps(alternate, 0, &[0.9, 0.0, 0.0, 0.0])
            .unwrap();
        control
            .set_scene_membership(scene, &[(0, Some(scene)), (1, Some(scene))])
            .unwrap();
        control
            .set_timeline_arrangement("Main".into(), &[(0, scene)], Some(16))
            .unwrap();
        let mut runtime = SequencerRuntime::new(Arc::clone(&control));
        runtime.begin_frame(8.0);
        assert_eq!(runtime.trigger(0), 0.2_f32 as f64);
        assert_eq!(runtime.trigger(1), 0.4_f32 as f64);
        control.queue_clip(0, alternate, 4).unwrap();
        for _ in 0..3 {
            runtime.begin_frame(8.0);
            assert_eq!(control.active_clip(0), Some(scene));
        }
        runtime.begin_frame(8.0);
        assert_eq!(runtime.trigger(0), 0.9_f32 as f64);
        assert_eq!(control.active_clip(0), Some(alternate));
        runtime.begin_frame(8.0);
        assert_eq!(runtime.trigger(1), 0.4_f32 as f64);
        for _ in 0..3 {
            runtime.begin_frame(8.0);
        }
        assert_eq!(runtime.trigger(0), 0.9_f32 as f64);
    }

    #[test]
    fn eight_tracks_is_a_viewport_not_a_musical_model_limit() {
        let control = SequencerControl::new("wide".into(), 120.0, 16, 4).unwrap();
        for track in 0..12 {
            control.add_track(format!("Track {track}")).unwrap();
        }
        control.set_steps(11, &[0.75]).unwrap();
        let mut runtime = SequencerRuntime::new(Arc::clone(&control));
        runtime.begin_frame(8.0);
        assert_eq!(control.track_count(), 12);
        assert_eq!(runtime.trigger(11), 0.75);
    }

    #[test]
    fn viewed_pattern_and_sixteen_step_page_are_independent_of_playback() {
        let control = SequencerControl::new("editing".into(), 120.0, 64, 4).unwrap();
        control.add_track("Track".into()).unwrap();
        let playing = control.define_pattern("Playing".into()).unwrap();
        let viewed = control.define_pattern("Viewed".into()).unwrap();
        control.set_pattern_steps(playing, 0, &[0.0; 32]).unwrap();
        control.set_pattern_steps(viewed, 0, &[0.0; 32]).unwrap();
        control.view_pattern(viewed).unwrap();
        control.execute("page:next").unwrap();
        control.execute("toggle:1").unwrap();
        assert_eq!(control.step_bank(), 2);
        assert_eq!(control.pattern_at(viewed).unwrap().velocities[0][16], 1.0);
        assert_eq!(control.pattern_at(playing).unwrap().velocities[0][16], 0.0);
        control.execute("toggle:2").unwrap();
        assert_eq!(control.pattern_at(viewed).unwrap().velocities[0][17], 1.0);
        assert_eq!(control.active_pattern(), playing);
    }

    #[test]
    fn canonical_lua_save_reload_is_deterministic_and_uses_stable_targets() {
        let control = SequencerControl::new("persist".into(), 123.0, 64, 4).unwrap();
        control.add_track("Bass".into()).unwrap();
        let a = control.define_pattern("A".into()).unwrap();
        control.set_pattern_steps(a, 0, &[1.0, 0.0, 0.5]).unwrap();
        control.set_arrangement(&[(a, 2)]).unwrap();
        let path =
            std::env::temp_dir().join(format!("meldritch2-project-{}.lua", std::process::id()));
        control.save_project(&path).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        control.save_project(&path).unwrap();
        assert_eq!(first, std::fs::read_to_string(&path).unwrap());
        control.clear_track(0).unwrap();
        control.load_project(&path).unwrap();
        assert_eq!(control.pattern_at(a).unwrap().velocities[0][2], 0.5);
        let wrong = SequencerControl::new("wrong".into(), 123.0, 64, 4).unwrap();
        wrong.add_track("Renamed".into()).unwrap();
        assert!(
            wrong
                .load_project(&path)
                .unwrap_err()
                .contains("identities")
        );
        std::fs::remove_file(path).unwrap();
    }
}
