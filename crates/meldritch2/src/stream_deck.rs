//! Lua-authored control surfaces projected onto Stream Deck XL hardware.
//!
//! Musical mutations are applied by [`SurfaceRuntime`] on the UI owner thread.
//! The HID worker only discovers devices, reads edges, renders images, and
//! applies bounded presentation updates.
//! Input overflow drops the newest edge and increments `dropped_inputs`;
//! presentation overflow invalidates the frame so the UI owner retries a full
//! refresh. Disconnects retain the latest visual state for the next device.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use elgato_streamdeck::{StreamDeckInput, info::Kind};
use font8x8::UnicodeFonts;
use image::{DynamicImage, Rgb, RgbImage};

use crate::panel::{Gesture, Panel};
use crate::{
    compiler::ControlHandle,
    model::{
        ControlPage, ControlSurface, Performance, SurfaceAction, SurfaceButton, SurfaceButtonMode,
    },
};

pub(crate) fn default_surface(
    panel: &Panel,
    groups: &[crate::panel::ControlGroup],
    transport: bool,
) -> Option<ControlSurface> {
    let rows = panel.rows();
    if rows.is_empty() && !transport {
        return None;
    }
    let count = groups.len().max(1);
    let button = |index: u8, label: &str, action| SurfaceButton {
        id: index.to_string(),
        index,
        label: label.into(),
        icon: None,
        color: [20, 40, 70],
        active_color: [20, 120, 80],
        mode: SurfaceButtonMode::Momentary,
        press: Some(action),
        release: None,
    };
    let pages = (0..count)
        .map(|page| {
            let mut buttons = groups
                .get(page)
                .into_iter()
                .flat_map(|group| &group.indices)
                .enumerate()
                .map(|(index, &row)| {
                    button(
                        index as u8,
                        rows[row].label(),
                        SurfaceAction::Command(format!("control:select:{}", rows[row].id())),
                    )
                })
                .collect::<Vec<_>>();
            if count > 1 {
                buttons.push(button(
                    24,
                    "PREV",
                    SurfaceAction::Page(((page + count - 1) % count).to_string()),
                ));
                buttons.push(button(
                    25,
                    "NEXT",
                    SurfaceAction::Page(((page + 1) % count).to_string()),
                ));
            }
            if !rows.is_empty() {
                for (index, label, command) in
                    [(26, "-", "control:decrease"), (27, "+", "control:increase")]
                {
                    buttons.push(button(index, label, SurfaceAction::Command(command.into())));
                }
            }
            if transport {
                buttons.push(button(
                    30,
                    "PLAY",
                    SurfaceAction::Command("transport".into()),
                ));
                buttons.push(button(
                    31,
                    "RESET",
                    SurfaceAction::Command("restart".into()),
                ));
            }
            ControlPage {
                id: page.to_string(),
                buttons,
            }
        })
        .collect();
    Some(ControlSurface {
        id: "default".into(),
        device: "stream_deck_xl".into(),
        initial_page: "0".into(),
        pages,
    })
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ButtonVisual {
    pub id: String,
    pub label: String,
    pub icon: Option<String>,
    pub color: [u8; 3],
    pub active: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ButtonEdge {
    pub index: u8,
    pub pressed: bool,
}

pub struct SurfaceRuntime {
    surface: ControlSurface,
    page: String,
    active: BTreeSet<String>,
    pressed: [bool; 32],
    controls: BTreeMap<String, (ControlHandle, f64)>,
    performance: Option<Performance>,
    sent: [Option<ButtonVisual>; 32],
    invalidated: bool,
    focus: Option<Panel>,
}

impl SurfaceRuntime {
    pub fn new(
        surface: ControlSurface,
        controls: Vec<(ControlHandle, f64)>,
        performance: Option<Performance>,
    ) -> Self {
        Self {
            page: surface.initial_page.clone(),
            surface,
            active: BTreeSet::new(),
            pressed: [false; 32],
            controls: controls
                .into_iter()
                .map(|(handle, initial)| (handle.id().to_owned(), (handle, initial)))
                .collect(),
            performance,
            sent: std::array::from_fn(|_| None),
            invalidated: true,
            focus: None,
        }
    }

    pub fn with_focus(
        mut self,
        controls: Vec<(ControlHandle, f64)>,
        selected: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.focus = Some(Panel::with_selection(controls, selected));
        self
    }

    pub(crate) fn with_shared_focus(
        mut self,
        controls: Vec<(ControlHandle, f64)>,
        selected: Arc<std::sync::atomic::AtomicUsize>,
        pickup: Arc<std::sync::Mutex<crate::panel::PickupState>>,
    ) -> Self {
        self.focus = Some(Panel::with_selection_and_pickup(controls, selected, pickup));
        self
    }

    pub fn page(&self) -> &str {
        &self.page
    }

    pub fn focused_control_id(&self) -> Option<&str> {
        let focus = self.focus.as_ref()?;
        focus
            .selected()
            .and_then(|index| focus.rows().get(index))
            .map(|row| row.id())
    }

    pub fn invalidate(&mut self) {
        self.invalidated = true;
    }

    pub fn input(&mut self, edge: ButtonEdge) -> Result<(), String> {
        let index = usize::from(edge.index);
        if index >= self.pressed.len() || self.pressed[index] == edge.pressed {
            return Ok(());
        }
        self.pressed[index] = edge.pressed;
        let button = self
            .surface
            .pages
            .iter()
            .find(|page| page.id == self.page)
            .and_then(|page| {
                page.buttons
                    .iter()
                    .find(|button| button.index == edge.index)
            })
            .cloned();
        let Some(button) = button else { return Ok(()) };
        match button.mode {
            SurfaceButtonMode::Momentary => {
                if edge.pressed {
                    self.active.insert(button.id.clone());
                    self.apply(button.press.as_ref())?;
                } else {
                    self.active.remove(&button.id);
                    self.apply(button.release.as_ref())?;
                }
            }
            SurfaceButtonMode::Toggle if edge.pressed => {
                if self.active.remove(&button.id) {
                    self.apply(button.release.as_ref())?;
                } else {
                    self.active.insert(button.id.clone());
                    self.apply(button.press.as_ref())?;
                }
            }
            SurfaceButtonMode::Toggle => {}
        }
        Ok(())
    }

    fn apply(&mut self, action: Option<&SurfaceAction>) -> Result<(), String> {
        match action {
            None => {}
            Some(SurfaceAction::Refresh) => self.invalidated = true,
            Some(SurfaceAction::Page(page)) => self.page.clone_from(page),
            Some(SurfaceAction::Command(command)) => {
                if matches!(command.as_str(), "control:decrease" | "control:increase") {
                    let gesture = if command == "control:decrease" {
                        Gesture::Decrease
                    } else {
                        Gesture::Increase
                    };
                    self.focus
                        .as_mut()
                        .ok_or("surface adjustment requires a control panel")?
                        .apply(gesture)?;
                } else if let Some(id) = command.strip_prefix("control:select:") {
                    self.focus
                        .as_ref()
                        .ok_or("surface control selection requires a performance focus")?
                        .select_id(id)?;
                    self.invalidated = true;
                } else if let Some(bank) = command.strip_prefix("faders:bank:") {
                    let bank = bank
                        .parse::<usize>()
                        .map_err(|_| "invalid APC fader bank")?;
                    let mapping = self
                        .performance
                        .as_ref()
                        .and_then(|performance| performance.apc.as_ref())
                        .ok_or("fader bank selection requires an APC mapping")?;
                    if bank >= mapping.fader_banks.len() {
                        return Err(format!("APC fader bank {bank} is out of range"));
                    }
                    mapping.fader_bank.store(bank, Ordering::Release);
                    self.invalidated = true;
                } else {
                    self.performance
                        .as_ref()
                        .ok_or("surface command requires a performance model")?
                        .sequencer
                        .execute(command)?;
                }
            }
            Some(SurfaceAction::Control { id, value }) => self
                .controls
                .get(id)
                .ok_or_else(|| format!("surface targets unavailable control '{id}'"))?
                .0
                .publish(*value)?,
        }
        Ok(())
    }

    fn control_active(&self, button: &SurfaceButton) -> Option<bool> {
        if let Some(SurfaceAction::Command(command)) = button.press.as_ref()
            && let Some(id) = command.strip_prefix("control:select:")
        {
            let focus = self.focus.as_ref()?;
            return Some(
                focus
                    .selected()
                    .and_then(|index| focus.rows().get(index))
                    .is_some_and(|row| row.id() == id),
            );
        }
        if let Some(SurfaceAction::Command(command)) = button.press.as_ref()
            && let Some(bank) = command.strip_prefix("faders:bank:")
        {
            let mapping = self.performance.as_ref()?.apc.as_ref()?;
            return Some(
                bank.parse::<usize>().ok() == Some(mapping.fader_bank.load(Ordering::Acquire)),
            );
        }
        if matches!(button.press.as_ref(), Some(SurfaceAction::Command(command)) if command == "transport")
        {
            return self
                .performance
                .as_ref()
                .map(|performance| performance.sequencer.playing());
        }
        let SurfaceAction::Control { id, value } = button.press.as_ref()? else {
            return None;
        };
        let (handle, initial) = self.controls.get(id)?;
        let current = handle.override_value().unwrap_or(*initial);
        Some((current - value).abs() <= 1e-9)
    }

    pub fn updates(&mut self) -> Vec<(u8, ButtonVisual)> {
        let Some(page) = self.surface.pages.iter().find(|page| page.id == self.page) else {
            return Vec::new();
        };
        let mut frame: [Option<ButtonVisual>; 32] = std::array::from_fn(|_| None);
        for button in &page.buttons {
            let active = self
                .control_active(button)
                .unwrap_or_else(|| self.active.contains(&button.id));
            frame[usize::from(button.index)] = Some(ButtonVisual {
                id: button.id.clone(),
                label: button.label.clone(),
                icon: button.icon.clone(),
                color: if active {
                    button.active_color
                } else {
                    button.color
                },
                active,
            });
        }
        let mut updates = Vec::new();
        for (index, visual) in frame.iter().enumerate() {
            if self.invalidated || self.sent[index] != *visual {
                updates.push((
                    index as u8,
                    visual.clone().unwrap_or_else(|| ButtonVisual {
                        id: String::new(),
                        label: String::new(),
                        icon: None,
                        color: [0, 0, 0],
                        active: false,
                    }),
                ));
            }
        }
        self.sent = frame;
        self.invalidated = false;
        updates
    }
}

fn button_image(visual: &ButtonVisual, size: (usize, usize)) -> DynamicImage {
    let mut image = RgbImage::from_pixel(size.0 as u32, size.1 as u32, Rgb(visual.color));
    let white = Rgb([255, 255, 255]);
    let draw_text = |image: &mut RgbImage, label: &str, top: usize, height: usize| {
        let lines: Vec<&str> = label.split('\n').filter(|line| !line.is_empty()).collect();
        if lines.is_empty() { return; }
        let max_chars = lines.iter().map(|line| line.chars().count()).max().unwrap_or(1);
        let scale = ((size.0.saturating_sub(8) / (8 * max_chars.max(1)))
            .min(height / (9 * lines.len()))).max(1);
        let total_height = (9 * lines.len() - 1) * scale;
        let start_y = top + height.saturating_sub(total_height) / 2;
        for (line_index, line) in lines.iter().enumerate() {
            let width = line.chars().count() * 8 * scale;
            let start_x = size.0.saturating_sub(width) / 2;
            for (char_index, character) in line.chars().enumerate() {
                let Some(glyph) = font8x8::BASIC_FONTS.get(character) else { continue; };
                for (row, bits) in glyph.iter().enumerate() {
                    for column in 0..8 {
                        if bits & (1 << column) == 0 { continue; }
                        for y in 0..scale {
                            for x in 0..scale {
                                let px = start_x + char_index * 8 * scale + column * scale + x;
                                let py = start_y + line_index * 9 * scale + row * scale + y;
                                if px < size.0 && py < size.1 {
                                    image.put_pixel(px as u32, py as u32, white);
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    if let Some(icon) = visual.icon.as_deref() {
        // Scale the symbol to the key instead of drawing an 18-pixel thumbnail.
        let side = size.0.saturating_sub(12).min(size.1 * 3 / 5);
        let start_x = (size.0 - side) / 2;
        let start_y = 4;
        for y in 0..side {
            for x in 0..side {
                let u = (x * 24 / side) as i32;
                let v = (y * 24 / side) as i32;
                let dx = u - 12;
                let dy = v - 12;
                let lit = match icon {
                    "square" => (3..21).contains(&u) && (3..21).contains(&v),
                    "circle" => dx * dx + dy * dy <= 100,
                    "triangle" => (3..22).contains(&v) && dx.abs() <= v / 2,
                    "bars" => matches!(u, 3..=6 | 10..=13 | 17..=20) && v >= 3,
                    "note" => ((u - 7).pow(2) + (v - 18).pow(2) <= 22)
                        || ((10..=12).contains(&u) && (3..=18).contains(&v))
                        || ((12..=19).contains(&u) && (3..=6).contains(&v)),
                    "clock" => (80..=125).contains(&(dx * dx + dy * dy))
                        || (dx.abs() <= 1 && (-7..=0).contains(&dy))
                        || (dy.abs() <= 1 && (0..=6).contains(&dx)),
                    "wave" => (v - (12 + (7.0 * (f64::from(u) * std::f64::consts::TAU / 24.0).sin()) as i32)).abs() <= 1,
                    "drum" => ((3..=20).contains(&u) && (7..=18).contains(&v)
                        && (v == 7 || v == 18 || u == 3 || u == 20))
                        || ((4..=19).contains(&u) && (v - (7 + (u - 4) % 6)).abs() <= 1),
                    "back" => (dx.abs() <= 9 && dy.abs() <= 1)
                        || ((-9..=0).contains(&dx) && (dy.abs() - (dx + 9)).abs() <= 1),
                    _ => false,
                };
                if lit && start_y + y < size.1 {
                    image.put_pixel((start_x + x) as u32, (start_y + y) as u32, white);
                }
            }
        }
        let top = (start_y + side + 2).min(size.1);
        draw_text(&mut image, &visual.label, top, size.1 - top);
    } else {
        // Short labels and Roman numerals occupy the entire key face.
        draw_text(&mut image, &visual.label, 0, size.1);
    }
    DynamicImage::ImageRgb8(image)
}

enum Presentation {
    Update(Vec<(u8, ButtonVisual)>),
}

pub struct StreamDeckSession {
    runtime: SurfaceRuntime,
    inputs: Receiver<ButtonEdge>,
    presentation: SyncSender<Presentation>,
    stop: Arc<AtomicBool>,
    dropped_inputs: Arc<AtomicU64>,
    thread: Option<thread::JoinHandle<Result<(), String>>>,
    status: Arc<AtomicU8>,
}

impl StreamDeckSession {
    pub fn start(runtime: SurfaceRuntime) -> Self {
        let (input_tx, inputs) = mpsc::sync_channel(128);
        let (presentation, presentation_rx) = mpsc::sync_channel(8);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let dropped_inputs = Arc::new(AtomicU64::new(0));
        let worker_drops = Arc::clone(&dropped_inputs);
        let status = Arc::new(AtomicU8::new(0));
        let worker_status = Arc::clone(&status);
        let thread = thread::spawn(move || {
            hardware_worker(
                worker_stop,
                input_tx,
                presentation_rx,
                worker_drops,
                worker_status,
            )
        });
        Self {
            runtime,
            inputs,
            presentation,
            stop,
            dropped_inputs,
            thread: Some(thread),
            status,
        }
    }

    pub fn poll(&mut self) -> Result<(), String> {
        while let Ok(edge) = self.inputs.try_recv() {
            self.runtime.input(edge)?;
        }
        let updates = self.runtime.updates();
        if !updates.is_empty()
            && self
                .presentation
                .try_send(Presentation::Update(updates))
                .is_err()
        {
            self.runtime.invalidate();
        }
        Ok(())
    }

    pub(crate) fn status(&self) -> &'static str {
        match self.status.load(Ordering::Relaxed) {
            1 => "access unavailable",
            2 => "connected",
            _ => "searching",
        }
    }

    pub fn dropped_inputs(&self) -> u64 {
        self.dropped_inputs.load(Ordering::Relaxed)
    }
}

fn hardware_worker(
    stop: Arc<AtomicBool>,
    input: SyncSender<ButtonEdge>,
    presentation: Receiver<Presentation>,
    dropped_inputs: Arc<AtomicU64>,
    status: Arc<AtomicU8>,
) -> Result<(), String> {
    let mut visuals: [Option<ButtonVisual>; 32] = std::array::from_fn(|_| None);
    while !stop.load(Ordering::Acquire) {
        while let Ok(Presentation::Update(updates)) = presentation.try_recv() {
            for (key, visual) in updates {
                visuals[usize::from(key)] = Some(visual);
            }
        }
        let Ok(mut hid) = elgato_streamdeck::new_hidapi() else {
            status.store(1, Ordering::Relaxed);
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        let _ = elgato_streamdeck::refresh_device_list(&mut hid);
        let candidate = elgato_streamdeck::list_devices(&hid)
            .into_iter()
            .find(|(kind, _)| matches!(kind, Kind::Xl | Kind::XlV2 | Kind::XlV2Module));
        let Some((kind, serial)) = candidate else {
            status.store(0, Ordering::Relaxed);
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        let Ok(deck) = elgato_streamdeck::StreamDeck::connect(&hid, kind, &serial) else {
            status.store(1, Ordering::Relaxed);
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        status.store(2, Ordering::Relaxed);
        let _ = deck.set_brightness(70);
        let mut buttons = vec![false; usize::from(kind.key_count())];
        let mut connected = true;
        let mut dirty = (0..32).collect::<BTreeSet<_>>();
        while connected && !stop.load(Ordering::Acquire) {
            while let Ok(Presentation::Update(updates)) = presentation.try_recv() {
                for (key, visual) in updates {
                    visuals[usize::from(key)] = Some(visual);
                    dirty.insert(key);
                }
            }
            if !dirty.is_empty() {
                for key in std::mem::take(&mut dirty) {
                    if let Some(visual) = &visuals[usize::from(key)]
                        && deck
                            .set_button_image(
                                key,
                                button_image(visual, kind.key_image_format().size),
                            )
                            .is_err()
                    {
                        connected = false;
                        break;
                    }
                }
                if connected && deck.flush().is_err() {
                    connected = false;
                }
            }
            match deck.read_input(Some(Duration::from_millis(25))) {
                Ok(StreamDeckInput::ButtonStateChange(next)) => {
                    for (index, (&before, &after)) in buttons.iter().zip(&next).enumerate() {
                        if before != after
                            && input
                                .try_send(ButtonEdge {
                                    index: index as u8,
                                    pressed: after,
                                })
                                .is_err()
                        {
                            dropped_inputs.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    buttons = next;
                }
                Ok(StreamDeckInput::NoData) => {}
                Ok(_) => {}
                Err(_) => connected = false,
            }
        }
        for (index, pressed) in buttons.into_iter().enumerate() {
            if pressed
                && input
                    .try_send(ButtonEdge {
                        index: index as u8,
                        pressed: false,
                    })
                    .is_err()
            {
                dropped_inputs.fetch_add(1, Ordering::Relaxed);
            }
        }
        if connected && stop.load(Ordering::Acquire) {
            return shutdown_animation(&deck, kind);
        }
    }
    Ok(())
}

fn shutdown_animation(deck: &elgato_streamdeck::StreamDeck, kind: Kind) -> Result<(), String> {
    const FRAME_TIME: Duration = Duration::from_millis(75);
    const ANIMATION_TIME: Duration = Duration::from_millis(1_500);
    let size = kind.key_image_format().size;
    let count = usize::from(kind.key_count()).min(32);
    let mut first_error = None;
    let started = Instant::now();
    for frame in 0..20 {
        for key in 0..count {
            let row = key / 8;
            let column = key % 8;
            let offset = if (row + column + frame) % 4 < 2 {
                0
            } else {
                12
            };
            let color = crate::performance_ui::LOSPEC500
                [(row + column + frame * 2 + offset) % crate::performance_ui::LOSPEC500.len()];
            let visual = ButtonVisual {
                id: "shutdown".into(),
                label: String::new(),
                icon: None,
                color,
                active: false,
            };
            if let Err(error) = deck.set_button_image(key as u8, button_image(&visual, size)) {
                first_error.get_or_insert_with(|| error.to_string());
            }
        }
        if let Err(error) = deck.flush() {
            first_error.get_or_insert_with(|| error.to_string());
        }
        let deadline = FRAME_TIME * (frame + 1) as u32;
        if started.elapsed() >= ANIMATION_TIME {
            break;
        }
        if let Some(remaining) = deadline.checked_sub(started.elapsed()) {
            thread::sleep(remaining);
        }
    }
    let black = ButtonVisual {
        id: "clear".into(),
        label: String::new(),
        icon: None,
        color: [0, 0, 0],
        active: false,
    };
    for key in 0..count {
        if let Err(error) = deck.set_button_image(key as u8, button_image(&black, size)) {
            first_error.get_or_insert_with(|| error.to_string());
        }
    }
    if let Err(error) = deck.flush() {
        first_error.get_or_insert_with(|| error.to_string());
    }
    first_error.map_or(Ok(()), |error| {
        Err(format!("Stream Deck shutdown animation failed: {error}"))
    })
}

impl Drop for StreamDeckSession {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl StreamDeckSession {
    pub fn begin_shutdown(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn finish(&mut self) -> Result<(), String> {
        self.begin_shutdown();
        match self.thread.take() {
            Some(thread) => thread
                .join()
                .map_err(|_| "Stream Deck worker panicked".to_owned())?,
            None => Ok(()),
        }
    }
}

#[derive(Default)]
pub struct SimulatedAdapter {
    pub uploads: Vec<(u8, ButtonVisual)>,
    connected: bool,
}

impl SimulatedAdapter {
    pub fn connect(&mut self, runtime: &mut SurfaceRuntime) {
        self.connected = true;
        runtime.invalidate();
        self.refresh(runtime);
    }
    pub fn disconnect(&mut self) {
        self.connected = false;
    }
    pub fn input(&mut self, runtime: &mut SurfaceRuntime, edge: ButtonEdge) -> Result<(), String> {
        if self.connected {
            runtime.input(edge)?;
            self.refresh(runtime);
        }
        Ok(())
    }
    pub fn refresh(&mut self, runtime: &mut SurfaceRuntime) {
        if self.connected {
            self.uploads.extend(runtime.updates());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{ControlPage, Performance, SurfaceAction, SurfaceButton},
        sequencer::SequencerControl,
    };

    fn button(
        id: &str,
        index: u8,
        mode: SurfaceButtonMode,
        press: SurfaceAction,
        release: Option<SurfaceAction>,
    ) -> SurfaceButton {
        SurfaceButton {
            id: id.into(),
            index,
            label: id.into(),
            icon: None,
            color: [1, 2, 3],
            active_color: [8, 9, 10],
            mode,
            press: Some(press),
            release,
        }
    }
    fn runtime() -> SurfaceRuntime {
        SurfaceRuntime::new(
            ControlSurface {
                id: "test".into(),
                device: "stream_deck_xl".into(),
                initial_page: "main".into(),
                pages: vec![
                    ControlPage {
                        id: "main".into(),
                        buttons: vec![button(
                            "next",
                            31,
                            SurfaceButtonMode::Momentary,
                            SurfaceAction::Page("modes".into()),
                            None,
                        )],
                    },
                    ControlPage {
                        id: "modes".into(),
                        buttons: vec![
                            button(
                                "toggle",
                                0,
                                SurfaceButtonMode::Toggle,
                                SurfaceAction::Refresh,
                                Some(SurfaceAction::Refresh),
                            ),
                            button(
                                "back",
                                31,
                                SurfaceButtonMode::Momentary,
                                SurfaceAction::Page("main".into()),
                                None,
                            ),
                        ],
                    },
                ],
            },
            Vec::new(),
            None,
        )
    }

    #[test]
    fn simulation_maps_edges_pages_toggles_cache_and_reconnects() {
        let mut runtime = runtime();
        let mut adapter = SimulatedAdapter::default();
        adapter.connect(&mut runtime);
        assert_eq!(adapter.uploads.len(), 32);
        adapter.refresh(&mut runtime);
        assert_eq!(adapter.uploads.len(), 32, "unchanged frame was uploaded");
        adapter
            .input(
                &mut runtime,
                ButtonEdge {
                    index: 31,
                    pressed: true,
                },
            )
            .unwrap();
        assert_eq!(runtime.page(), "modes");
        adapter
            .input(
                &mut runtime,
                ButtonEdge {
                    index: 31,
                    pressed: false,
                },
            )
            .unwrap();
        adapter
            .input(
                &mut runtime,
                ButtonEdge {
                    index: 0,
                    pressed: true,
                },
            )
            .unwrap();
        assert!(
            adapter
                .uploads
                .iter()
                .rev()
                .find(|(_, visual)| visual.id == "toggle")
                .unwrap()
                .1
                .active
        );
        adapter
            .input(
                &mut runtime,
                ButtonEdge {
                    index: 0,
                    pressed: false,
                },
            )
            .unwrap();
        adapter
            .input(
                &mut runtime,
                ButtonEdge {
                    index: 0,
                    pressed: true,
                },
            )
            .unwrap();
        assert!(
            !adapter
                .uploads
                .iter()
                .rev()
                .find(|(_, visual)| visual.id == "toggle")
                .unwrap()
                .1
                .active
        );
        adapter.disconnect();
        let before = adapter.uploads.len();
        adapter.refresh(&mut runtime);
        assert_eq!(adapter.uploads.len(), before);
        adapter.connect(&mut runtime);
        assert_eq!(adapter.uploads.len(), before + 32);
    }

    #[test]
    fn commands_use_the_shared_sequencer_mutation_path() {
        let sequence = SequencerControl::new("surface".into(), 120.0, 16, 4).unwrap();
        sequence.stop();
        let surface = ControlSurface {
            id: "commands".into(),
            device: "stream_deck_xl".into(),
            initial_page: "main".into(),
            pages: vec![ControlPage {
                id: "main".into(),
                buttons: vec![button(
                    "transport",
                    0,
                    SurfaceButtonMode::Momentary,
                    SurfaceAction::Command("transport".into()),
                    None,
                )],
            }],
        };
        let performance = Performance {
            layout: "step_grid".into(),
            sequencer: Arc::clone(&sequence),
            key_bindings: Vec::new(),
            apc: None,
            project_file: None,
            control_focus: None,
        };
        let mut runtime = SurfaceRuntime::new(surface, Vec::new(), Some(performance));
        runtime
            .input(ButtonEdge {
                index: 0,
                pressed: true,
            })
            .unwrap();
        assert!(sequence.playing());
    }

    #[test]
    fn xl_button_renderer_fits_long_authored_labels() {
        let visual = ButtonVisual {
            id: "long-label".into(),
            label: "MODULATION".into(),
            icon: Some("bars".into()),
            color: [12, 34, 56],
            active: false,
        };
        let image = button_image(&visual, (96, 96));
        assert_eq!(image.width(), 96);
        assert_eq!(image.height(), 96);
    }
}
