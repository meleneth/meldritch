# Meldritch

For the six-instrument preset and performance environment, see [Instrument Playground](docs/instrument-playground.md).

Meldritch is a programmable environment for creating musical machines. It is
not a fixed synthesizer with a scripting layer. The instrument itself—its
behaviors, signals, modules, relationships, controls, and performance
surface—is the authored work.

Eurorack is an inspiration because it makes constructing an instrument part of
making music. It is not the ceiling. Software can create, clone, replace, and
destroy modules; change complete networks coherently; capture topology as
state; automate structure; and project the same instrument onto very different
interfaces. Meldritch exists to make those acts composable and performable.

The question guiding the project is:

> What becomes musically possible when constructing the synthesizer is itself
> a programmable act of composition?

## The division of responsibility

- **Lua is the composition and authoring language.** Authored instruments
  describe modules, connections, normalization, reusable compositions,
  exposed controls, performance surfaces, and eventually operations over
  structure.
- **Rust is the execution substrate.** It supplies DSP primitives, validation,
  lowering, scheduling, bounded real-time execution, state ownership, and
  device interoperability.
- **Interfaces are projections of instrument intent.** A TUI or hardware
  controller presents capabilities exposed by an instrument. It does not
  define what the instrument is or limit which instruments can exist.

This boundary is essential. Lua must become more than configuration for a
fixed Rust synthesizer, Rust must remain a coherent substrate rather than a
bag of unrelated plugins, and no particular UI or controller may become the
implicit instrument model.

## What works today

Meldritch 2 is the active implementation. It currently supports Lua-authored
graphs built from contract-defined Rust modules; named ports and parameters;
explicit connections and authored fallback normalizations; reusable nested
subpatches with exported ports and parameters; validation and compilation to a
bounded mono sample executor; stateful processing; control publication at
buffer boundaries; prepared graph replacement; instrument-declared controls
and terminal screens; and MIDI mappings, timed notes, and bounded polyphonic
voice assignment.

Sequencers also expose demand-driven asynchronous observations to retained Lua
programs. `source:on(kind, callback)` creates a persistent subscription, while
`screen:on(source, kind, callback)` scopes it to screen mount/unmount. Event
callbacks run on the UI owner thread, never in the audio callback; queues are
bounded and observational, so audio behavior never depends on Lua delivery.

The versioned `meldritch-lua` `musical` library composes stable projects, tracks,
patterns, arrangements, editing operations, and persistence over that prepared
runtime. Track loops may independently use 1–64 steps, viewed material is
separate from playing material, and queued changes commit at loop boundaries.
Deliberate saves are deterministic Lua edit layers addressed by track and
pattern IDs; procedural generators are rebuilt before their saved edits are
applied.

Those capabilities are foundations, not the product definition. Current
graphs are compiled as directed acyclic graphs, signals use explicit mono
ports (including paired stereo modules), normalizations are selected during
compilation, and structural performance operations remain intentionally
narrow. Feedback,
general signal domains, coherent structural automation, topology capture, and
adaptive controller projection remain intended capabilities rather than
implemented claims.

## Native Linux VST3 instruments

Meldritch 2 can host native Linux VST3 instruments inside the existing audio
graph. VST3 output routes through ordinary Meldritch effects and buses in both
real-time playback and offline rendering; sequencer pitch, gate, velocity, and
tempo retain their within-block timing. Discovery uses stable VST3 class IDs,
while Lua exposes metadata, normalized parameters, and opaque state.

See [docs/vst3.md](docs/vst3.md) for setup, the source-built test instrument,
the executable demo, architecture, and current limitations.

## Browser performance server

Lua compositions can embed a bounded asynchronous HTTP and WebSocket server.
Axum and Tokio own transport work while the existing UI-owner Lua state
serially handles application behavior and publishes through ordinary
Meldritch controls. A responsive built-in browser renders composition-defined
continuous, toggle, trigger, and choice controls; authoritative full snapshots
keep multiple browsers on one monotonically revisioned state.

See [docs/server.md](docs/server.md) for the Lua API, thread model, roles,
security limits, protocol behavior, and the executable **DROP** demonstration.

Executable applications and author libraries live in the independent
`meldritch-lua` repository. The Vue/Phaser client lives in `meldritch-ui`, and
both consume the immutable revision recorded in `contracts.lock`.

## Try the current system

With `meldritch-lua` and `meldritch-ui` checked out alongside the engine, run
an application shortcut such as `bin/groovebox` or
`bin/self-reproducing-playground`. Set `MELDRITCH_LUA_ROOT` or
`MELDRITCH_UI_ROOT` if either checkout is elsewhere.

The terminal header keeps the browser URL visible throughout the performance.
Shortcuts default to `http://127.0.0.1:8080/`. Applications can configure their
own address. Shortcuts for applications without an authored server provide
grouped browser controls and sequencer widgets on loopback.

Press **F11** for grouped parameters and **F12** for the current screen’s
instructions. Use **Ctrl–Left/Right** to select a parameter group and
**PgUp/PgDn** to scroll. Lua screens can add their own instructions with
`screen:instruction("…")`.

The Stream Deck XL uses the application’s layout when one exists. The shared
layout uses **PREV/NEXT** for groups and **−/+** to adjust the selected control.
For the APC mini mk2, **Ctrl–Up/Down** changes fader banks. The first bank is the
application’s default, and the master fader remains on its assigned control.
A small tick indicates a mapped fader’s last physical position after it moves.

After building the engine, run `python3 tools/check-applications.py` to load
and compile every application manifest in the Lua checkout before opening
audio or MIDI devices. The full run uses the installed plugins and presets.
Use `--portable` to skip applications that declare VST3 and select the native
Self-Reproducing Playground voices. Use `--engine` to select another build.

```sh
cargo run -p meldritch2 -- /path/to/meldritch-lua/examples/engine/01-basic.lua
cargo run -p meldritch2 -- perform /path/to/meldritch-lua/applications/groovebox
cargo test -p meldritch2
```

The complete authored instruments can be performed directly:

```sh
cargo run -p meldritch2 -- perform /path/to/meldritch-lua/applications/groovebox
cargo run -p meldritch2 -- perform /path/to/meldritch-lua/applications/generative
cargo run -p meldritch2 -- perform /path/to/meldritch-lua/applications/instrument-playground
```

The subtractive instrument uses MIDI channel 1 when a MIDI input is selected;
without one, the existing TUI note keys play it. The drone begins sounding as
soon as its audio stream starts and needs no MIDI input.

Live MIDI processors are independent crates over the shared timestamped MIDI
types in `meldritch-interface`. `meldritch-midi-utils` currently provides a
two-input key lock: one MIDI stream selects the root, while another is either
scale-filtered or converged to the nearest legal note. Converged pitches are
reference-counted to avoid duplicate NoteOn/NoteOff edges. Lua connections are
named MIDI ports in the generic module graph; no internal MIDI channels or
processor-specific host routes are involved. The key lock can feed the note
sink directly or compose before another processor such as the arpeggiator:

```lua
local notes = instrument:midi_input { channel = 1 }
local key = instrument:midi_input { channel = 2 }
local locked = instrument:key_lock {
  key = key.notes, notes = notes.notes,
  scale = "major", wrong_notes = "nearest", tie_break = "down",
}
local arp = instrument:arpeggiator {
  notes = locked.notes, tempo = sequence,
}
instrument:note_source(arp.notes)
```

For direct scale locking, use `instrument:note_source(locked.notes)` instead.

A nonzero-velocity key NoteOn selects its pitch class; key NoteOff is ignored.
Supported scales are `major`, `minor`, `dorian`, `mixolydian`, `pentatonic`,
and `chromatic`. Wrong notes may be `nearest` or `suppress`.
The editable and rendered crate/system diagrams are collected in
[`docs/meldritch2/architecture-diagrams.md`](docs/meldritch2/architecture-diagrams.md).

The TR-909 starts its authored pattern immediately. On first launch it fetches
only the eight required WAV files and stores pinned, hash-checked entries under
`$XDG_CACHE_HOME/meldritch/samples` (normally
`~/.cache/meldritch/samples`). Later launches are offline. Audio follows the
current system default; the instrument selects the connected APC mini mk2 by
name.

Its terminal interface starts on the Lua-authored Performance screen. Press
F2 for the live 909 pattern grid and F1 to return; playback and pattern state
continue unchanged while either screen is visible. Screen registration,
wildcard transitions, and key bindings live beside the instrument in
`/path/to/meldritch-lua/examples/authoring/instruments/tr909.lua`. A third screen is added with
`drums:screen(...)`, another navigation event targeting its ID, and a key bound
to that event; Rust does not need a new screen variant or navigation branch.

The APC mini mk2 Session-mode mapping is generic to the `step_grid` layout:

- pad rows are tracks and columns are the visible eight steps;
- Track Button 1 (note 100) and Track Button 2 (101) select Page A (steps 1–8)
  and Page B (9–16);
- the APC's Up/Down arrow buttons (Track Buttons 5–6, notes 104–105) select a
  track, while Left/Right (Track Buttons 7–8, notes 106–107) move the cursor
  across all 16 steps and switch pages at the boundary;
- Scene Launch 1 (note 112) toggles Play/Stop and Scene Launch 2 (113)
  restarts at step 1;
- Scene Launch 3 (note 114) clears the last-touched track only after a deliberate double
  press within 1.5 seconds.

Those identifiers and RGB messages follow the Akai APC mini mk2 communication
protocol. The TUI edits the same state with `1`–`8`, arrow keys, Tab, Space,
`+`/`-`, `r`, and Shift-C. Controller disconnects do not affect playback; the adapter
reconnects and restores the complete LED view.

The built-in `strudel` adapter uses the Strudel-compatible
`tidal-drum-machines.json` manifest pinned to dough-samples commit
`9eacfc86ec4393e68a463ff52b01c19cfaa77f38`, and assets pinned to
tidal-drum-machines commit `6577395a4d05031728ced2ec3e5637fa89d8be48`.
The eight keys are `RolandTR909_bd`, `sd`, `cp`, `hh`, `oh`, `lt`, `ht`, and
`rd`; no aliasing is necessary. The upstream sample repository does not
publish a license, so Meldritch does not redistribute or check in its audio;
users fetch it directly from the upstream repository at runtime.

Expected hardware can be selected by name in the Lua instrument, so normal
launches do not depend on device-list indices. Only declare hardware the
instrument actually expects; omitted roles keep their normal system default:

```lua
synth:devices {
  midi_input = "MicroLab mk3:MicroLab mk3",
  -- Extra inputs dispatch controls and Lua button hooks without owning the
  -- instrument's sample-timed note allocation.
  midi_controls = { "MPK mini" },
}
```

Names are case-insensitive unique substrings of the names printed by
`meldritch2 devices` and `meldritch2 midi-ports`. The `--device=INDEX` and
`--midi=INDEX` options remain available as one-run overrides. With no
`audio_output` declaration, playback follows the current system default.

MIDI buttons are connected to authored behavior in Lua, not assigned a fixed
meaning by the Rust device layer. `on_midi_button` accepts Note, CC, and Program
Change buttons and can distinguish press from release:

```lua
instrument:on_midi_button({
  name = "Stop", message = "note", channel = 10, number = 36,
}, function()
  sequence:stop()
end)

instrument:on_midi_button({
  name = "Start", message = "cc", channel = 1, number = 64,
  edge = "release",
}, function()
  sequence:start()
end)
```

See `/path/to/meldritch-lua/examples/engine/68-midi-buttons.lua` for all three supported
message forms. A matching Note binding is consumed before note allocation, so
a pad used as an action does not also play a voice. This covers every control
on a MicroLab or MPK mini that actually emits one of those MIDI messages,
including MPK pads in Note, CC, and Program Change modes. Hardware-local mode
buttons are different: for example, octave and shift controls may change the
controller's own state without emitting an addressable MIDI event. No software
hook can observe such a press; the resulting notes and other emitted messages
remain available normally.

### Capturing controller button protocols

Use the raw monitor before assigning unknown controller buttons. It requests no
exclusive access, retains complete SysEx and system messages, and accepts either
a port index or a case-insensitive unique name from `midi-ports`:

```sh
cargo run -p meldritch2 -- midi-ports
cargo run -p meldritch2 -- midi-sniff "MicroLab" 30
cargo run -p meldritch2 -- midi-sniff "MPK mini" 30
```

Press and release one control at a time, including modified combinations such
as Shift+Octave. Each line contains the device timestamp, exact hexadecimal
bytes, packet length, and a best-effort description. Exact bytes remain the
authority when a packet is vendor-specific.

If a control produces no MIDI-level output, capture beneath ALSA with Linux
`usbmon`. Find the bus and device numbers with `lsusb`, then capture only that
device (USB addresses can change after reconnecting):

```sh
sudo modprobe usbmon
sudo mount -t debugfs none /sys/kernel/debug  # only if debugfs is not mounted
sudo bash tools/usb-button-capture.sh BUS DEVICE 30 \
  > /tmp/microlab-buttons.usbmon
```

Repeat for the MPK mini and keep a written sequence of the tested controls so
packets can be correlated with presses. The helper neither detaches a kernel
driver nor writes to the device. A button with no MIDI message and no USB IN
traffic is firmware-local; host software cannot directly hook that press.

Once `midi-sniff` identifies a complete vendor or SysEx packet, bind its exact
bytes without adding device-specific Rust code:

```lua
instrument:on_midi_packet({
  name = "Captured vendor action",
  bytes = { 0xf0, 0x7d, 0x4d, 0x32, 0x01, 0xf7 }, -- example only
}, function()
  sequence:stop()
end)
```

Raw hooks compare the complete packet. Do not copy the example bytes; use the
bytes observed from the actual controller and firmware revision.

Audio and MIDI device commands depend on available host hardware. The active
repository check is:

```sh
bash tools/check.sh
```

Read [PHILOSOPHY.md](PHILOSOPHY.md) for the design constitution and
[ARCHITECTURE.md](ARCHITECTURE.md) for the boundary between verified reality,
current limitations, and intended architecture.
