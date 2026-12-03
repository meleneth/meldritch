use std::collections::BTreeMap;

use crate::{
    compiler::ControlHandle,
    model::{Screen, Widget},
    panel::{ControlRow, Gesture},
    performance_ui::{SurfaceView, TrackView, palette_index},
};

pub(crate) enum WidgetView {
    Label(String),
    Control {
        label: String,
        row: ControlRow,
    },
    Link {
        label: String,
        target: usize,
    },
    Button {
        label: String,
        row: ControlRow,
        value: f64,
    },
    ValueSequencer {
        values: [ControlRow; 8],
        enabled: [ControlRow; 8],
        length: ControlRow,
        looped: ControlRow,
    },
    DrumGrid { lanes: Vec<(String, Vec<ControlRow>)> },
    Choice { label: String, row: ControlRow, choices: Vec<(String, f64)> },
    PerformanceControls,
    ControlFocus,
    PerformanceStatus,
    ArrangementStatus,
    PatternGrid,
    TransportStatus,
    PerformanceSurface(SurfaceView),
    EventActivity {
        label: String,
        state: std::sync::Arc<crate::event_bridge::EventUiState>,
    },
}

impl WidgetView {
    fn selectable(&self) -> bool {
        matches!(
            self,
            Self::Control { .. }
                | Self::Link { .. }
                | Self::Button { .. }
                | Self::ValueSequencer { .. }
                | Self::DrumGrid { .. }
                | Self::Choice { .. }
        )
    }
}

pub(crate) struct ScreenView {
    pub id: String,
    pub title: String,
    pub widgets: Vec<WidgetView>,
    pub instructions: Vec<String>,
    pub selected: Option<usize>,
    pub value_step: usize,
    pub drum_lane: usize,
    pub drum_step: usize,
}

pub(crate) struct ScreenPanel {
    screens: Vec<ScreenView>,
    ids: BTreeMap<String, usize>,
    active: usize,
}

impl ScreenPanel {
    pub fn new(screens: &[Screen], controls: Vec<(ControlHandle, f64)>) -> Result<Self, String> {
        let controls: BTreeMap<_, _> = controls
            .into_iter()
            .map(|(handle, authored)| (handle.id().to_owned(), (handle, authored)))
            .collect();
        let ids: BTreeMap<_, _> = screens
            .iter()
            .enumerate()
            .map(|(i, screen)| (screen.id.as_str(), i))
            .collect();
        let mut views = Vec::with_capacity(screens.len());
        for screen in screens {
            let mut widgets = Vec::with_capacity(screen.widgets.len());
            for widget in &screen.widgets {
                widgets.push(match widget {
                    Widget::Label(text) => WidgetView::Label(text.clone()),
                    Widget::Control { label, control_id } => {
                        let (handle, authored) = controls
                            .get(control_id)
                            .ok_or_else(|| format!("unknown control '{control_id}'"))?;
                        WidgetView::Control {
                            label: label.clone(),
                            row: ControlRow::new(handle.clone(), *authored),
                        }
                    }
                    Widget::Link { label, screen_id } => WidgetView::Link {
                        label: label.clone(),
                        target: *ids
                            .get(screen_id.as_str())
                            .ok_or_else(|| format!("unknown screen '{screen_id}'"))?,
                    },
                    Widget::Button {
                        label,
                        control_id,
                        value,
                    } => {
                        let (handle, authored) = controls
                            .get(control_id)
                            .ok_or_else(|| format!("unknown control '{control_id}'"))?;
                        WidgetView::Button {
                            label: label.clone(),
                            row: ControlRow::new(handle.clone(), *authored),
                            value: *value,
                        }
                    }
                    Widget::ValueSequencer {
                        values,
                        enabled,
                        length,
                        looped,
                    } => {
                        let controls_for = |ids: &[String; 8]| -> Result<[ControlRow; 8], String> {
                            ids.iter()
                                .map(|id| {
                                    let (handle, authored) = controls
                                        .get(id)
                                        .ok_or_else(|| format!("unknown control '{id}'"))?;
                                    Ok(ControlRow::new(handle.clone(), *authored))
                                })
                                .collect::<Result<Vec<_>, String>>()?
                                .try_into()
                                .map_err(|_| "ValueSequencer requires eight controls".to_owned())
                        };
                        let row_for = |id: &str| -> Result<ControlRow, String> {
                            let (handle, authored) = controls
                                .get(id)
                                .ok_or_else(|| format!("unknown control '{id}'"))?;
                            Ok(ControlRow::new(handle.clone(), *authored))
                        };
                        WidgetView::ValueSequencer {
                            values: controls_for(values)?,
                            enabled: controls_for(enabled)?,
                            length: row_for(length)?,
                            looped: row_for(looped)?,
                        }
                    }
                    Widget::DrumGrid { lanes } => {
                        let lanes = lanes.iter().map(|(label, ids)| {
                            let rows = ids.iter().map(|id| {
                                let (handle, authored) = controls.get(id).ok_or_else(|| format!("unknown drum control '{id}'"))?;
                                Ok(ControlRow::new(handle.clone(), *authored))
                            }).collect::<Result<Vec<_>, String>>()?;
                            Ok((label.clone(), rows))
                        }).collect::<Result<Vec<_>, String>>()?;
                        WidgetView::DrumGrid { lanes }
                    }
                    Widget::Choice { label, control_id, choices } => {
                        let (handle, authored) = controls.get(control_id).ok_or_else(|| format!("unknown choice control '{control_id}'"))?;
                        WidgetView::Choice { label: label.clone(), row: ControlRow::new(handle.clone(), *authored), choices: choices.clone() }
                    }
                    Widget::PerformanceControls => WidgetView::PerformanceControls,
                    Widget::ControlFocus => WidgetView::ControlFocus,
                    Widget::PerformanceStatus => WidgetView::PerformanceStatus,
                    Widget::ArrangementStatus => WidgetView::ArrangementStatus,
                    Widget::PatternGrid => WidgetView::PatternGrid,
                    Widget::TransportStatus => WidgetView::TransportStatus,
                    Widget::PerformanceSurface(surface) => {
                        let mut tracks = Vec::with_capacity(surface.tracks.len());
                        for track in &surface.tracks {
                            let row = |id: &str| -> Result<ControlRow, String> {
                                let (handle, authored) = controls
                                    .get(id)
                                    .ok_or_else(|| format!("unknown control '{id}'"))?;
                                Ok(ControlRow::new(handle.clone(), *authored))
                            };
                            tracks.push(TrackView {
                                label: track.label.clone(),
                                volume: row(&track.volume_control)?,
                                controls: track
                                    .control_ids
                                    .iter()
                                    .map(|id| row(id))
                                    .collect::<Result<Vec<_>, _>>()?,
                                color: palette_index(&track.color).ok_or_else(|| {
                                    format!("unknown Lospec 500 color '{}'", track.color)
                                })?,
                                melodic: track.melodic,
                            });
                        }
                        WidgetView::PerformanceSurface(SurfaceView {
                            title: surface.title.clone(),
                            tracks,
                            activity: std::cell::RefCell::new(Default::default()),
                            events: surface
                                .event_state
                                .clone()
                                .unwrap_or_else(|| std::sync::Arc::new(Default::default())),
                        })
                    }
                    Widget::EventActivity { label, state } => WidgetView::EventActivity {
                        label: label.clone(),
                        state: std::sync::Arc::clone(state),
                    },
                });
            }
            let selected = widgets.iter().position(WidgetView::selectable);
            views.push(ScreenView {
                instructions: screen.instructions.clone(),
                id: screen.id.clone(),
                title: screen.title.clone(),
                widgets,
                selected,
                value_step: 0,
                drum_lane: 0,
                drum_step: 0,
            });
        }
        if views.is_empty() {
            return Err("screen panel requires at least one screen".into());
        }
        Ok(Self {
            screens: views,
            ids: ids
                .into_iter()
                .map(|(id, index)| (id.to_owned(), index))
                .collect(),
            active: 0,
        })
    }

    pub fn current(&self) -> &ScreenView {
        &self.screens[self.active]
    }

    pub fn current_id(&self) -> &str {
        &self.current().id
    }

    pub fn position(&self) -> (usize, usize) {
        (self.active + 1, self.screens.len())
    }

    pub fn activate_screen(&mut self, id: &str) -> Result<(), String> {
        self.active = *self
            .ids
            .get(id)
            .ok_or_else(|| format!("unknown screen '{id}'"))?;
        Ok(())
    }

    pub fn has_pattern_grid(&self) -> bool {
        self.current().widgets.iter().any(|widget| {
            matches!(
                widget,
                WidgetView::PatternGrid | WidgetView::PerformanceSurface(_)
            )
        })
    }

    pub fn has_performance_controls(&self) -> bool {
        self.current().widgets.iter().any(|widget| {
            matches!(
                widget,
                WidgetView::PerformanceControls | WidgetView::ControlFocus
            )
        })
    }

    pub fn switch(&mut self, direction: i32) {
        let len = self.screens.len();
        self.active = if direction < 0 {
            (self.active + len - 1) % len
        } else {
            (self.active + 1) % len
        };
    }

    pub fn has_value_sequencer(&self) -> bool {
        self.current()
            .widgets
            .iter()
            .any(|widget| matches!(widget, WidgetView::ValueSequencer { .. }))
    }

    /// Keys manipulate the same prepared controls used by physical faders
    /// and APC pads. There is no separate TUI-owned sequence state.
    pub fn value_sequence_key(&mut self, key: crossterm::event::KeyCode) -> Result<bool, String> {
        use crossterm::event::KeyCode;
        if !self.has_value_sequencer() {
            return Ok(false);
        }
        let screen = &mut self.screens[self.active];
        let next = match key {
            KeyCode::Left => Some((screen.value_step + 7) % 8),
            KeyCode::Right => Some((screen.value_step + 1) % 8),
            _ => None,
        };
        if let Some(next) = next {
            screen.value_step = next;
            return Ok(true);
        }
        for widget in &mut screen.widgets {
            if let WidgetView::ValueSequencer {
                values,
                enabled,
                length,
                looped,
            } = widget
            {
                match key {
                    KeyCode::Char(c @ '1'..='8') => {
                        let step = c as usize - '1' as usize;
                        let current = enabled[step].value();
                        enabled[step].publish(if current >= 0.5 { 0.0 } else { 1.0 })?;
                        screen.value_step = step;
                    }
                    KeyCode::Up => values[screen.value_step].adjust(Gesture::Increase)?,
                    KeyCode::Down => values[screen.value_step].adjust(Gesture::Decrease)?,
                    KeyCode::Home => values[screen.value_step].adjust(Gesture::Minimum)?,
                    KeyCode::End => values[screen.value_step].adjust(Gesture::Maximum)?,
                    KeyCode::Char('[') => {
                        length.publish((length.value().round() - 1.0).clamp(1.0, 8.0))?
                    }
                    KeyCode::Char(']') => {
                        length.publish((length.value().round() + 1.0).clamp(1.0, 8.0))?
                    }
                    KeyCode::Char('l') => {
                        looped.publish(if looped.value() >= 0.5 { 0.0 } else { 1.0 })?
                    }
                    _ => return Ok(false),
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn drum_grid_key(&mut self, key: crossterm::event::KeyCode) -> Result<bool, String> {
        use crossterm::event::KeyCode;
        let screen = &mut self.screens[self.active];
        let Some(WidgetView::DrumGrid { lanes }) = screen.widgets.iter_mut().find(|widget| matches!(widget, WidgetView::DrumGrid { .. })) else {
            return Ok(false);
        };
        let steps = lanes[0].1.len();
        match key {
            KeyCode::Left => screen.drum_step = (screen.drum_step + steps - 1) % steps,
            KeyCode::Right => screen.drum_step = (screen.drum_step + 1) % steps,
            KeyCode::Up => screen.drum_lane = (screen.drum_lane + lanes.len() - 1) % lanes.len(),
            KeyCode::Down => screen.drum_lane = (screen.drum_lane + 1) % lanes.len(),
            KeyCode::Char(' ') | KeyCode::Enter => {
                let row = &lanes[screen.drum_lane].1[screen.drum_step];
                row.publish(if row.value() > 0.0 { 0.0 } else { 0.85 })?;
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                let row = &lanes[screen.drum_lane].1[screen.drum_step];
                row.publish((row.value() + 0.1).min(1.0))?;
            }
            KeyCode::Char('-') => {
                let row = &lanes[screen.drum_lane].1[screen.drum_step];
                row.publish((row.value() - 0.1).max(0.0))?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub fn activate(&mut self) -> Result<(), String> {
        let Some(selected) = self.current().selected else {
            return Ok(());
        };
        match &self.current().widgets[selected] {
            WidgetView::Link { target, .. } => self.active = *target,
            WidgetView::Button { row, value, .. } => row.publish(*value)?,
            _ => {}
        }
        Ok(())
    }

    pub fn apply(&mut self, gesture: Gesture) -> Result<(), String> {
        let screen = &mut self.screens[self.active];
        let Some(selected) = screen.selected else {
            return Ok(());
        };
        match gesture {
            Gesture::Previous => {
                screen.selected = screen.widgets[..selected]
                    .iter()
                    .rposition(WidgetView::selectable)
                    .or(Some(selected));
            }
            Gesture::Next => {
                screen.selected = screen.widgets[selected + 1..]
                    .iter()
                    .position(WidgetView::selectable)
                    .map(|offset| selected + 1 + offset)
                    .or(Some(selected));
            }
            _ => {
                if let WidgetView::Control { row, .. } = &mut screen.widgets[selected] {
                    row.adjust(gesture)?;
                } else if let WidgetView::Choice { row, choices, .. } = &screen.widgets[selected] {
                    let current = choices.iter().enumerate().min_by(|(_, a), (_, b)| (a.1 - row.value()).abs().total_cmp(&(b.1 - row.value()).abs())).map_or(0, |(i, _)| i);
                    let next = match gesture {
                        Gesture::Decrease => current.saturating_sub(1),
                        Gesture::Increase => (current + 1).min(choices.len() - 1),
                        Gesture::Minimum => 0,
                        Gesture::Maximum => choices.len() - 1,
                        _ => current,
                    };
                    row.publish(choices[next].1)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ScreenPanel, WidgetView};
    use crate::{compiler::compile, lua, navigation::NavigationRuntime, panel::Gesture};

    const NAVIGATED_INSTRUMENT: &str = r#"
        local instrument = meldritch.instrument("Navigation test")
        local tone = instrument:oscillator { waveform = "sine", frequency = 110 }
        instrument:connect(tone.out, instrument.output.left)
        instrument:connect(tone.out, instrument.output.right)
        local sequence = instrument:sequencer {
          bpm = 120, steps = 16, steps_per_beat = 4,
        }
        sequence:track("Pulse")
        sequence:steps("Pulse", { 1,0,0,0, 1,0,0,0, 1,0,0,0, 1,0,0,0 })
        instrument:control("Tempo", sequence.bpm, { min = 60, max = 220 })
        instrument:performance { sequencer = sequence, layout = "step_grid" }
        local alpha = instrument:screen("alpha", "Alpha")
        alpha:performance_controls()
        alpha:performance_status()
        local beta = instrument:screen("beta", "Beta")
        beta:pattern_grid()
        beta:transport_status()
        local navigation = instrument:navigation {
          initial = "alpha",
          events = {
            { name = "show_alpha", from = "*", to = "alpha" },
            { name = "show_beta", from = "*", to = "beta" },
          },
        }
        navigation:bind("F1", "show_alpha")
        navigation:bind("F2", "show_beta")
        return instrument
    "#;

    #[test]
    fn lua_screens_switch_and_adjust_only_visible_control() {
        let graph = lua::read(include_str!("../tests/fixtures/lua/engine/66-screens.lua")).unwrap();
        let mut machine = compile(&graph).unwrap();
        let controls = machine
            .control_ids()
            .map(|id| {
                let handle = machine.control_handle(id).unwrap();
                let authored = machine.effective_value(handle.target()).unwrap();
                (handle, authored)
            })
            .collect();
        let mut panel = ScreenPanel::new(machine.screens(), controls).unwrap();
        assert_eq!(panel.current().title, "Home");
        assert_eq!(panel.current().selected, Some(1));
        panel.apply(Gesture::Increase).unwrap();
        panel.apply(Gesture::Next).unwrap();
        panel.activate().unwrap();
        assert_eq!(panel.current().title, "Source");
        assert_eq!(panel.current().selected, Some(0));
        panel.apply(Gesture::Maximum).unwrap();
        let mut samples = [0.0; 1];
        machine.process(&mut samples);
        assert!((samples[0] - 0.57375).abs() < 1e-12);
        assert_eq!(
            machine.effective_value(&crate::model::ParameterId::new("left", "value")),
            Some(1.0)
        );
        panel.switch(-1);
        assert_eq!(panel.current().title, "Home");
        assert_eq!(panel.current().selected, Some(2));
        assert!(matches!(
            panel.current().widgets[2],
            WidgetView::Link { .. }
        ));
    }

    #[test]
    fn lua_buttons_mute_and_restore_output() {
        let graph = lua::read(include_str!(
            "../tests/fixtures/lua/engine/67-screen-buttons.lua"
        ))
        .unwrap();
        let mut machine = compile(&graph).unwrap();
        let controls = machine
            .control_ids()
            .map(|id| {
                let handle = machine.control_handle(id).unwrap();
                let authored = machine.effective_value(handle.target()).unwrap();
                (handle, authored)
            })
            .collect();
        let mut panel = ScreenPanel::new(machine.screens(), controls).unwrap();
        panel.apply(Gesture::Next).unwrap();
        assert_eq!(panel.current().selected, Some(2));
        panel.activate().unwrap();
        let mut samples = [f64::NAN; 1];
        machine.process(&mut samples);
        assert_eq!(samples, [0.0]);
        panel.apply(Gesture::Next).unwrap();
        assert_eq!(panel.current().selected, Some(3));
        panel.activate().unwrap();
        machine.process(&mut samples);
        assert_eq!(samples, [0.1875]);
    }

    #[test]
    fn lua_navigation_switches_screens_without_changing_music() {
        let graph = lua::read(NAVIGATED_INSTRUMENT).unwrap();
        let navigation = NavigationRuntime::new(graph.navigation.as_ref().unwrap()).unwrap();
        let sequence = graph.performance.as_ref().unwrap().sequencer.clone();
        let authored_pattern = sequence.pattern().velocities[0];
        let mut machine = compile(&graph).unwrap();
        machine.process(&mut [0.0]);
        let controls = machine
            .control_ids()
            .map(|id| {
                let handle = machine.control_handle(id).unwrap();
                let authored = machine.effective_value(handle.target()).unwrap();
                (handle, authored)
            })
            .collect();
        let mut panel = ScreenPanel::new(machine.screens(), controls).unwrap();
        panel.activate_screen(navigation.initial_screen()).unwrap();
        assert_eq!(panel.current().title, "Alpha");

        sequence.stop();
        machine.process(&mut [0.0]);
        assert!(!sequence.playing());
        let target = navigation.dispatch("F2").unwrap().unwrap();
        panel.activate_screen(&target).unwrap();
        assert_eq!(panel.current().title, "Beta");
        assert_eq!(sequence.pattern().velocities[0], authored_pattern);
        assert!(!sequence.playing());

        assert_eq!(navigation.dispatch("unrelated").unwrap(), None);
        let target = navigation.dispatch("F1").unwrap().unwrap();
        panel.activate_screen(&target).unwrap();
        assert_eq!(panel.current().title, "Alpha");
        let target = navigation.dispatch("F1").unwrap().unwrap();
        panel.activate_screen(&target).unwrap();
        assert_eq!(panel.current().title, "Alpha");
        assert!(
            panel
                .activate_screen("missing")
                .unwrap_err()
                .contains("unknown screen")
        );
        assert_eq!(sequence.pattern().velocities[0], authored_pattern);
        assert!(!sequence.playing());
    }
}

#[cfg(test)]
mod value_board_widget_tests {
    use super::{ScreenPanel, WidgetView};
    use crate::{compiler::compile, lua};
    use crossterm::event::KeyCode;

    const PATCH: &str = include_str!("../tests/fixtures/lua/engine/84-value-sequencer-apc.lua");

    #[test]
    fn bespoke_tui_edits_the_same_prepared_controls_as_apc() {
        let graph = lua::read(PATCH).unwrap();
        let machine = compile(&graph).unwrap();
        let controls = machine
            .control_ids()
            .map(|id| {
                let handle = machine.control_handle(id).unwrap();
                let value = machine.effective_value(handle.target()).unwrap();
                (handle, value)
            })
            .collect();
        let mut panel = ScreenPanel::new(machine.screens(), controls).unwrap();
        assert!(panel.has_value_sequencer());
        let WidgetView::ValueSequencer {
            values, enabled, ..
        } = &panel.current().widgets[1]
        else {
            panic!("expected bespoke sequencer widget");
        };
        assert_eq!(enabled[0].value(), 1.0);
        assert_eq!(values[0].value(), 60.0 / 128.0);
        panel.value_sequence_key(KeyCode::Char('1')).unwrap();
        panel.value_sequence_key(KeyCode::Up).unwrap();
        {
            let WidgetView::ValueSequencer {
                values, enabled, ..
            } = &panel.current().widgets[1]
            else {
                panic!("expected bespoke sequencer widget");
            };
            assert_eq!(enabled[0].value(), 0.0);
            assert!(values[0].value() > 60.0 / 128.0);
        }
        panel.value_sequence_key(KeyCode::Char('[')).unwrap();
        panel.value_sequence_key(KeyCode::Char('l')).unwrap();
        {
            let WidgetView::ValueSequencer { length, looped, .. } = &panel.current().widgets[1]
            else {
                panic!("expected bespoke sequencer widget");
            };
            assert_eq!(length.value(), 7.0);
            assert_eq!(looped.value(), 0.0);
        }
        panel.value_sequence_key(KeyCode::Char('1')).unwrap();
        let WidgetView::ValueSequencer { enabled, .. } = &panel.current().widgets[1] else {
            panic!("expected bespoke sequencer widget");
        };
        assert_eq!(enabled[0].value(), 1.0);
    }
}
