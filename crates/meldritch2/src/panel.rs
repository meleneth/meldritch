use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use crate::compiler::ControlHandle;
use crate::model::ControlScale;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Gesture {
    Previous,
    Next,
    Decrease,
    Increase,
    Minimum,
    Maximum,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PickupDirection {
    Below,
    Captured,
    Above,
    Unknown,
}

#[derive(Debug, Default)]
pub(crate) struct PickupState {
    previous: Option<f64>,
    captured: bool,
    direction: Option<std::cmp::Ordering>,
}

pub(crate) struct ControlGroup {
    pub label: String,
    pub indices: Vec<usize>,
}

pub(crate) fn control_meter(row: &ControlRow, width: usize, physical: Option<f64>) -> String {
    let filled = (row.normalized() * width as f64).round() as usize;
    let marker = physical.map(|position| (position * (width - 1) as f64).round() as usize);
    (0..width)
        .map(|index| {
            if marker == Some(index) {
                '│'
            } else if index < filled {
                '━'
            } else {
                '─'
            }
        })
        .collect()
}

#[derive(Clone)]
pub struct ControlRow {
    handle: ControlHandle,
}

impl ControlRow {
    pub(crate) fn new(handle: ControlHandle, _authored_value: f64) -> Self {
        Self { handle }
    }
    pub fn id(&self) -> &str {
        self.handle.id()
    }
    pub fn label(&self) -> &str {
        self.handle.label()
    }
    pub fn target(&self) -> &crate::model::ParameterId {
        self.handle.target()
    }
    pub fn range(&self) -> (f64, f64) {
        self.handle.range()
    }
    pub fn value(&self) -> f64 {
        self.handle.effective_value()
    }
    /// Normalized presentation coordinate, including logarithmic controls.
    pub fn normalized(&self) -> f64 {
        let (min, max) = self.range();
        if max <= min { return 0.0; }
        let value = self.value().clamp(min, max);
        if self.handle.scale() == ControlScale::Logarithmic {
            (value / min).ln() / (max / min).ln()
        } else {
            (value - min) / (max - min)
        }
    }

    pub fn hardware_pickup(&self) -> i8 {
        self.handle.hardware_pickup()
    }
    pub(crate) fn publish(&self, value: f64) -> Result<(), String> {
        self.handle.publish(value)
    }
    pub(crate) fn adjust(&mut self, gesture: Gesture) -> Result<(), String> {
        let (min, max) = self.handle.range();
        let value = match gesture {
            Gesture::Decrease if self.handle.scale() == ControlScale::Logarithmic => {
                (self.value() / (max / min).powf(0.01)).clamp(min, max)
            }
            Gesture::Increase if self.handle.scale() == ControlScale::Logarithmic => {
                (self.value() * (max / min).powf(0.01)).clamp(min, max)
            }
            Gesture::Decrease => (self.value() - (max - min) / 100.0).clamp(min, max),
            Gesture::Increase => (self.value() + (max - min) / 100.0).clamp(min, max),
            Gesture::Minimum => min,
            Gesture::Maximum => max,
            _ => return Ok(()),
        };
        self.handle.publish(value)
    }
}

/// Presentation state only; the control handles own publication to DSP.
#[derive(Clone)]
pub struct Panel {
    rows: Vec<ControlRow>,
    selected: Arc<AtomicUsize>,
    pickup: Arc<Mutex<PickupState>>,
}

impl Panel {
    pub fn new(controls: Vec<(ControlHandle, f64)>) -> Self {
        Self::with_selection(controls, Arc::new(AtomicUsize::new(0)))
    }

    pub(crate) fn with_selection(
        controls: Vec<(ControlHandle, f64)>,
        selected: Arc<AtomicUsize>,
    ) -> Self {
        Self::with_selection_and_pickup(
            controls,
            selected,
            Arc::new(Mutex::new(PickupState::default())),
        )
    }

    pub(crate) fn with_selection_and_pickup(
        controls: Vec<(ControlHandle, f64)>,
        selected: Arc<AtomicUsize>,
        pickup: Arc<Mutex<PickupState>>,
    ) -> Self {
        Self {
            rows: controls
                .into_iter()
                .map(|(handle, authored_value)| ControlRow::new(handle, authored_value))
                .collect(),
            selected,
            pickup,
        }
    }

    pub(crate) fn groups(
        &self,
        screens: &[crate::model::Screen],
        performance: Option<&crate::model::Performance>,
        page_size: usize,
    ) -> Vec<ControlGroup> {
        let mut modules = Vec::<ControlGroup>::new();
        let mut assigned = std::collections::BTreeSet::new();
        for widget in screens.iter().flat_map(|screen| &screen.widgets) {
            let crate::model::Widget::PerformanceSurface(surface) = widget else {
                continue;
            };
            for track in &surface.tracks {
                let indices = std::iter::once(&track.volume_control)
                    .chain(&track.control_ids)
                    .filter_map(|id| self.rows.iter().position(|row| row.id() == id))
                    .filter(|index| assigned.insert(*index))
                    .collect::<Vec<_>>();
                if !indices.is_empty() {
                    modules.push(ControlGroup {
                        label: track.label.clone(),
                        indices,
                    });
                }
            }
        }
        let track_names = performance
            .map(|p| p.sequencer.track_names())
            .unwrap_or_default();
        for (index, row) in self.rows.iter().enumerate() {
            if assigned.contains(&index) {
                continue;
            }
            let label = row.label().to_lowercase();
            let track = track_names
                .iter()
                .filter(|name| {
                    label
                        .strip_prefix(&name.to_lowercase())
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(' '))
                })
                .max_by_key(|name| name.len());
            let module = &row.target().module;
            let owner = module
                .split_once('/')
                .map_or(module.as_str(), |(owner, _)| owner);
            let module = track.map_or(owner, String::as_str);
            if let Some(group) = modules.iter_mut().find(|group| group.label.eq_ignore_ascii_case(module)) {
                group.indices.push(index);
            } else {
                modules.push(ControlGroup {
                    label: module.to_owned(),
                    indices: vec![index],
                });
            }
        }
        modules
            .into_iter()
            .flat_map(|module| {
                let count = module.indices.len().div_ceil(page_size);
                module
                    .indices
                    .chunks(page_size)
                    .enumerate()
                    .map(|(part, indices)| ControlGroup {
                        label: if count > 1 {
                            format!("{} {}", module.label.replace(['_', '-'], " "), part + 1)
                        } else {
                            module.label.replace(['_', '-'], " ")
                        },
                        indices: indices.to_vec(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub fn rows(&self) -> &[ControlRow] {
        &self.rows
    }
    pub fn selected(&self) -> Option<usize> {
        (!self.rows.is_empty()).then_some(
            self.selected
                .load(Ordering::Acquire)
                .min(self.rows.len().saturating_sub(1)),
        )
    }

    pub fn select_id(&self, id: &str) -> Result<(), String> {
        let index = self
            .rows
            .iter()
            .position(|row| row.id() == id)
            .ok_or_else(|| format!("unknown focus control '{id}'"))?;
        self.selected.store(index, Ordering::Release);
        self.reset_pickup();
        Ok(())
    }

    pub fn pickup_direction(&self) -> PickupDirection {
        let Ok(state) = self.pickup.lock() else {
            return PickupDirection::Unknown;
        };
        if state.captured {
            PickupDirection::Captured
        } else {
            match state.direction {
                Some(std::cmp::Ordering::Less) => PickupDirection::Below,
                Some(std::cmp::Ordering::Greater) => PickupDirection::Above,
                Some(std::cmp::Ordering::Equal) => PickupDirection::Captured,
                None => PickupDirection::Unknown,
            }
        }
    }

    fn reset_pickup(&self) {
        if let Ok(mut state) = self.pickup.lock() {
            *state = PickupState::default();
        }
    }

    pub fn publish_selected_normalized(&self, normalized: f64) -> Result<(), String> {
        let Some(index) = self.selected() else {
            return Ok(());
        };
        let row = &self.rows[index];
        let (min, max) = row.range();
        let normalized = normalized.clamp(0.0, 1.0);
        let current = if row.handle.scale() == ControlScale::Logarithmic {
            (row.value() / min).ln() / (max / min).ln()
        } else {
            (row.value() - min) / (max - min)
        }
        .clamp(0.0, 1.0);
        let mut pickup = self
            .pickup
            .lock()
            .map_err(|_| "control pickup state poisoned")?;
        let crossed = pickup
            .previous
            .is_some_and(|previous| (previous - current) * (normalized - current) <= 0.0);
        if !pickup.captured && !crossed && (normalized - current).abs() > 0.025 {
            pickup.previous = Some(normalized);
            pickup.direction = normalized.partial_cmp(&current);
            return Ok(());
        }
        pickup.captured = true;
        pickup.previous = Some(normalized);
        pickup.direction = Some(std::cmp::Ordering::Equal);
        drop(pickup);
        let value = if row.handle.scale() == ControlScale::Logarithmic {
            min * (max / min).powf(normalized)
        } else {
            min + (max - min) * normalized
        };
        row.publish(value)
    }

    pub fn apply(&mut self, gesture: Gesture) -> Result<(), String> {
        if self.rows.is_empty() {
            return Ok(());
        }
        match gesture {
            Gesture::Previous => {
                let selected = self.selected().unwrap_or(0).saturating_sub(1);
                self.selected.store(selected, Ordering::Release);
                self.reset_pickup();
            }
            Gesture::Next => {
                let selected = (self.selected().unwrap_or(0) + 1).min(self.rows.len() - 1);
                self.selected.store(selected, Ordering::Release);
                self.reset_pickup();
            }
            Gesture::Decrease | Gesture::Increase | Gesture::Minimum | Gesture::Maximum => {
                let selected = self.selected().unwrap_or(0);
                self.rows[selected].adjust(gesture)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Gesture, Panel, PickupDirection};
    use crate::{compiler::compile, lua};

    #[test]
    fn gestures_follow_instrument_control_bindings() {
        let graph =
            lua::read(include_str!("../tests/fixtures/lua/engine/09-controls.lua")).unwrap();
        let mut machine = compile(&graph).unwrap();
        let controls = machine
            .control_ids()
            .map(|id| {
                let handle = machine.control_handle(id).unwrap();
                let value = machine.effective_value(handle.target()).unwrap();
                (handle, value)
            })
            .collect();
        let mut panel = Panel::new(controls);
        assert_eq!(panel.rows().len(), 2);
        assert_eq!(panel.rows()[0].id(), "left-value");
        assert_eq!(panel.selected(), Some(0));
        panel.apply(Gesture::Next).unwrap();
        assert_eq!(panel.selected(), Some(1));
        panel.apply(Gesture::Increase).unwrap();
        assert!((panel.rows()[1].value() - 0.51).abs() < 1e-12);
        let mut samples = [0.0; 4];
        machine.process(&mut samples);
        assert!(
            samples
                .iter()
                .all(|sample| (*sample - 0.19125).abs() < 1e-12)
        );
        panel.apply(Gesture::Minimum).unwrap();
        machine.process(&mut samples);
        assert_eq!(samples, [0.0; 4]);
        panel.apply(Gesture::Maximum).unwrap();
        machine.process(&mut samples);
        assert_eq!(samples, [0.375; 4]);
        panel.apply(Gesture::Previous).unwrap();
        assert_eq!(panel.selected(), Some(0));
    }

    #[test]
    fn external_publication_updates_display_and_next_gesture() {
        let graph = lua::read(include_str!(
            "../tests/fixtures/lua/engine/10-midi-control.lua"
        ))
        .unwrap();
        let machine = compile(&graph).unwrap();
        let handle = machine.control_handle("level").unwrap();
        let authored = machine.effective_value(handle.target()).unwrap();
        let mut panel = Panel::new(vec![(handle.clone(), authored)]);
        handle.publish(0.75).unwrap();
        assert_eq!(panel.rows()[0].value(), 0.75);
        panel.apply(Gesture::Increase).unwrap();
        assert!((panel.rows()[0].value() - 0.76).abs() < 1e-12);
        handle.clear().unwrap();
        assert_eq!(panel.rows()[0].value(), authored);
    }

    #[test]
    fn physical_control_must_pick_up_current_value_before_publishing() {
        let graph = lua::read(include_str!(
            "../tests/fixtures/lua/engine/10-midi-control.lua"
        ))
        .unwrap();
        let machine = compile(&graph).unwrap();
        let handle = machine.control_handle("level").unwrap();
        let authored = machine.effective_value(handle.target()).unwrap();
        let panel = Panel::new(vec![(handle.clone(), authored)]);
        panel.publish_selected_normalized(1.0).unwrap();
        assert_eq!(handle.override_value(), None);
        assert_eq!(panel.pickup_direction(), PickupDirection::Above);
        panel.publish_selected_normalized(authored).unwrap();
        assert_eq!(panel.pickup_direction(), PickupDirection::Captured);
        panel.publish_selected_normalized(0.8).unwrap();
        assert_eq!(handle.override_value(), Some(0.8));
    }
}
