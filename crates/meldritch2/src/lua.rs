use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use mlua::{AnyUserData, Function, Lua, Table, UserData, UserDataMethods, Value};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::contract;
use crate::event_bridge::{
    EventKind, EventRuntime, LuaEventUiState, LuaSubscription, ScreenLifecycle, ScreenSubscription,
    SubscriptionRegistry,
};
use crate::model::{
    Action, Automation, AutomationInterpolation, Connection, Control, ControlPage, ControlScale,
    ControlSurface, Endpoint, ExternalInput, ExternalParameter, ExternalPort, Graph,
    LiveMidiConnection, LiveMidiEndpoint, LiveMidiInput, LiveMidiModule, LiveMidiModuleKind,
    LiveMidiNoteSource, MidiButton, MidiButtonEdge, MidiButtonMessage, MidiCc, MidiNotes,
    MidiPacket, MidiPoly, MidiPolyVoice, Module, ModuleRuntime, Navigation, NavigationBinding,
    NavigationEvent, ParameterId, Performance, PerformanceSurface, PerformanceTrackView,
    PolyOverflow, Screen, Subpatch, SubpatchInstance, SurfaceAction, SurfaceButton,
    SurfaceButtonMode, Widget,
};
use crate::sample::{PreparedSample, SampleBank};
use crate::sequencer::{NoteEvent, SequencerControl};

pub const HOST_API_VERSION: &str = "1.0.0";
pub const HOST_CAPABILITIES: &[(&str, &str)] = &[
    ("graph.core", "1.0.0"),
    ("instrument.core", "1.0.0"),
    ("audio.modules", "1.0.0"),
    ("midi.routing", "1.0.0"),
    ("sequencer.core", "1.0.0"),
    ("sequencer.persistence.v2", "1.0.0"),
    ("events.subscription", "1.0.0"),
    ("samples.bank", "1.0.0"),
    ("vst3.host", "1.0.0"),
    ("web.performance", "1.0.0"),
    ("ui.control-surfaces", "1.0.0"),
    ("hardware.apc", "1.0.0"),
    ("hardware.stream-deck", "1.0.0"),
];

fn supports_host_api(requested: &str) -> bool {
    let compact = requested.replace(' ', "");
    requested == HOST_API_VERSION
        || requested == "1"
        || requested == "^1"
        || compact == ">=1.0.0<2.0.0"
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplicationManifest {
    name: String,
    version: String,
    entry: String,
    lua_host_api: String,
    capabilities: Vec<String>,
    #[serde(default)]
    libraries: Vec<String>,
    #[serde(default)]
    assets: Vec<String>,
    #[serde(default)]
    requirements: serde_json::Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryCatalog {
    catalog_version: u32,
    libraries: Vec<LibraryDefinition>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryDefinition {
    id: String,
    version: String,
    entry: String,
    lua_host_api: String,
    sha256: String,
}

struct ResolvedLibrary {
    id: String,
    source_name: String,
    source: String,
}

struct ResolvedApplication {
    entry: PathBuf,
    libraries: Vec<ResolvedLibrary>,
}

fn configured_catalog_path() -> Option<PathBuf> {
    std::env::var_os("MELDRITCH_LUA_CATALOG").map(PathBuf::from)
}

fn resolve_libraries(
    requested: &[String],
    catalog_path: Option<&Path>,
) -> Result<Vec<ResolvedLibrary>, String> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let catalog_path = catalog_path.ok_or_else(|| {
        format!(
            "application requires Lua libraries [{}], but MELDRITCH_LUA_CATALOG is not configured",
            requested.join(", ")
        )
    })?;
    let bytes = std::fs::read(catalog_path).map_err(|error| {
        format!(
            "read Lua library catalog {}: {error}",
            catalog_path.display()
        )
    })?;
    let catalog: LibraryCatalog = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "parse Lua library catalog {}: {error}",
            catalog_path.display()
        )
    })?;
    if catalog.catalog_version != 1 {
        return Err(format!(
            "Lua library catalog {} has unsupported catalog_version {}; engine supports 1",
            catalog_path.display(),
            catalog.catalog_version
        ));
    }
    let mut definitions = BTreeMap::new();
    for definition in catalog.libraries {
        let id = definition.id.clone();
        if definitions.insert(id.clone(), definition).is_some() {
            return Err(format!(
                "Lua library catalog contains duplicate identifier '{id}'"
            ));
        }
    }
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(requested.len());
    let root = catalog_path
        .parent()
        .ok_or_else(|| "Lua library catalog must have a parent directory".to_string())?;
    for id in requested {
        if !seen.insert(id.as_str()) {
            return Err(format!(
                "application declares Lua library '{id}' more than once"
            ));
        }
        let definition = definitions.get(id).ok_or_else(|| {
            format!(
                "Lua library '{id}' is not present in {}",
                catalog_path.display()
            )
        })?;
        if definition.version.is_empty() {
            return Err(format!("Lua library '{id}' has an empty version"));
        }
        if !supports_host_api(&definition.lua_host_api) {
            return Err(format!(
                "Lua library '{id}' requires host API {}, engine provides {}",
                definition.lua_host_api, HOST_API_VERSION
            ));
        }
        let relative = Path::new(&definition.entry);
        if relative.is_absolute()
            || relative.components().count() != 1
            || !matches!(
                relative.extension().and_then(|value| value.to_str()),
                Some("lua")
            )
        {
            return Err(format!(
                "Lua library '{id}' has unsafe entry '{}'",
                definition.entry
            ));
        }
        let path = root.join(relative);
        let source = std::fs::read_to_string(&path)
            .map_err(|error| format!("read Lua library '{id}' at {}: {error}", path.display()))?;
        let digest = format!("{:x}", Sha256::digest(source.as_bytes()));
        if digest != definition.sha256 {
            return Err(format!(
                "Lua library '{id}' digest mismatch at {}: expected {}, found {digest}",
                path.display(),
                definition.sha256
            ));
        }
        resolved.push(ResolvedLibrary {
            id: id.clone(),
            source_name: path.display().to_string(),
            source,
        });
    }
    Ok(resolved)
}

fn resolve_application_spec(
    path: &Path,
    catalog_path: Option<&Path>,
) -> Result<ResolvedApplication, String> {
    if path.is_file() {
        return Ok(ResolvedApplication {
            entry: path.to_path_buf(),
            libraries: Vec::new(),
        });
    }
    if !path.is_dir() {
        return Err(format!(
            "application path does not exist: {}",
            path.display()
        ));
    }
    let manifest_path = path.join("application.json");
    let bytes = std::fs::read(&manifest_path)
        .map_err(|error| format!("read {}: {error}", manifest_path.display()))?;
    let manifest: ApplicationManifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse {}: {error}", manifest_path.display()))?;
    if manifest.name.is_empty() || manifest.version.is_empty() {
        return Err("application manifest requires nonempty name and version".into());
    }
    if !supports_host_api(&manifest.lua_host_api) {
        return Err(format!(
            "application '{}' requires Lua host API {}, engine provides {}",
            manifest.name, manifest.lua_host_api, HOST_API_VERSION
        ));
    }
    let available = HOST_CAPABILITIES
        .iter()
        .map(|(id, _)| *id)
        .collect::<BTreeSet<_>>();
    let missing = manifest
        .capabilities
        .iter()
        .filter(|capability| !available.contains(capability.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(format!(
            "application '{}' requires unavailable capabilities: {}",
            manifest.name,
            missing.join(", ")
        ));
    }
    let relative = Path::new(&manifest.entry);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err("application entry must stay within its application directory".into());
    }
    let entry = path.join(relative);
    if !entry.is_file() {
        return Err(format!(
            "application '{}' entry does not exist: {}",
            manifest.name,
            entry.display()
        ));
    }
    let libraries = resolve_libraries(&manifest.libraries, catalog_path)?;
    let _ = (manifest.assets, manifest.requirements);
    Ok(ResolvedApplication { entry, libraries })
}

/// Resolve either a direct Lua entry file or a contract-defined application
/// directory. Manifest compatibility is checked before the entry script is
/// read or evaluated.
pub fn resolve_application(path: &Path) -> Result<PathBuf, String> {
    resolve_application_spec(path, configured_catalog_path().as_deref()).map(|item| item.entry)
}

pub fn read_application(path: &Path) -> Result<Graph, String> {
    read_application_program(path).map(Program::into_graph)
}

pub fn read_application_program(path: &Path) -> Result<Program, String> {
    read_application_program_with_catalog(path, configured_catalog_path().as_deref())
}

fn read_application_program_with_catalog(
    path: &Path,
    catalog_path: Option<&Path>,
) -> Result<Program, String> {
    let resolved = resolve_application_spec(path, catalog_path)?;
    let script = std::fs::read_to_string(&resolved.entry)
        .map_err(|error| format!("read {}: {error}", resolved.entry.display()))?;
    read_program_with_root_and_libraries(
        &script,
        resolved.entry.parent().unwrap_or(Path::new(".")),
        &resolved.libraries,
    )
}

#[derive(Clone, Debug)]
struct LuaSampleBank(SampleBank);
#[derive(Clone, Debug)]
struct LuaSample(Arc<PreparedSample>);
#[derive(Clone)]
struct LuaSequencer {
    control: Arc<SequencerControl>,
    subscriptions: SubscriptionRegistry,
}
#[derive(Clone, Debug)]
struct LuaSequencerTrack {
    sequencer: Arc<SequencerControl>,
    track: usize,
}
#[derive(Clone, Debug)]
struct LuaSequencerTempo(Arc<SequencerControl>);
#[derive(Clone, Copy, Debug)]
struct LuaPlaitsModel(crate::plaits::PlaitsModel);
#[derive(Clone, Debug)]
struct LuaVst3(Arc<crate::vst3::Spec>);
#[derive(Clone, Debug)]
struct LuaPresetCatalog(Arc<crate::vst3::PresetCatalog>);
#[derive(Clone)]
struct LuaWebServer(Rc<RefCell<crate::web::Application>>);
#[derive(Clone)]
struct LuaWebPerformance(Rc<RefCell<crate::web::Application>>);
#[derive(Clone)]
struct LuaWebPlane {
    application: Rc<RefCell<crate::web::Application>>,
    id: String,
}
struct LuaPianoRoll {
    options: Rc<RefCell<crate::web::PianoRollOptions>>,
    sequencer: Arc<crate::sequencer::SequencerControl>,
    tracks: Vec<usize>,
}

impl UserData for LuaPianoRoll {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("hide", |_, this, field: String| {
            this.options.borrow_mut().hidden.insert(field);
            Ok(())
        });
        methods.add_method("lock", |_, this, (field, value): (String, Value)| {
            let value = match value {
                Value::Nil => serde_json::Value::Null,
                Value::Boolean(value) => value.into(),
                Value::Integer(value) => value.into(),
                _ => {
                    return Err(mlua::Error::external(
                        "editor overrides require an integer or boolean",
                    ));
                }
            };
            if !value.is_null() {
                if field == "steps" {
                    let steps = value
                        .as_u64()
                        .and_then(|steps| usize::try_from(steps).ok())
                        .ok_or_else(|| mlua::Error::external("Invalid step count"))?;
                    this.sequencer
                        .lock_note_editor_length(&this.tracks, steps)
                        .map_err(mlua::Error::external)?;
                } else {
                    crate::web::configure_piano_roll(
                        &this.sequencer,
                        &this.tracks,
                        &field,
                        &value,
                        None,
                    )
                    .map_err(mlua::Error::external)?;
                }
            }
            this.options.borrow_mut().locked.insert(field);
            Ok(())
        });
    }
}

impl UserData for LuaSample {}
impl UserData for LuaSequencerTrack {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("borrow_track", |_, this, ()| Ok(this.track));
    }
}
impl UserData for LuaSequencerTempo {}
impl UserData for LuaPlaitsModel {}
impl UserData for LuaVst3 {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("descriptor", |lua, this, ()| {
            descriptor_table(lua, &this.0.descriptor)
        });
        methods.add_method("parameters", |lua, this, ()| parameter_table(lua, &this.0));
        methods.add_method("preset_catalog", |lua, this, ()| {
            this.0
                .preset_catalog
                .as_ref()
                .cloned()
                .or_else(|| {
                    this.0
                        .managed_presets
                        .as_ref()
                        .map(|bank| Arc::clone(&bank.catalog))
                })
                .map(|catalog| lua.create_userdata(LuaPresetCatalog(catalog)))
                .transpose()
        });
        methods.add_method("preset_initial", |_, this, ()| {
            Ok(this
                .0
                .preset_catalog
                .as_ref()
                .map(|catalog| catalog.initial)
                .or_else(|| {
                    this.0
                        .managed_presets
                        .as_ref()
                        .map(|bank| bank.catalog.initial)
                }))
        });
        methods.add_method("preset_count", |_, this, ()| {
            Ok(this
                .0
                .preset_catalog
                .as_ref()
                .map(|catalog| catalog.patches.len())
                .or_else(|| {
                    this.0
                        .managed_presets
                        .as_ref()
                        .map(|bank| bank.catalog.patches.len())
                })
                .unwrap_or(0))
        });
        methods.add_method("open_editor", |_, this, ()| {
            let editor = this
                .0
                .editor
                .as_ref()
                .ok_or_else(|| mlua::Error::external("VST3 editor access was not enabled"))?;
            editor.request();
            Ok(())
        });
        methods.add_method_mut("set_parameter", |_, this, (id, value): (u32, f64)| {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(mlua::Error::external(
                    "VST3 parameter value must be finite and normalized to 0..1",
                ));
            }
            let parameter = this
                .0
                .parameters
                .iter()
                .find(|parameter| parameter.id == id)
                .ok_or_else(|| mlua::Error::external(format!("unknown VST3 parameter ID {id}")))?;
            if parameter.read_only {
                return Err(mlua::Error::external(format!(
                    "VST3 parameter {} ('{}') is read-only",
                    id, parameter.name
                )));
            }
            Arc::make_mut(&mut this.0).initial_values.insert(id, value);
            Ok(())
        });
        methods.add_method_mut("load_state", |_, this, bytes: Table| {
            let state = bytes
                .sequence_values::<u8>()
                .collect::<mlua::Result<Vec<_>>>()?;
            Arc::make_mut(&mut this.0).state = Some(state);
            Ok(())
        });
    }
}
impl UserData for LuaPresetCatalog {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("entries", |lua, this, ()| {
            let entries = lua.create_table()?;
            for (index, patch) in this.0.patches.iter().enumerate() {
                let entry = lua.create_table()?;
                entry.set("index", index)?;
                entry.set("id", patch.id.clone())?;
                entry.set("name", patch.name.clone())?;
                entry.set("category", patch.category.clone())?;
                entries.set(index + 1, entry)?;
            }
            Ok(entries)
        });
    }
}

impl UserData for LuaWebServer {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        for method in ["get", "post", "put", "patch", "delete"] {
            let verb = method.to_owned();
            methods.add_method(
                method,
                move |_, this, (path, handler): (String, Function)| {
                    if !path.starts_with('/') {
                        return Err(mlua::Error::external(
                            "HTTP route paths must start with '/'",
                        ));
                    }
                    let method = verb
                        .to_ascii_uppercase()
                        .parse()
                        .map_err(mlua::Error::external)?;
                    this.0.borrow_mut().routes.push(crate::web::Route {
                        method,
                        path,
                        handler,
                    });
                    Ok(())
                },
            );
        }
        methods.add_method(
            "websocket",
            |_, this, (path, callbacks): (String, Table)| {
                if !path.starts_with('/') {
                    return Err(mlua::Error::external("WebSocket path must start with '/'"));
                }
                let mut application = this.0.borrow_mut();
                if application.websocket.is_some() {
                    return Err(mlua::Error::external(
                        "only one WebSocket endpoint is supported",
                    ));
                }
                application.websocket = Some(crate::web::WebSocketCallbacks {
                    path,
                    connected: callbacks.get("connected")?,
                    message: callbacks.get("message")?,
                    disconnected: callbacks.get("disconnected")?,
                });
                Ok(())
            },
        );
        methods.add_method("performance", |lua, this, spec: Table| {
            let mut application = this.0.borrow_mut();
            application.name = spec
                .get::<Option<String>>("name")?
                .unwrap_or_else(|| "Meldritch Performance".into());
            drop(application);
            lua.create_userdata(LuaWebPerformance(Rc::clone(&this.0)))
        });
        methods.add_method("credential", |_, this, (token, role): (String, String)| {
            if token.len() < 12 {
                return Err(mlua::Error::external(
                    "performer credentials must contain at least 12 characters",
                ));
            }
            let mut application = this.0.borrow_mut();
            if application
                .credentials
                .insert(token, role.clone())
                .is_some()
            {
                return Err(mlua::Error::external("duplicate performer credential"));
            }
            Ok(())
        });
    }
}

impl UserData for LuaWebPerformance {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("plane", |lua, this, spec: Table| {
            let id: String = spec.get("id")?;
            if id.is_empty() {
                return Err(mlua::Error::external("control plane id must not be empty"));
            }
            let roles: std::collections::BTreeSet<String> = spec
                .get::<Table>("roles")?
                .sequence_values::<String>()
                .collect::<mlua::Result<_>>()?;
            let read_only_roles: std::collections::BTreeSet<String> = spec
                .get::<Option<Table>>("read_only_roles")?
                .map(|roles| roles.sequence_values::<String>().collect())
                .transpose()?
                .unwrap_or_default();
            let plane = crate::web::ControlPlane {
                id: id.clone(),
                label: spec
                    .get::<Option<String>>("label")?
                    .unwrap_or_else(|| id.clone()),
                layout: spec.get("layout")?,
                roles,
                read_only_roles,
                controls: Vec::new(),
            };
            let planes = Rc::clone(&this.0.borrow().planes);
            if planes.borrow_mut().insert(id.clone(), plane).is_some() {
                return Err(mlua::Error::external("duplicate control plane id"));
            }
            lua.create_userdata(LuaWebPlane {
                application: Rc::clone(&this.0),
                id,
            })
        });
        methods.add_method("set", |lua, this, (name, value): (String, Value)| {
            use mlua::LuaSerdeExt;
            let value = lua.from_value::<serde_json::Value>(value)?;
            this.0
                .borrow_mut()
                .set_control_from_lua(&name, value)
                .map_err(mlua::Error::external)
        });
        methods.add_method("value", |_, this, name: String| {
            this.0.borrow().control_value(&name).ok_or_else(|| {
                mlua::Error::external(format!("unknown performance control '{name}'"))
            })
        });
        methods.add_method("control", |_, this, (name, spec): (String, Table)| {
            if name.is_empty() {
                return Err(mlua::Error::external(
                    "performance control name must not be empty",
                ));
            }
            let kind = match spec.get::<String>("type")?.as_str() {
                "continuous" => crate::web::ControlKind::Continuous,
                "toggle" => crate::web::ControlKind::Toggle,
                "trigger" => crate::web::ControlKind::Trigger,
                "choice" => crate::web::ControlKind::Choice,
                other => {
                    return Err(mlua::Error::external(format!(
                        "unknown performance control type '{other}'"
                    )));
                }
            };
            let choices = spec
                .get::<Option<Table>>("choices")?
                .map(|choices| {
                    choices
                        .sequence_values::<String>()
                        .collect::<mlua::Result<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default();
            if kind == crate::web::ControlKind::Choice && choices.is_empty() {
                return Err(mlua::Error::external(
                    "choice controls require nonempty choices",
                ));
            }
            let min = spec.get::<Option<f64>>("min")?.unwrap_or(0.0);
            let max = spec.get::<Option<f64>>("max")?.unwrap_or(1.0);
            if !min.is_finite() || !max.is_finite() || min >= max {
                return Err(mlua::Error::external(
                    "performance control range must be finite and increasing",
                ));
            }
            let definition = crate::web::PerformanceControl {
                label: spec
                    .get::<Option<String>>("label")?
                    .unwrap_or_else(|| name.clone()),
                group: spec.get("group")?,
                kind,
                target: spec.get("target")?,
                min,
                max,
                choices,
                changed: spec.get("changed")?,
                name: name.clone(),
            };
            if this
                .0
                .borrow_mut()
                .controls
                .insert(name, definition)
                .is_some()
            {
                return Err(mlua::Error::external("duplicate performance control"));
            }
            Ok(())
        });
        methods.add_method("role", |_, this, (name, spec): (String, Table)| {
            let value: Value = spec.get("controls")?;
            let controls = match value {
                Value::String(value) if value.to_str()? == "*" => None,
                Value::Table(table) => Some(
                    table
                        .sequence_values::<String>()
                        .collect::<mlua::Result<_>>()?,
                ),
                _ => {
                    return Err(mlua::Error::external(
                        "role controls must be '*' or a list of control names",
                    ));
                }
            };
            let application = this.0.borrow();
            if application
                .roles
                .borrow_mut()
                .insert(name, crate::web::Role { controls })
                .is_some()
            {
                return Err(mlua::Error::external("duplicate performer role"));
            }
            Ok(())
        });
        methods.add_method("assign", |_, this, (role, controls): (String, Value)| {
            let controls = match controls {
                Value::String(value) if value.to_str()? == "*" => None,
                Value::Table(table) => Some(
                    table
                        .sequence_values::<String>()
                        .collect::<mlua::Result<_>>()?,
                ),
                _ => {
                    return Err(mlua::Error::external(
                        "role assignment must be '*' or a list of control names",
                    ));
                }
            };
            let application = this.0.borrow();
            if let Some(names) = &controls {
                for name in names {
                    if !application.controls.contains_key(name) {
                        return Err(mlua::Error::external(format!(
                            "role assignment references unknown performance control '{name}'"
                        )));
                    }
                }
            }
            let mut roles = application.roles.borrow_mut();
            let assignment = roles
                .get_mut(&role)
                .ok_or_else(|| mlua::Error::external(format!("unknown performer role '{role}'")))?;
            assignment.controls = controls;
            Ok(())
        });
        methods.add_method("assign_plane", |_, this, (id, spec): (String, Table)| {
            let roles: std::collections::BTreeSet<String> = spec
                .get::<Table>("roles")?
                .sequence_values::<String>()
                .collect::<mlua::Result<_>>()?;
            let read_only_roles: std::collections::BTreeSet<String> = spec
                .get::<Option<Table>>("read_only_roles")?
                .map(|roles| roles.sequence_values::<String>().collect())
                .transpose()?
                .unwrap_or_default();
            let application = this.0.borrow();
            for role in roles.iter().chain(&read_only_roles) {
                if !application.roles.borrow().contains_key(role) {
                    return Err(mlua::Error::external(format!(
                        "plane assignment references unknown performer role '{role}'"
                    )));
                }
            }
            let planes = Rc::clone(&application.planes);
            drop(application);
            let mut planes = planes.borrow_mut();
            let plane = planes
                .get_mut(&id)
                .ok_or_else(|| mlua::Error::external(format!("unknown control plane '{id}'")))?;
            plane.roles = roles;
            plane.read_only_roles = read_only_roles;
            Ok(())
        });
    }
}

impl UserData for LuaWebPlane {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        for (method, kind, control_kind) in [
            ("fader", "fader", crate::web::ControlKind::Continuous),
            ("knob", "knob", crate::web::ControlKind::Continuous),
            ("toggle", "toggle", crate::web::ControlKind::Toggle),
        ] {
            methods.add_method(method, move |_, this, spec: Table| {
                let id: String = spec.get("id")?;
                let target: String = spec.get("target")?;
                if id.is_empty() {
                    return Err(mlua::Error::external("plane control id must not be empty"));
                }
                let min = spec.get::<Option<f64>>("min")?.unwrap_or(0.0);
                let max = spec.get::<Option<f64>>("max")?.unwrap_or(1.0);
                let scale = spec
                    .get::<Option<String>>("scale")?
                    .unwrap_or_else(|| "linear".into());
                if !matches!(scale.as_str(), "linear" | "log")
                    || min >= max
                    || (scale == "log" && min <= 0.0)
                {
                    return Err(mlua::Error::external(
                        "range control requires a valid linear/log range",
                    ));
                }
                let label = spec
                    .get::<Option<String>>("label")?
                    .unwrap_or_else(|| id.clone());
                let mut app = this.application.borrow_mut();
                if app.controls.contains_key(&id) {
                    return Err(mlua::Error::external("duplicate performance control id"));
                }
                app.controls.insert(
                    id.clone(),
                    crate::web::PerformanceControl {
                        name: id.clone(),
                        label: label.clone(),
                        group: Some(this.id.clone()),
                        kind: control_kind,
                        target: target.clone(),
                        min,
                        max,
                        choices: Vec::new(),
                        changed: None,
                    },
                );
                let planes = Rc::clone(&app.planes);
                drop(app);
                planes
                    .borrow_mut()
                    .get_mut(&this.id)
                    .unwrap()
                    .controls
                    .push(crate::web::PlaneControl::Range {
                        id,
                        label,
                        target,
                        kind,
                        min,
                        max,
                        scale,
                        unit: spec.get("unit")?,
                    });
                Ok(())
            });
        }
        methods.add_method("step_sequencer", |_, this, spec: Table| {
            let id: String = spec.get("id")?;
            if id.is_empty() {
                return Err(mlua::Error::external("plane control id must not be empty"));
            }
            let track: Table = spec.get("track")?;
            let sequence: Table = track.get("_sequence")?;
            let native: AnyUserData = sequence.get("_native")?;
            let native = native.borrow::<LuaSequencer>()?;
            let track_index: usize = track.get("_track_index")?;
            let pattern: Table = spec.get("pattern")?;
            let pattern_index: usize = pattern.get("index")?;
            let steps = spec.get::<Option<usize>>("steps")?.unwrap_or(16);
            if steps != 16 {
                return Err(mlua::Error::external(
                    "initial step sequencer requires exactly 16 steps",
                ));
            }
            let label = spec
                .get::<Option<String>>("label")?
                .unwrap_or_else(|| id.clone());
            let planes = Rc::clone(&this.application.borrow().planes);
            let mut planes = planes.borrow_mut();
            let plane = planes.get_mut(&this.id).unwrap();
            if plane.controls.iter().any(|control| control.id() == id) {
                return Err(mlua::Error::external("duplicate plane control id"));
            }
            plane.controls.push(crate::web::PlaneControl::Steps {
                id,
                label,
                sequencer: Arc::clone(&native.control),
                track: track_index,
                pattern: Some(pattern_index),
                steps,
            });
            Ok(())
        });
        methods.add_method("piano_roll", |_, this, spec: Table| {
            let id: String = spec.get("id")?;
            let track: Table = spec.get("track")?;
            let sequence: Table = track.get("_sequence")?;
            let native: AnyUserData = sequence.get("_native")?;
            let native = native.borrow::<LuaSequencer>()?;
            let tracks = track
                .get::<Table>("_track_indices")?
                .sequence_values::<usize>()
                .collect::<mlua::Result<Vec<_>>>()?;
            let steps = spec.get::<Option<usize>>("steps")?.unwrap_or(16);
            let pitch_min = spec.get::<Option<u8>>("pitch_min")?.unwrap_or(36);
            let pitch_max = spec.get::<Option<u8>>("pitch_max")?.unwrap_or(60);
            if id.is_empty()
                || !(1..=crate::sequencer::MAX_STEPS).contains(&steps)
                || tracks.is_empty()
                || tracks.len() > crate::sequencer::MAX_NOTE_VOICES
                || pitch_min >= pitch_max
                || pitch_max > 127
            {
                return Err(mlua::Error::external(
                    "piano roll requires an ID, 1..128 steps, 1..4 voices, and an increasing MIDI pitch range",
                ));
            }
            let label = spec
                .get::<Option<String>>("label")?
                .unwrap_or_else(|| id.clone());
            let planes = Rc::clone(&this.application.borrow().planes);
            let mut planes = planes.borrow_mut();
            let plane = planes.get_mut(&this.id).unwrap();
            if plane.controls.iter().any(|control| control.id() == id) {
                return Err(mlua::Error::external("duplicate plane control id"));
            }
            if let Some(key) = spec.get::<Option<u8>>("reference_key")? {
                if key >= 24 {
                    return Err(mlua::Error::external("reference_key must be 0..23 (C major through B minor)"));
                }
                native.control.configure_note_editor(&tracks, crate::sequencer::NoteEditorSettings {
                    keyed: true,
                    tonic: key % 12,
                    minor: key >= 12,
                    ..Default::default()
                }).map_err(mlua::Error::external)?;
            } else if spec.get::<Option<bool>>("keyed")?.unwrap_or(true) {
                native.control.initialize_note_editor(&tracks);
            }
            native.control.initialize_note_editor_lengths(&tracks, steps);
            let options = Rc::new(RefCell::new(crate::web::PianoRollOptions::default()));
            plane.controls.push(crate::web::PlaneControl::PianoRoll {
                id,
                label,
                sequencer: Arc::clone(&native.control),
                tracks: tracks.clone(),
                steps,
                pitch_min,
                pitch_max,
                options: Rc::clone(&options),
            });
            Ok(LuaPianoRoll { options, sequencer: Arc::clone(&native.control), tracks })
        });
        methods.add_method("drum_grid", |_, this, spec: Table| {
            let id: String = spec.get("id")?;
            let kit: Table = spec.get("kit")?;
            let kit_name: String = kit.get("name")?;
            let sequence: Table = kit.get("_sequence")?;
            let native: AnyUserData = sequence.get("_native")?;
            let native = native.borrow::<LuaSequencer>()?;
            let voices: Table = kit.get("voices")?;
            let mut lanes = Vec::new();
            for voice in voices.sequence_values::<Table>() {
                let voice = voice?;
                let track: Table = voice.get("track")?;
                lanes.push(crate::web::DrumLane {
                    id: voice.get("id")?,
                    label: voice.get("label")?,
                    track: track.get("_track_index")?,
                    note: voice.get("note")?,
                });
            }
            let steps = spec.get::<Option<usize>>("steps")?.unwrap_or(16);
            if id.is_empty() || !(1..=64).contains(&steps) || lanes.is_empty() || lanes.len() > 8 {
                return Err(mlua::Error::external(
                    "drum grid requires an ID, 1..64 steps, and 1..8 kit voices",
                ));
            }
            let label = spec
                .get::<Option<String>>("label")?
                .unwrap_or_else(|| id.clone());
            let planes = Rc::clone(&this.application.borrow().planes);
            let mut planes = planes.borrow_mut();
            let plane = planes.get_mut(&this.id).unwrap();
            if plane.controls.iter().any(|control| control.id() == id) {
                return Err(mlua::Error::external("duplicate plane control id"));
            }
            plane.controls.push(crate::web::PlaneControl::DrumGrid {
                id,
                label,
                kit_name,
                sequencer: Arc::clone(&native.control),
                lanes,
                steps,
            });
            Ok(())
        });
        methods.add_method("pattern_selector", |_, this, spec: Table| {
            let id: String = spec.get("id")?;
            let sequence: Table = spec.get("sequencer")?;
            let native: AnyUserData = sequence.get("_native")?;
            let native = native.borrow::<LuaSequencer>()?;
            let boundary = spec
                .get::<Option<String>>("boundary")?
                .unwrap_or_else(|| "cycle".into());
            if id.is_empty() || !matches!(boundary.as_str(), "immediate" | "beat" | "bar" | "cycle")
            {
                return Err(mlua::Error::external(
                    "pattern selector requires an ID and immediate/beat/bar/cycle boundary",
                ));
            }
            let label = spec
                .get::<Option<String>>("label")?
                .unwrap_or_else(|| id.clone());
            let planes = Rc::clone(&this.application.borrow().planes);
            let mut planes = planes.borrow_mut();
            let plane = planes.get_mut(&this.id).unwrap();
            if plane.controls.iter().any(|control| control.id() == id) {
                return Err(mlua::Error::external("duplicate plane control id"));
            }
            plane.controls.push(crate::web::PlaneControl::Patterns {
                id,
                label,
                sequencer: Arc::clone(&native.control),
                default_boundary: boundary,
            });
            Ok(())
        });
        methods.add_method("preset_selector", |_, this, spec: Table| {
            let id: String = spec.get("id")?;
            let target: String = spec.get("target")?;
            let catalog = spec.get::<Option<AnyUserData>>("catalog")?;
            let (names, entries, status) = if let Some(catalog) = catalog {
                let catalog = catalog.borrow::<LuaPresetCatalog>()?;
                let names = catalog
                    .0
                    .patches
                    .iter()
                    .map(|patch| patch.name.clone())
                    .collect::<Vec<_>>();
                let entries = catalog
                    .0
                    .patches
                    .iter()
                    .map(|patch| crate::web::PresetEntry {
                        id: patch.id.clone(),
                        name: patch.name.clone(),
                        bank: patch.bank.clone(),
                        category: patch.category.clone(),
                    })
                    .collect();
                (names, entries, Some(Arc::clone(&catalog.0.status)))
            } else {
                let names = spec
                    .get::<Table>("presets")?
                    .sequence_values::<String>()
                    .collect::<mlua::Result<Vec<_>>>()?;
                let entries = names
                    .iter()
                    .map(|name| crate::web::PresetEntry {
                        id: name.clone(),
                        name: name.clone(),
                        bank: "Authored".into(),
                        category: "Uncategorized".into(),
                    })
                    .collect();
                (names, entries, None)
            };
            if id.is_empty()
                || target.is_empty()
                || names.len() < 2
                || names.iter().any(String::is_empty)
                || (status.is_none() && names.iter().collect::<BTreeSet<_>>().len() != names.len())
            {
                return Err(mlua::Error::external(
                    "preset selector requires an ID, target, and at least two unique named presets",
                ));
            }
            let label = spec
                .get::<Option<String>>("label")?
                .unwrap_or_else(|| id.clone());
            let mut app = this.application.borrow_mut();
            if app.controls.contains_key(&id) {
                return Err(mlua::Error::external("duplicate performance control id"));
            }
            app.controls.insert(
                id.clone(),
                crate::web::PerformanceControl {
                    name: id.clone(),
                    label: label.clone(),
                    group: Some(this.id.clone()),
                    kind: crate::web::ControlKind::Choice,
                    target: target.clone(),
                    min: 0.0,
                    max: (names.len() - 1) as f64,
                    choices: names.clone(),
                    changed: None,
                },
            );
            let planes = Rc::clone(&app.planes);
            drop(app);
            let mut planes = planes.borrow_mut();
            let plane = planes.get_mut(&this.id).unwrap();
            if plane.controls.iter().any(|control| control.id() == id) {
                return Err(mlua::Error::external("duplicate plane control id"));
            }
            plane.controls.push(crate::web::PlaneControl::Presets {
                id,
                label,
                target,
                names,
                entries,
                status,
            });
            Ok(())
        });
        methods.add_method("adsr", |_, this, spec: Table| {
            let id: String = spec.get("id")?;
            if id.is_empty() {
                return Err(mlua::Error::external("ADSR control id must not be empty"));
            }
            let label = spec
                .get::<Option<String>>("label")?
                .unwrap_or_else(|| id.clone());
            let normalized = spec.get::<Option<bool>>("normalized")?.unwrap_or(false);
            let definitions = if normalized {
                [
                    ("attack", 0.0, 1.0, "linear", "normalized"),
                    ("decay", 0.0, 1.0, "linear", "normalized"),
                    ("sustain", 0.0, 1.0, "linear", "normalized"),
                    ("release", 0.0, 1.0, "linear", "normalized"),
                ]
            } else {
                [
                    ("attack", 0.001, 5.0, "log", "s"),
                    ("decay", 0.001, 5.0, "log", "s"),
                    ("sustain", 0.0, 1.0, "linear", ""),
                    ("release", 0.001, 10.0, "log", "s"),
                ]
            };
            let mut parameters = Vec::new();
            let mut app = this.application.borrow_mut();
            for (name, default_min, default_max, scale, unit) in definitions {
                let target: String = spec.get(name)?;
                let control = format!("{id}.{name}");
                let min = spec
                    .get::<Option<f64>>(format!("{name}_min"))?
                    .unwrap_or(default_min);
                let max = spec
                    .get::<Option<f64>>(format!("{name}_max"))?
                    .unwrap_or(default_max);
                if !min.is_finite()
                    || !max.is_finite()
                    || min >= max
                    || (scale == "log" && min <= 0.0)
                    || app.controls.contains_key(&control)
                {
                    return Err(mlua::Error::external("invalid or duplicate ADSR parameter"));
                }
                app.controls.insert(
                    control.clone(),
                    crate::web::PerformanceControl {
                        name: control.clone(),
                        label: format!("{label} {name}"),
                        group: Some(this.id.clone()),
                        kind: crate::web::ControlKind::Continuous,
                        target: target.clone(),
                        min,
                        max,
                        choices: Vec::new(),
                        changed: None,
                    },
                );
                parameters.push(crate::web::AdsrParameter {
                    name,
                    control,
                    target,
                    min,
                    max,
                    scale: scale.into(),
                    unit,
                });
            }
            let planes = Rc::clone(&app.planes);
            drop(app);
            let mut planes = planes.borrow_mut();
            let plane = planes.get_mut(&this.id).unwrap();
            if plane.controls.iter().any(|control| control.id() == id) {
                return Err(mlua::Error::external("duplicate plane control id"));
            }
            plane.controls.push(crate::web::PlaneControl::Adsr {
                id,
                label,
                parameters,
            });
            Ok(())
        });
        methods.add_method("trigger", |_, this, spec: Table| {
            let id: String = spec.get("id")?;
            if id.is_empty() {
                return Err(mlua::Error::external("plane control id must not be empty"));
            }
            let label = spec
                .get::<Option<String>>("label")?
                .unwrap_or_else(|| id.clone());
            let callback: Function = spec.get("triggered")?;
            let planes = Rc::clone(&this.application.borrow().planes);
            let mut planes = planes.borrow_mut();
            let plane = planes.get_mut(&this.id).unwrap();
            if plane.controls.iter().any(|control| control.id() == id) {
                return Err(mlua::Error::external("duplicate plane control id"));
            }
            plane.controls.push(crate::web::PlaneControl::Trigger {
                id,
                label,
                callback,
                serial: Rc::new(std::cell::Cell::new(0)),
            });
            Ok(())
        });
    }
}

fn descriptor_table(lua: &Lua, descriptor: &crate::vst3::Descriptor) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("id", descriptor.class_id.clone())?;
    table.set("name", descriptor.name.clone())?;
    table.set("vendor", descriptor.vendor.clone())?;
    table.set("category", descriptor.category.clone())?;
    table.set("version", descriptor.version.clone())?;
    table.set("instrument", descriptor.instrument)?;
    table.set("path", descriptor.path.to_string_lossy().into_owned())?;
    Ok(table)
}

fn parameter_table(lua: &Lua, spec: &crate::vst3::Spec) -> mlua::Result<Table> {
    let result = lua.create_table()?;
    for (index, parameter) in spec.parameters.iter().enumerate() {
        let item = lua.create_table()?;
        item.set("id", parameter.id)?;
        item.set("key", crate::vst3::Spec::parameter_name(parameter.id))?;
        item.set("name", parameter.name.clone())?;
        item.set("value", spec.initial_value(parameter))?;
        item.set("default", parameter.default)?;
        item.set("unit", parameter.unit.clone())?;
        item.set("steps", parameter.step_count)?;
        item.set("automatable", parameter.automatable)?;
        item.set("read_only", parameter.read_only)?;
        item.set("display", parameter.display.clone())?;
        item.set("bypass", parameter.bypass)?;
        item.set("flags", parameter.flags)?;
        result.set(index + 1, item)?;
    }
    Ok(result)
}
impl UserData for LuaSampleBank {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("load", |lua, this, (name, variant): (String, usize)| {
            lua.create_userdata(LuaSample(
                this.0.load(&name, variant).map_err(mlua::Error::external)?,
            ))
        });
    }
}

fn parse_midi_pitch(value: Value) -> mlua::Result<u8> {
    match value {
        Value::Integer(value) if (0..=127).contains(&value) => Ok(value as u8),
        Value::Number(value) if value.fract() == 0.0 && (0.0..=127.0).contains(&value) => {
            Ok(value as u8)
        }
        Value::String(value) => {
            let value = value.to_str()?.to_ascii_uppercase();
            let split = value
                .find(|character: char| character == '-' || character.is_ascii_digit())
                .ok_or_else(|| mlua::Error::external("note name requires an octave, such as C3"))?;
            let (name, octave) = value.split_at(split);
            let semitone = match name {
                "C" => 0,
                "C#" | "DB" => 1,
                "D" => 2,
                "D#" | "EB" => 3,
                "E" => 4,
                "F" => 5,
                "F#" | "GB" => 6,
                "G" => 7,
                "G#" | "AB" => 8,
                "A" => 9,
                "A#" | "BB" => 10,
                "B" => 11,
                _ => return Err(mlua::Error::external("unknown note name")),
            };
            let octave: i16 = octave
                .parse()
                .map_err(|_| mlua::Error::external("note name has an invalid octave"))?;
            let midi = (octave + 1) * 12 + semitone;
            u8::try_from(midi)
                .ok()
                .filter(|midi| *midi <= 127)
                .ok_or_else(|| mlua::Error::external("note name is outside MIDI 0..127"))
        }
        _ => Err(mlua::Error::external(
            "pitch must be MIDI 0..127 or a note name such as C3",
        )),
    }
}

impl UserData for LuaSequencer {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("track", |lua, this, name: String| {
            let track = this
                .control
                .add_track(name)
                .map_err(mlua::Error::external)?;
            lua.create_userdata(LuaSequencerTrack {
                sequencer: Arc::clone(&this.control),
                track,
            })
        });
        methods.add_method("set_steps", |_, this, (track, values): (usize, Table)| {
            let values = values
                .sequence_values::<f32>()
                .collect::<mlua::Result<Vec<_>>>()?;
            this.control
                .set_steps(track, &values)
                .map_err(mlua::Error::external)
        });
        methods.add_method("define_pattern", |_, this, name: String| {
            this.control
                .define_pattern(name)
                .map_err(mlua::Error::external)
        });
        methods.add_method(
            "set_pattern_steps",
            |_, this, (pattern, track, values): (usize, usize, Table)| {
                let values = values
                    .sequence_values::<f32>()
                    .collect::<mlua::Result<Vec<_>>>()?;
                this.control
                    .set_pattern_steps(pattern, track, &values)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method(
            "set_pattern_offsets",
            |_, this, (pattern, track, values): (usize, usize, Table)| {
                let values = values
                    .sequence_values::<f32>()
                    .collect::<mlua::Result<Vec<_>>>()?;
                this.control
                    .set_pattern_offsets(pattern, track, &values)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method("set_pattern_notes", |_, this, (pattern, track, pitches, gates, velocities): (usize, usize, Table, Table, Table)| {
            let pitches=pitches.sequence_values::<f32>().collect::<mlua::Result<Vec<_>>>()?;
            let gates=gates.sequence_values::<f32>().collect::<mlua::Result<Vec<_>>>()?;
            let velocities=velocities.sequence_values::<f32>().collect::<mlua::Result<Vec<_>>>()?;
            this.control.set_pattern_notes(pattern,track,&pitches,&gates,&velocities).map_err(mlua::Error::external)
        });
        methods.add_method(
            "set_note_events",
            |_, this, (pattern, tracks, events, length): (usize, Table, Table, usize)| {
                let tracks = tracks
                    .sequence_values::<usize>()
                    .collect::<mlua::Result<Vec<_>>>()?;
                let mut parsed = Vec::new();
                for (index, event) in events.sequence_values::<Table>().enumerate() {
                    let event = event?;
                    let step: i64 = event.get("step")?;
                    let duration: i64 = event.get::<Option<i64>>("duration")?.unwrap_or(1);
                    let velocity: i64 = event.get::<Option<i64>>("velocity")?.unwrap_or(100);
                    let id = event
                        .get::<Option<u32>>("id")?
                        .unwrap_or((index + 1) as u32);
                    if step < 1
                        || step > length as i64
                        || duration < 1
                        || duration > u8::MAX as i64
                        || !(1..=127).contains(&velocity)
                    {
                        return Err(mlua::Error::external(
                            "note step, duration, and velocity must be positive integers within the pattern and MIDI range",
                        ));
                    }
                    parsed.push(NoteEvent {
                        id,
                        step: (step - 1) as u8,
                        pitch: parse_midi_pitch(event.get("pitch")?)?,
                        velocity: velocity as u8,
                        duration: duration as u8,
                        legato: event.get::<Option<bool>>("legato")?.unwrap_or(false),
                    });
                }
                this.control
                    .set_note_events(pattern, &tracks, length, &parsed)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method(
            "logical_notes",
            |lua, this, (pattern, first_track): (usize, usize)| {
                let length = this
                    .control
                    .pattern_length(pattern, first_track)
                    .ok_or_else(|| mlua::Error::external("unknown logical note pattern"))?;
                let result = lua.create_table()?;
                result.set("length", length)?;
                let notes = lua.create_table()?;
                for (index, event) in this
                    .control
                    .note_events(pattern, first_track)
                    .into_iter()
                    .enumerate()
                {
                    let note = lua.create_table()?;
                    note.set("id", event.id)?;
                    note.set("step", usize::from(event.step) + 1)?;
                    note.set("pitch", event.pitch)?;
                    note.set("velocity", event.velocity)?;
                    note.set("duration", event.duration)?;
                    note.set("legato", event.legato)?;
                    notes.set(index + 1, note)?;
                }
                result.set("notes", notes)?;
                Ok(result)
            },
        );
        methods.add_method("queue_pattern", |_, this, pattern: usize| {
            this.control
                .queue_pattern(pattern)
                .map_err(mlua::Error::external)
        });
        methods.add_method(
            "queue_pattern_quantized",
            |_, this, (pattern, quantization): (usize, usize)| {
                this.control
                    .queue_pattern_quantized(pattern, quantization)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method(
            "queue_scene",
            |_, this, (pattern, quantization): (usize, usize)| {
                this.control
                    .queue_scene(pattern, quantization)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method(
            "queue_clip",
            |_, this, (track, pattern, quantization): (usize, usize, usize)| {
                this.control
                    .queue_clip(track, pattern, quantization)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method("copy_pattern", |_, this, (from, to): (usize, usize)| {
            this.control
                .copy_pattern(from, to)
                .map_err(mlua::Error::external)
        });
        methods.add_method(
            "duplicate_pattern",
            |_, this, (from, name): (usize, String)| {
                this.control
                    .duplicate_pattern(from, name)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method(
            "copy_pattern_track",
            |_, this, (from, to, track): (usize, usize, usize)| {
                this.control
                    .copy_pattern_track(from, to, track)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method(
            "set_scene_membership",
            |_, this, (scene, clips): (usize, Table)| {
                let mut parsed = Vec::new();
                for pair in clips.pairs::<usize, Value>() {
                    let (track, clip) = pair?;
                    let clip = match clip {
                        Value::Integer(value) if value >= 0 => Some(value as usize),
                        Value::Nil | Value::Boolean(false) => None,
                        _ => return Err(mlua::Error::external("invalid scene clip membership")),
                    };
                    parsed.push((track, clip));
                }
                this.control
                    .set_scene_membership(scene, &parsed)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method("view_pattern", |_, this, pattern: usize| {
            this.control
                .view_pattern(pattern)
                .map_err(mlua::Error::external)
        });
        methods.add_method(
            "set_pattern_length",
            |_, this, (pattern, track, length): (usize, usize, usize)| {
                this.control
                    .set_pattern_length(pattern, track, length)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method("rotate_track", |_, this, (track, amount): (usize, i32)| {
            this.control
                .rotate_track(track, amount)
                .map_err(mlua::Error::external)
        });
        methods.add_method("execute", |_, this, command: String| {
            this.control
                .execute(&command)
                .map_err(mlua::Error::external)
        });
        methods.add_method("save_project", |_, this, path: String| {
            this.control
                .save_project(std::path::Path::new(&path))
                .map_err(mlua::Error::external)
        });
        methods.add_method("load_project", |_, this, path: String| {
            this.control
                .load_project(std::path::Path::new(&path))
                .map_err(mlua::Error::external)
        });
        methods.add_method("set_arrangement", |_, this, sections: Table| {
            let mut parsed = Vec::new();
            for item in sections.sequence_values::<Table>() {
                let item = item?;
                parsed.push((item.get::<usize>(1)?, item.get::<u32>(2)?));
            }
            this.control
                .set_arrangement(&parsed)
                .map_err(mlua::Error::external)
        });
        methods.add_method(
            "set_timeline_arrangement",
            |_, this, (name, entries, stop_step): (String, Table, Option<u64>)| {
                let mut parsed = Vec::new();
                for item in entries.sequence_values::<Table>() {
                    let item = item?;
                    parsed.push((item.get::<u64>(1)?, item.get::<usize>(2)?));
                }
                this.control
                    .set_timeline_arrangement(name, &parsed, stop_step)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method("start", |_, this, ()| {
            this.control.start();
            Ok(())
        });
        methods.add_method("stop", |_, this, ()| {
            this.control.stop();
            Ok(())
        });
        methods.add_method("restart", |_, this, ()| {
            this.control.restart();
            Ok(())
        });
        methods.add_method("event_kinds", |lua, this, ()| {
            let result = lua.create_table()?;
            for (index, name) in this.control.event_source().event_names().enumerate() {
                result.set(index + 1, name)?;
            }
            Ok(result)
        });
        methods.add_method("event_diagnostics", |lua, this, ()| {
            let diagnostics = this.control.event_source().diagnostics();
            let result = lua.create_table()?;
            result.set("publications", diagnostics.publications)?;
            result.set("insertions", diagnostics.insertions)?;
            result.set("dropped", diagnostics.dropped)?;
            Ok(result)
        });
        methods.add_method("state", |lua, this, ()| {
            let result = lua.create_table()?;
            result.set("step", this.control.current_step() + 1)?;
            result.set("pattern", this.control.active_pattern() + 1)?;
            result.set("viewed_pattern", this.control.viewed_pattern() + 1)?;
            result.set("position", this.control.position_steps())?;
            result.set("playing", this.control.playing())?;
            Ok(result)
        });
        methods.add_method("on", |lua, this, (event, callback): (String, Function)| {
            let id = this
                .subscriptions
                .connect(this.control.event_source(), &event, callback)
                .map_err(mlua::Error::external)?;
            lua.create_userdata(LuaSubscription::new(this.subscriptions.clone(), id))
        });
    }
}

const API: &str = r#"
meldritch = { _subpatches = {} }
function meldritch.graph()
  local graph = { modules = {}, instances = {}, connections = {}, normalizations = {},
    controls = {}, midi_ccs = {}, note_bindings = {}, poly_bindings = {}, external_inputs = {}, external_outputs = {},
    external_parameters = {}, screens = {}, actions = {}, midi_buttons = {}, midi_packets = {},
    live_midi_inputs = {}, live_midi_modules = {}, live_midi_connections = {}, live_midi_note_source = nil,
    performance = nil, _navigation = nil, _devices = {}, _event_handles = {}, _control_surfaces = {}, automations = {},
    apc_value_board = nil }
  function graph:devices(devices)
    assert(type(devices) == "table", "devices must be a table")
    assert(devices.audio_output == nil or
      (type(devices.audio_output) == "string" and devices.audio_output ~= ""),
      "audio_output device name must be a nonempty string")
    assert(devices.midi_input == nil or
      (type(devices.midi_input) == "string" and devices.midi_input ~= ""),
      "midi_input device name must be a nonempty string")
    assert(devices.midi_controls == nil or type(devices.midi_controls) == "table",
      "midi_controls must be a list of device names")
    for _, name in ipairs(devices.midi_controls or {}) do
      assert(type(name) == "string" and name ~= "",
        "midi_controls device names must be nonempty strings")
    end
    assert(devices.apc_mini == nil or
      (type(devices.apc_mini) == "string" and devices.apc_mini ~= ""),
      "apc_mini device name must be a nonempty string")
    for name, _ in pairs(devices) do
      assert(name == "audio_output" or name == "midi_input" or name == "midi_controls" or name == "apc_mini", "unknown device role: " .. tostring(name))
    end
    self._devices = {
      audio_output = devices.audio_output,
      midi_input = devices.midi_input,
      midi_controls = devices.midi_controls or {},
      apc_mini = devices.apc_mini,
    }
  end
  function graph:apc_value_sequencer(sequence, options)
    assert(self.apc_value_board == nil, "only one APC ValueSequencer binding is supported")
    assert(type(sequence) == "table" and sequence.slot_count == 8,
      "APC ValueSequencer requires an eight-slot sequence")
    assert(sequence._control_prefix,
      "call sequence:controls() before binding the APC ValueSequencer")
    local values, enabled = {}, {}
    for i = 1, 8 do
      values[i] = sequence._control_prefix .. "_step_" .. i
      enabled[i] = sequence._control_prefix .. "_enabled_" .. i
    end
    options = options or {}
    local binding = { values = values, enabled = enabled, grid = options.grid or {}, master = options.master }
    if options.alternate then
      local alt = options.alternate
      assert(alt.slot_count == 8 and alt._control_prefix, "alternate must be an exposed eight-slot sequence")
      assert(type(options.bank) == "string", "alternate requires a bank control")
      binding.bank = options.bank
      binding.alternate_values, binding.alternate_enabled = {}, {}
      for i = 1, 8 do
        binding.alternate_values[i] = alt._control_prefix .. "_step_" .. i
        binding.alternate_enabled[i] = alt._control_prefix .. "_enabled_" .. i
      end
    end
    self.apc_value_board = binding
  end
  function graph:control_surface(surface)
    assert(type(surface) == "table", "control surface must be a table")
    table.insert(self._control_surfaces, surface)
    return surface
  end
  function graph:module(id, kind, values, runtime)
    assert(type(id) == "string" and type(kind) == "string", "module ID and type must be strings")
    local spec = meldritch._contract(kind)
    assert(spec, "unknown module type: " .. kind)
    local handle = { id = id }
    for _, name in ipairs(spec.inputs) do
      handle[name] = { module = id, port = name, direction = "input" }
    end
    for _, name in ipairs(spec.outputs) do
      handle[name] = { module = id, port = name, direction = "output" }
    end
    table.insert(self.modules, { id = id, kind = kind, values = values or {}, runtime = runtime })
    return handle
  end
  -- Shared instrument affordances: the script declares targets, not widget mechanics.
  function graph:step_articulation(spec)
    local gate = self:module(spec.id, "step_gate", {fraction = spec.fraction or 0.8})
    self:connect(spec.clock.out, gate.trigger)
    self:connect(spec.clock.period, gate.period)
    self:control(spec.id, gate, "fraction", {min = 0.01, max = 0.99, label = "Gate length"})
    if spec.screen then spec.screen:control("Gate length", spec.id) end
    return gate.out
  end
  -- A preset browser is a surface affordance over the same selector control.
  -- 29 sounds per XL page, with previous/next/back navigation.
  function meldritch.preset_pages(spec)
    local entries = assert(spec.entries, "preset pages require catalog entries")
    local selected = {}
    for _, entry in ipairs(entries) do
      if not spec.accept or spec.accept(entry) then selected[#selected+1] = entry end
    end
    assert(#selected > 0, "preset page selection is empty")
    local pages = {}
    local count = math.ceil(#selected / 29)
    local function page_id(n) return spec.id .. "_" .. n end
    for page = 1, count do
      local buttons = {}
      for index = 1, 29 do
        local entry = selected[(page-1)*29+index]
        if not entry then break end
        local name = entry.name:gsub("^%u%u%s*%-%s*", "")
        local lines, line = {}, ""
        for word in name:gmatch("%S+") do
          if #line > 0 and #line + #word + 1 > 10 then
            lines[#lines+1], line = line, ""
          end
          if #line > 0 then line = line .. " " end
          line = line .. word
        end
        if #line > 0 then lines[#lines+1] = line end
        buttons[#buttons+1] = {
          id=page_id(page) .. "_preset_" .. entry.index, index=index-1,
          label=table.concat(lines, "\n"), color=spec.color or {25,45,85},
          active_color={0,125,60}, press={control=spec.control, value=entry.index},
        }
      end
      if page > 1 then buttons[#buttons+1] = {id=page_id(page).."_prev",index=29,label="<",press={page=page_id(page-1)}} end
      if page < count then buttons[#buttons+1] = {id=page_id(page).."_next",index=30,label=">",press={page=page_id(page+1)}} end
      buttons[#buttons+1] = {id=page_id(page).."_back",index=31,label="BACK",icon="back",press={page=spec.back}}
      pages[#pages+1] = {id=page_id(page),buttons=buttons}
    end
    return pages
  end
  function graph:vst3_parameter_screen(screen, module, runtime, predicate)
    local count = 0
    for _, info in ipairs(runtime:parameters()) do
      if info.automatable and not info.read_only and predicate(info) then
        local id = module.id .. "_param_" .. info.id
        self:control(id, module, info.key, {min=0, max=1, label=info.name})
        screen:control(info.name, id)
        count = count + 1
        if count == 48 then break end
      end
    end
    if count == 0 then screen:label("No matching writable plugin parameters reported") end
    return count
  end
  function graph:connect(source, destination)
    assert(type(source) == "table" and source.direction == "output", "source must be an output port")
    assert(type(destination) == "table" and destination.direction == "input", "destination must be an input port")
    table.insert(self.connections, { from = source, to = destination })
  end
  function graph:normalize(source, destination)
    assert(type(source) == "table" and source.direction == "output", "source must be an output port")
    assert(type(destination) == "table" and destination.direction == "input", "destination must be an input port")
    table.insert(self.normalizations, { from = source, to = destination })
  end
  function graph:input(name, destination, ...)
    assert(self.is_subpatch, "external ports belong to subpatch definitions")
    assert(type(name) == "string", "external input name must be a string")
    assert(type(destination) == "table" and destination.direction == "input", "external input must target an input port")
    local destinations = { destination, ... }
    for i = 1, 1 + select('#', ...) do
      local target = destinations[i]
      assert(type(target) == "table" and target.direction == "input", "external input must target input ports")
    end
    table.insert(self.external_inputs, { name = name, destinations = destinations })
  end
  function graph:output(name, source)
    assert(self.is_subpatch, "external ports belong to subpatch definitions")
    assert(type(name) == "string", "external output name must be a string")
    assert(type(source) == "table" and source.direction == "output", "external output must target an output port")
    table.insert(self.external_outputs, { name = name, endpoint = source })
  end
  function graph:parameter(name, module, parameter)
    assert(self.is_subpatch, "external parameters belong to subpatch definitions")
    assert(type(name) == "string", "external parameter name must be a string")
    assert(type(module) == "table" and type(module.id) == "string", "external parameter target must be a module or instance")
    assert(type(parameter) == "string", "external parameter target name must be a string")
    table.insert(self.external_parameters, { name = name, module = module.id, parameter = parameter })
  end
  function graph:instance(id, definition, values)
    assert(type(id) == "string", "instance ID must be a string")
    assert(type(definition) == "table" and definition.is_subpatch and
      meldritch._subpatches[definition.name] == definition, "instance requires a registered subpatch")
    local handle = { id = id }
    for _, port in ipairs(definition.external_inputs) do
      handle[port.name] = { module = id, port = port.name, direction = "input" }
    end
    for _, port in ipairs(definition.external_outputs) do
      handle[port.name] = { module = id, port = port.name, direction = "output" }
    end
    assert(values == nil or type(values) == "table", "instance values must be a table")
    table.insert(self.instances, { id = id, definition = definition.name, values = values or {} })
    return handle
  end
  function graph:value_sequencer(spec)
    return meldritch.value_sequencer(self, spec)
  end
  -- Adapter helpers are composition sugar for ordinary contract-declared modules.
  -- Neither the source component nor its consumer needs to know how a pitch is represented.
  for _, kind in ipairs({
    "as_note128", "as_frequency_hz",
    "note128_to_midi", "midi_to_note128", "note128_to_hz", "hz_to_note128"
  }) do
    graph[kind] = function(self, id, source)
      local adapter = self:module(id, kind)
      self:connect(source, adapter.input)
      return adapter.out
    end
  end
  function graph:control(id, module, parameter, range)
    assert(type(id) == "string", "control ID must be a string")
    assert(type(module) == "table" and type(module.id) == "string", "control target must be a module")
    assert(type(parameter) == "string", "control parameter must be a string")
    assert(type(range) == "table", "control range must be a table")
    table.insert(self.controls, { id = id, label = range.label or id, module = module.id, parameter = parameter,
      min = range.min, max = range.max, scale = range.scale })
  end
  function graph:midi_cc(control_id, channel, number)
    assert(type(control_id) == "string", "MIDI target must be a control ID")
    table.insert(self.midi_ccs, { control_id = control_id, channel = channel, number = number })
  end
  function graph:midi_notes(channel, pitch_control_id, gate_control_id, velocity_control_id)
    assert(type(pitch_control_id) == "string" and type(gate_control_id) == "string",
      "MIDI note targets must be control IDs")
    assert(velocity_control_id == nil or type(velocity_control_id) == "string",
      "MIDI velocity target must be a control ID")
    table.insert(self.note_bindings, { channel = channel,
      pitch_control_id = pitch_control_id, gate_control_id = gate_control_id,
      velocity_control_id = velocity_control_id })
  end
  function graph:midi_poly(channel, voices, overflow)
    assert(type(voices) == "table", "MIDI poly voices must be a table")
    table.insert(self.poly_bindings, { channel = channel, voices = voices, overflow = overflow })
  end
  function graph:screen(id, title)
    assert(type(id) == "string" and type(title) == "string", "screen ID and title must be strings")
    local screen = { id = id, title = title, widgets = {}, instructions = {}, subscriptions = {},
      mount_callback = nil, unmount_callback = nil }
    function screen:instruction(text)
      assert(type(text) == "string", "instruction text must be a string")
      table.insert(self.instructions, text)
    end
    function screen:label(text)
      assert(type(text) == "string", "label text must be a string")
      table.insert(self.widgets, { kind = "label", text = text })
    end
    function screen:control(label, control_id)
      assert(type(label) == "string" and type(control_id) == "string", "control widget needs a label and control ID")
      table.insert(self.widgets, { kind = "control", label = label, control_id = control_id })
    end
    function screen:link(label, screen_id)
      assert(type(label) == "string" and type(screen_id) == "string", "link widget needs a label and screen ID")
      table.insert(self.widgets, { kind = "link", label = label, screen_id = screen_id })
    end
    function screen:button(label, control_id, value)
      assert(type(label) == "string" and type(control_id) == "string" and type(value) == "number",
        "button widget needs a label, control ID, and numeric value")
      table.insert(self.widgets, { kind = "button", label = label, control_id = control_id, value = value })
    end
    function screen:value_sequencer(sequence)
      assert(type(sequence) == "table" and sequence.slot_count == 8,
        "ValueSequencer TUI requires an eight-slot sequence")
      assert(sequence._control_prefix,
        "call sequence:controls() before constructing the ValueSequencer TUI")
      local values, enabled = {}, {}
      for i = 1, 8 do
        values[i] = sequence._control_prefix .. "_step_" .. i
        enabled[i] = sequence._control_prefix .. "_enabled_" .. i
      end
      table.insert(self.widgets, {
        kind = "value_sequencer", values = values, enabled = enabled,
        length = sequence._control_prefix .. "_length",
        looped = sequence._control_prefix .. "_looped",
      })
    end
    function screen:drum_grid(lanes)
      local rows = {}
      for _, lane in ipairs(lanes) do
        local seq = lane.sequence
        assert(seq._control_prefix, "drum grid requires exposed sequence controls")
        local ids = {}
        for i = 1, seq.slot_count do ids[i] = seq._control_prefix .. "_step_" .. i end
        rows[#rows+1] = {label = lane.label, controls = ids}
      end
      table.insert(self.widgets, {kind = "drum_grid", lanes = rows})
    end
    function screen:choice(label, control_id, choices)
      table.insert(self.widgets, {kind = "choice", label = label, control_id = control_id, choices = choices})
    end
    function screen:clock_divider(label, control_id)
      local choices = {}
      for _, divisor in ipairs({1,2,3,4,6,8,12,16}) do
        choices[#choices+1] = {label = "/" .. divisor, value = divisor}
      end
      self:choice(label, control_id, choices)
    end
    function screen:performance_controls()
      table.insert(self.widgets, { kind = "performance_controls" })
    end
    function screen:control_focus()
      table.insert(self.widgets, { kind = "control_focus" })
    end
    function screen:performance_status()
      table.insert(self.widgets, { kind = "performance_status" })
    end
    function screen:arrangement_status()
      table.insert(self.widgets, { kind = "arrangement_status" })
    end
    function screen:pattern_grid()
      table.insert(self.widgets, { kind = "pattern_grid" })
    end
    function screen:transport_status()
      table.insert(self.widgets, { kind = "transport_status" })
    end
    function screen:performance_surface(spec)
      assert(type(spec) == "table" and type(spec.title) == "string" and type(spec.tracks) == "table",
        "performance surface requires title and tracks")
      table.insert(self.widgets, { kind = "performance_surface", title = spec.title,
        theme = spec.theme or "lospec500", tracks = spec.tracks, events = spec.events })
    end
    function screen:event_activity(label, events)
      assert(type(label) == "string", "event activity requires a label")
      table.insert(self.widgets, { kind = "event_activity", label = label, events = events })
    end
    function screen:on(source, event, callback)
      assert(type(source) == "table" and source._native, "screen event source must be a sequencer")
      assert(type(event) == "string" and type(callback) == "function",
        "screen subscription requires an event name and callback")
      table.insert(self.subscriptions, { native = source._native, event = event, callback = callback })
    end
    function screen:on_mount(callback)
      assert(type(callback) == "function" and self.mount_callback == nil,
        "screen accepts one mount callback")
      self.mount_callback = callback
    end
    function screen:on_unmount(callback)
      assert(type(callback) == "function" and self.unmount_callback == nil,
        "screen accepts one unmount callback")
      self.unmount_callback = callback
    end
    table.insert(self.screens, screen)
    return screen
  end
  function graph:navigation(spec)
    assert(self._navigation == nil, "navigation may be declared only once")
    assert(type(spec) == "table" and type(spec.initial) == "string",
      "navigation requires an initial screen")
    assert(type(spec.events) == "table", "navigation requires events")
    local navigation = { initial = spec.initial, events = spec.events, bindings = {} }
    function navigation:bind(key, event)
      assert(type(key) == "string" and type(event) == "string",
        "navigation binding requires key and event names")
      table.insert(self.bindings, { key = key, event = event })
    end
    self._navigation = navigation
    return navigation
  end
  return graph
end
function meldritch.subpatch(name)
  assert(type(name) == "string" and name ~= "", "subpatch name must be a nonempty string")
  assert(not meldritch._subpatches[name], "duplicate subpatch definition: " .. name)
  local graph = meldritch.graph()
  graph.name = name
  graph.is_subpatch = true
  meldritch._subpatches[name] = graph
  return graph
end

-- ValueSequencer is an ordinary subpatch composition. No specialized Rust
-- sequencer processor or UI widget is involved. Slots remain independent
-- constant components and can be exposed as generic controls if desired.
local value_sequencer_serial = 0
function meldritch.value_sequencer(scope, spec)
  assert(type(scope) == "table" and type(scope.instance) == "function",
    "value_sequencer requires a graph or Board")
  assert(type(spec) == "table", "value_sequencer requires a specification")
  assert(type(spec.id) == "string" and spec.id ~= "", "value_sequencer requires a nonempty id")
  for key in pairs(spec) do
    assert(key == "id" or key == "slots" or key == "looped" or key == "values",
      "unknown value_sequencer option: " .. tostring(key))
  end
  local values = spec.values
  assert(values == nil or type(values) == "table", "values must be a sequence")
  if values ~= nil then
    for key in pairs(values) do
      assert(type(key) == "number" and key % 1 == 0 and key >= 1 and key <= #values,
        "values must be a dense sequence")
    end
  end
  local slots = spec.slots or (values and #values) or 8
  assert(type(slots) == "number" and slots % 1 == 0 and slots >= 1 and slots <= 256,
    "slots must be an integer in 1..256")
  assert(values == nil or #values == slots, "values length must match slots")
  assert(spec.looped == nil or type(spec.looped) == "boolean", "looped must be boolean")
  local looped = spec.looped ~= false
  for index = 1, slots do
    local value = values and values[index] or 0.0
    assert(type(value) == "number" and value == value and value >= 0.0 and value <= 1.0,
      "slot " .. index .. " must be a finite normalized value in 0..1")
  end

  value_sequencer_serial = value_sequencer_serial + 1
  local board = meldritch.subpatch("__value_sequencer_" .. value_sequencer_serial)
  local counter = board:module("counter", "counter")
  local length = board:module("length", "constant", {value = slots})
  local loop = board:module("looped", "constant", {value = looped and 1 or 0})
  board:normalize(length.out, counter.length)
  board:normalize(loop.out, counter.looped)
  board:input("advance", counter.advance)
  board:input("reset", counter.reset)
  board:input("length", counter.length)
  board:input("looped", counter.looped)
  board:parameter("length", length, "value")
  board:parameter("looped", loop, "value")
  board:output("index", counter.index)
  board:output("position", counter.position)

  local selected
  local selected_enabled
  for index = 1, slots do
    local value = board:module("slot_" .. index, "constant",
      {value = values and values[index] or 0.0})
    board:parameter("slot_" .. index, value, "value")
    local enabled = board:module("enabled_" .. index, "constant", {value = 1.0})
    board:parameter("enabled_" .. index, enabled, "value")
    if selected == nil then
      selected = value.out
      selected_enabled = enabled.out
    else
      local selector = board:module("select_" .. index, "switch",
        {threshold = index - 1.5})
      board:connect(selected, selector.left)
      board:connect(value.out, selector.right)
      board:connect(counter.index, selector.select)
      selected = selector.out
      local gate_selector = board:module("enabled_select_" .. index, "switch",
        {threshold = index - 1.5})
      board:connect(selected_enabled, gate_selector.left)
      board:connect(enabled.out, gate_selector.right)
      board:connect(counter.index, gate_selector.select)
      selected_enabled = gate_selector.out
    end
  end
  board:output("value", selected)
  board:output("enabled", selected_enabled)
  local instance = scope:instance(spec.id, board)
  instance.slot_count = slots

  -- UI affordances are optional. They bind to the independent value sources;
  -- the Board itself neither owns nor implements a fader.
  function instance:controls(prefix)
    assert(not scope.is_subpatch, "controls belong to the parent graph")
    prefix = prefix or self.id
    assert(type(prefix) == "string" and prefix ~= "", "control prefix must be nonempty")
    assert(self._control_prefix == nil, "ValueSequencer controls already registered")
    self._control_prefix = prefix
    for i = 1, slots do
      scope:control(prefix .. "_step_" .. i, self, "slot_" .. i,
        {min = 0, max = 1, label = "Step " .. i})
      scope:control(prefix .. "_enabled_" .. i, self, "enabled_" .. i,
        {min = 0, max = 1, label = "Enable " .. i})
    end
    if slots > 1 then
      scope:control(prefix .. "_length", self, "length",
        {min = 1, max = slots, label = "Active slots"})
    end
    scope:control(prefix .. "_looped", self, "looped",
      {min = 0, max = 1, label = "Loop"})
    return self
  end
  return instance
end

local instrument_serial = 0

local function parameter(module, name)
  return { module = module.id, parameter = name, direction = "parameter" }
end

local function copy_values(values, names)
  local copied = {}
  values = values or {}
  for _, name in ipairs(names) do
    if values[name] ~= nil then copied[name] = values[name] end
  end
  return copied
end

local function decorate_scope(facade, scope, prefix)
  facade._scope = scope
  facade._counts = {}
  function facade:devices(devices)
    scope:devices(devices)
  end
  function facade:control_surface(surface)
    return scope:control_surface(surface)
  end
  function facade:_id(kind)
    self._counts[kind] = (self._counts[kind] or 0) + 1
    return kind .. "_" .. self._counts[kind]
  end
  local function modulatable(handle, destinations)
    handle._modulation = destinations
    function handle:modulate(name, source, options)
      options = options or {}
      local destination = assert(self._modulation[name], "parameter is not signal-modulatable: " .. tostring(name))
      if source.direction ~= "output" then source = assert(source.out, "modulation source must be a module or output") end
      local scale = scope:module(facade:_id("modulation"), "affine", {
        scale = options.depth or 1.0, offset = 0.0,
      })
      scope:connect(source, scale.input)
      scope:connect(scale.out, destination)
      return scale
    end
    return handle
  end
  function facade:oscillator(values)
    values = values or {}
    local waveform = values.waveform or "sine"
    local kinds = { sine = "oscillator_sine", saw = "saw", triangle = "triangle", square = "square", pulse = "pulse" }
    local kind = assert(kinds[waveform], "oscillator waveform must be sine, saw, triangle, square, or pulse")
    local authored = copy_values(values, { "frequency" })
    if waveform == "pulse" and values.pulse_width ~= nil then authored.pulse_width = values.pulse_width end
    local handle = scope:module(self:_id("oscillator"), kind, authored)
    handle.frequency = parameter(handle, "frequency")
    if waveform == "pulse" then handle.pulse_width = parameter(handle, "pulse_width") end
    return modulatable(handle, { frequency = handle.fm, pulse_width = handle.pwm })
  end
  function facade:lfo(values)
    values = values or {}
    assert((values.waveform or "sine") == "sine", "LFO currently supports the sine waveform")
    local handle = scope:module(self:_id("lfo"), "oscillator_sine", copy_values(values, { "frequency" }))
    handle.frequency = parameter(handle, "frequency")
    return modulatable(handle, { frequency = handle.fm })
  end
  function facade:noise(values)
    local handle = scope:module(self:_id("noise"), "noise", copy_values(values, { "amplitude" }))
    handle.amplitude = parameter(handle, "amplitude")
    return handle
  end
  function facade:lowpass(values)
    local handle = scope:module(self:_id("lowpass"), "lowpass", copy_values(values, { "cutoff", "resonance" }))
    handle.cutoff = parameter(handle, "cutoff")
    handle.resonance = parameter(handle, "resonance")
    return handle
  end
  function facade:svf(values)
    local handle = scope:module(self:_id("svf"), "svf", copy_values(values, { "cutoff", "resonance" }))
    handle.cutoff = parameter(handle, "cutoff")
    handle.resonance = parameter(handle, "resonance")
    handle.out = handle.lowpass
    return modulatable(handle, { cutoff = handle.cutoff_mod, resonance = handle.resonance_mod })
  end
  function facade:drive(values)
    local handle = scope:module(self:_id("drive"), "drive", copy_values(values, { "amount", "output_gain" }))
    handle.amount = parameter(handle, "amount")
    handle.output_gain = parameter(handle, "output_gain")
    return handle
  end
  function facade:ducker(values)
    local handle = scope:module(self:_id("ducker"), "ducker", copy_values(values,
      { "threshold", "depth", "attack", "release" }))
    handle.threshold = parameter(handle, "threshold")
    handle.depth = parameter(handle, "depth")
    handle.attack = parameter(handle, "attack")
    handle.release = parameter(handle, "release")
    return handle
  end
  function facade:delay(values)
    local handle = scope:module(self:_id("delay"), "delay", copy_values(values, { "time", "feedback", "mix" }))
    handle.time = parameter(handle, "time")
    handle.feedback = parameter(handle, "feedback")
    handle.mix = parameter(handle, "mix")
    return modulatable(handle, { time = handle.time_mod, feedback = handle.feedback_mod, mix = handle.mix_mod })
  end
  function facade:stereo_delay(values)
    local handle = scope:module(self:_id("stereo_delay"), "stereo_delay", copy_values(values,
      { "left_beats", "right_beats", "feedback", "crossfeed", "mix", "filter_cutoff", "feedback_drive" }))
    handle.input = { left = handle.input_left, right = handle.input_right, direction = "stereo_input" }
    handle.out = { left = handle.left, right = handle.right, direction = "stereo_output" }
    handle.left_beats = parameter(handle, "left_beats")
    handle.right_beats = parameter(handle, "right_beats")
    handle.feedback = parameter(handle, "feedback")
    handle.crossfeed = parameter(handle, "crossfeed")
    handle.mix = parameter(handle, "mix")
    handle.filter_cutoff = parameter(handle, "filter_cutoff")
    handle.feedback_drive = parameter(handle, "feedback_drive")
    return modulatable(handle, {
      left_time = handle.left_time_mod, right_time = handle.right_time_mod,
      feedback = handle.feedback_mod, mix = handle.mix_mod,
      filter_cutoff = handle.filter_mod,
    })
  end
  function facade:stereo_compressor(values)
    local handle = scope:module(self:_id("stereo_compressor"), "stereo_compressor", copy_values(values,
      { "threshold", "ratio", "attack", "release", "knee", "makeup_gain", "bypass" }))
    handle.input = { left = handle.input_left, right = handle.input_right, direction = "stereo_input" }
    handle.out = { left = handle.left, right = handle.right, direction = "stereo_output" }
    handle.threshold = parameter(handle, "threshold"); handle.ratio = parameter(handle, "ratio")
    handle.attack = parameter(handle, "attack"); handle.release = parameter(handle, "release")
    handle.knee = parameter(handle, "knee"); handle.makeup_gain = parameter(handle, "makeup_gain")
    handle.bypass = parameter(handle, "bypass")
    return handle
  end
  function facade:envelope_follower(values)
    local handle = scope:module(self:_id("envelope_follower"), "envelope_follower", copy_values(values, { "attack", "release" }))
    handle.attack = parameter(handle, "attack")
    handle.release = parameter(handle, "release")
    return handle
  end
  function facade:compressor(values)
    local handle = scope:module(self:_id("compressor"), "compressor", copy_values(values,
      { "threshold", "ratio", "attack", "release", "makeup_gain" }))
    handle.threshold = parameter(handle, "threshold")
    handle.ratio = parameter(handle, "ratio")
    handle.attack = parameter(handle, "attack")
    handle.release = parameter(handle, "release")
    handle.makeup_gain = parameter(handle, "makeup_gain")
    return handle
  end
  function facade:plaits(values)
    values = values or {}
    local runtime = meldritch._plaits_model(values.model or "fm")
    local handle = scope:module(self:_id("plaits"), "plaits", copy_values(values,
      { "frequency", "harmonics", "timbre", "morph" }), runtime)
    handle.frequency = parameter(handle, "frequency")
    handle.harmonics = parameter(handle, "harmonics")
    handle.timbre = parameter(handle, "timbre")
    handle.morph = parameter(handle, "morph")
    handle.out = handle.main
    return modulatable(handle, {
      frequency = handle.pitch, harmonics = handle.harmonics_mod,
      timbre = handle.timbre_mod, morph = handle.morph_mod,
    })
  end
  function facade:vst3(values)
    assert(type(values) == "table" and type(values.plugin) == "string",
      "vst3 requires plugin = stable class ID or unique display name")
    if values.patch_bank ~= nil then
      local patches = meldritch._vst3_patch_bank(values)
      assert(#patches >= 2, "VST3 patch bank requires at least two patches")
      local bank = { instances = {}, patch_ids = {}, patch_names = {}, preset_names = {} }
      local initial = values.initial_patch or patches[1].id
      local initial_index = nil
      for index, patch in ipairs(patches) do
        if patch.id == initial or patch.name == initial then initial_index = index end
      end
      assert(initial_index ~= nil, "initial VST3 patch is unavailable: " .. tostring(initial))
      local selector = self:constant { value = initial_index - 1 }
      bank.preset = selector.value
      bank.current_patch = patches[initial_index].id
      for index, patch in ipairs(patches) do
        local instance_id = index == 1 and (values.id or "vst3_patch_bank")
          or (values.id or "vst3_patch_bank") .. "__" .. patch.id
        local instance = self:vst3 { plugin = values.plugin, paths = values.paths,
          id = instance_id, state_file = patch.file,
          midi_channels = values.midi_channels, patch_index = index - 1 }
        scope:connect(selector.out, instance.patch_selector)
        bank.instances[index] = instance
        bank.patch_ids[index] = patch.id
        bank.patch_names[index] = patch.name
        bank.preset_names[index] = patch.name
      end
      local left, right = bank.instances[1].left, bank.instances[1].right
      for index = 2, #bank.instances do
        local left_switch = self:switch { threshold = index - 1.5 }
        local right_switch = self:switch { threshold = index - 1.5 }
        scope:connect(left, left_switch.left); scope:connect(bank.instances[index].left, left_switch.right)
        scope:connect(right, right_switch.left); scope:connect(bank.instances[index].right, right_switch.right)
        scope:connect(selector.out, left_switch.select); scope:connect(selector.out, right_switch.select)
        left, right = left_switch.out, right_switch.out
      end
      bank.left, bank.right = left, right
      bank.out = { left = left, right = right, direction = "stereo_output" }
      function bank:available_patches()
        local result = {}
        for index, id in ipairs(self.patch_ids) do result[index] = {id=id,name=self.patch_names[index]} end
        return result
      end
      function bank:load_patch(id)
        for index, candidate in ipairs(self.patch_ids) do
          if candidate == id or self.patch_names[index] == id then
            local found = false
            for _, module in ipairs(scope.modules) do
              if module.id == selector.id then
                module.values.value = index - 1
                found = true
                break
              end
            end
            assert(found, "VST3 patch selector module is unavailable")
            initial_index = index
            self.current_patch = candidate
            return self
          end
        end
        error("VST3 patch is unavailable: " .. tostring(id))
      end
      function bank:connect_track(track, sequence)
        for _, instance in ipairs(self.instances) do instance:connect_track(track, sequence) end
        return self
      end
      function bank:parameter_targets(id)
        local first, rest = self.instances[1]:parameter(id), {}
        for index = 2, #self.instances do rest[#rest + 1] = self.instances[index]:parameter(id) end
        return first, rest
      end
      return bank
    end
    local runtime = meldritch._vst3(values)
    local handle = scope:module(values.id or self:_id("vst3"), "vst3", {}, runtime)
    handle._midi_channels = values.midi_channels or {1,2,3,4,5,6,7,8}
    handle.out = { left = handle.left, right = handle.right, direction = "stereo_output" }
    handle.preset_catalog = runtime:preset_catalog()
    if handle.preset_catalog ~= nil then
      handle.preset_count = runtime:preset_count()
      local selector = self:constant { value = runtime:preset_initial() }
      scope:connect(selector.out, handle.patch_selector)
      handle.preset = selector.value
    end
    function handle:open_editor() runtime:open_editor(); return self end
    handle.parameters = {}
    for _, info in ipairs(runtime:parameters()) do
      if info.automatable and not info.read_only then
        handle.parameters[info.id] = parameter(handle, info.key)
      end
    end
    function handle:set_parameter(id, value)
      runtime:set_parameter(id, value)
      return self
    end
    function handle:load_state(bytes)
      runtime:load_state(bytes)
      return self
    end
    function handle:parameter_info() return runtime:parameters() end
    function handle:descriptor() return runtime:descriptor() end
    function handle:parameter(id)
      if type(id) == "number" then
        return assert(self.parameters[id], "unknown or non-automatable VST3 parameter ID: " .. tostring(id))
      end
      assert(type(id) == "string" and id ~= "", "VST3 parameter requires a numeric ID or exact name")
      local match = nil
      for _, info in ipairs(runtime:parameters()) do
        if info.name == id then
          assert(match == nil, "ambiguous VST3 parameter name: " .. id)
          match = self.parameters[info.id]
        end
      end
      return assert(match, "unknown or non-automatable VST3 parameter name: " .. id)
    end
    function handle:connect_track(track, sequence)
      assert(type(track) == "table" and type(track.voices) == "table",
        "VST3 connect_track requires a logical note track")
      sequence = sequence or track._sequence
      for lane, voice in ipairs(track.voices) do
        local suffix = lane == 1 and "" or "_" .. lane
        scope:connect(voice.pitch, self["pitch" .. suffix])
        scope:connect(voice.gate, self["gate" .. suffix])
        scope:connect(voice.velocity, self["velocity" .. suffix])
      end
      scope:connect(sequence.tempo, self.tempo)
      return self
    end
    function handle:connect_drum_kit(kit)
      assert(type(kit) == "table" and type(kit.voices) == "table" and #kit.voices <= 8,
        "VST3 drum kit requires at most eight voices")
      for lane, voice in ipairs(kit.voices) do
        assert(voice.channel == self._midi_channels[lane],
          "drum voice channel must match the VST3 midi_channels entry for its lane")
        local suffix = lane == 1 and "" or "_" .. lane
        scope:connect(voice.track.pitch, self["pitch" .. suffix])
        scope:connect(voice.track.gate, self["gate" .. suffix])
        scope:connect(voice.track.velocity, self["velocity" .. suffix])
      end
      scope:connect(kit._sequence.tempo, self.tempo)
      return self
    end
    return handle
  end
  function facade:vst3_effect(values)
    assert(type(values) == "table" and type(values.plugin) == "string",
      "vst3_effect requires plugin = stable class ID or unique display name")
    local runtime = meldritch._vst3(values)
    assert(not runtime:descriptor().instrument, "vst3_effect requires an audio-effect class")
    local handle = scope:module(values.id or self:_id("vst3_effect"), "vst3_effect", {}, runtime)
    handle.input = { left=handle.input_left, right=handle.input_right, direction="stereo_input" }
    handle.out = { left=handle.left, right=handle.right, direction="stereo_output" }
    handle.parameters = {}
    for _, info in ipairs(runtime:parameters()) do
      if info.automatable and not info.read_only then
        handle.parameters[info.id] = parameter(handle, info.key)
      end
    end
    function handle:set_parameter(id, value)
      runtime:set_parameter(id, value)
      return self
    end
    function handle:load_state(bytes)
      runtime:load_state(bytes)
      return self
    end
    function handle:parameter_info() return runtime:parameters() end
    function handle:descriptor() return runtime:descriptor() end
    function handle:parameter(id)
      if type(id) == "number" then
        return assert(self.parameters[id], "unknown or non-automatable VST3 parameter ID: " .. tostring(id))
      end
      assert(type(id) == "string" and id ~= "", "VST3 parameter requires a numeric ID or exact name")
      local match = nil
      for _, info in ipairs(runtime:parameters()) do
        if info.name == id then
          assert(match == nil, "ambiguous VST3 parameter name: " .. id)
          match = self.parameters[info.id]
        end
      end
      return assert(match, "unknown or non-automatable VST3 parameter name: " .. id)
    end
    return handle
  end
  function facade:adsr(values)
    local handle = scope:module(self:_id("adsr"), "adsr", copy_values(values,
      { "attack", "decay", "sustain", "release" }))
    handle.attack = parameter(handle, "attack")
    handle.decay = parameter(handle, "decay")
    handle.sustain = parameter(handle, "sustain")
    handle.release = parameter(handle, "release")
    return handle
  end
  function facade:vca(values)
    assert(values == nil or next(values) == nil, "VCA has no authored values")
    return scope:module(self:_id("vca"), "vca")
  end
  function facade:constant(values)
    local handle = scope:module(self:_id("constant"), "constant", copy_values(values, { "value" }))
    handle.value = parameter(handle, "value")
    return handle
  end
  function facade:switch(values)
    values = values or {}
    local handle = scope:module(self:_id("switch"), "switch", { threshold = values.threshold or 0.5 })
    handle.threshold = parameter(handle, "threshold")
    return handle
  end
  function facade:vst3_bank(values)
    assert(type(values) == "table" and type(values.plugin) == "string"
      and type(values.presets) == "table" and #values.presets >= 2,
      "vst3_bank requires plugin and at least two performance presets")
    local bank = { instances = {}, preset_names = {} }
    local selector = self:constant { value = values.initial or 0 }
    bank.preset = selector.value
    for index, preset in ipairs(values.presets) do
      assert(type(preset.name) == "string" and preset.name ~= "" and type(preset.parameters) == "table",
        "each VST3 performance preset requires a name and parameter table")
      local instance = self:vst3 { plugin = values.plugin, paths = values.paths,
        id = (values.id or "vst3_bank") .. "_" .. index, midi_channels = values.midi_channels }
      for id, value in pairs(preset.parameters) do instance:set_parameter(id, value) end
      bank.instances[index] = instance
      bank.preset_names[index] = preset.name
    end
    local left, right = bank.instances[1].left, bank.instances[1].right
    for index = 2, #bank.instances do
      local left_switch = self:switch { threshold = index - 1.5 }
      local right_switch = self:switch { threshold = index - 1.5 }
      scope:connect(left, left_switch.left); scope:connect(bank.instances[index].left, left_switch.right)
      scope:connect(right, right_switch.left); scope:connect(bank.instances[index].right, right_switch.right)
      scope:connect(selector.out, left_switch.select); scope:connect(selector.out, right_switch.select)
      left, right = left_switch.out, right_switch.out
    end
    bank.out = { left = left, right = right, direction = "stereo_output" }
    bank.left, bank.right = left, right
    function bank:connect_track(track, sequence)
      for _, instance in ipairs(self.instances) do instance:connect_track(track, sequence) end
      return self
    end
    function bank:connect_drum_kit(kit)
      for _, instance in ipairs(self.instances) do instance:connect_drum_kit(kit) end
      return self
    end
    function bank:parameter_targets(id)
      local first, rest = self.instances[1]:parameter(id), {}
      for index = 2, #self.instances do rest[#rest + 1] = self.instances[index]:parameter(id) end
      return first, rest
    end
    return bank
  end
  function facade:vst3_managed_bank(values)
    assert(type(values) == "table" and type(values.plugin) == "string"
      and type(values.presets) == "table" and #values.presets >= 2,
      "vst3_managed_bank requires plugin and at least two parameter presets")
    local handle = self:vst3 {plugin=values.plugin,paths=values.paths,id=values.id,
      midi_channels=values.midi_channels,parameter_presets=values.presets,
      initial_preset=values.initial_preset,preset_bank=values.preset_bank,
      preset_category=values.preset_category}
    handle.preset_names={}
    for index,preset in ipairs(values.presets) do handle.preset_names[index]=preset.name end
    handle.instances={handle}
    return handle
  end
  function facade:multiply(values)
    assert(values == nil or next(values) == nil, "multiply has no authored values")
    local handle = scope:module(self:_id("multiply"), "multiply")
    handle.a = handle.left
    handle.b = handle.right
    return handle
  end
  function facade:affine(values)
    local handle = scope:module(self:_id("affine"), "affine", copy_values(values, { "scale", "offset" }))
    handle.scale = parameter(handle, "scale"); handle.offset = parameter(handle, "offset")
    return handle
  end
  function facade:gain(values)
    local handle=scope:module(self:_id("gain"),"gain",copy_values(values,{"gain"}))
    handle.gain=parameter(handle,"gain");return handle
  end
  function facade:mute(values)
    local handle=scope:module(self:_id("mute"),"mute",copy_values(values,{"muted"}))
    handle.muted=parameter(handle,"muted");return handle
  end
  function facade:mixer(values)
    values = values or {}
    if values.inputs == 8 then
      local handle = scope:module(self:_id("mixer"), "stereo_mixer8", { headroom = values.headroom or 0.25 })
      handle.headroom = parameter(handle, "headroom")
      handle.input = {}
      for i = 1, 8 do handle.input[i] = { left = handle["left_" .. i], right = handle["right_" .. i], direction = "stereo_input" } end
      return handle
    end
    assert(values.inputs == 2, "mixer requires two mono or eight stereo inputs")
    local handle = scope:module(self:_id("mixer"), "mixer2")
    handle.input = { handle.input_1, handle.input_2 }
    return handle
  end
  function facade:sample_player(values)
    assert(type(values) == "table" and values.sample ~= nil, "sample_player requires a prepared sample")
    local handle = scope:module(self:_id("sample_player"), "sample_player", {
      gain = values.gain or 1.0,
      start = values.start or 0.0,
      finish = values.finish or 1.0,
      rate = values.rate or 1.0,
    }, values.sample)
    handle.gain = parameter(handle, "gain")
    handle.start = parameter(handle, "start")
    handle.finish = parameter(handle, "finish")
    handle.rate = parameter(handle, "rate")
    handle.out = { left = handle.left, right = handle.right, direction = "stereo_output" }
    return handle
  end
  function facade:sequencer(values)
    assert(type(values) == "table", "sequencer requires settings")
    values.steps=values.steps or 128
    local native = meldritch._sequencer(self.name or prefix, values.bpm, values.steps, values.steps_per_beat)
    local tempo = scope:module(self:_id("sequencer_tempo"), "sequencer_tempo", { bpm = values.bpm }, meldritch._sequencer_tempo(native))
    local sequence = { _native = native, _tracks = {}, _patterns = {}, _clips = {}, _scenes = {},
      _grooves = {}, _steps = values.steps or 16, _steps_per_beat = values.steps_per_beat,
      bpm = parameter(tempo, "bpm"), tempo = tempo.out }
    function sequence:groove(name,offsets)
      assert(type(name)=="string" and name~="" and self._grooves[name]==nil,"groove name must be unique")
      assert(type(offsets)=="table" and #offsets>0,"groove requires one or more offsets")
      local copy={}
      for i,value in ipairs(offsets) do
        assert(type(value)=="number" and value>=-.49 and value<=.49,"groove offsets must be in -0.49..0.49 steps")
        copy[i]=value
      end
      self._grooves[name]=copy;return copy
    end
    local function event_offsets(events,length,groove)
      local offsets={};for step=1,length do offsets[step]=0 end
      local template=groove and assert(sequence._grooves[groove],"unknown groove: "..tostring(groove)) or nil
      for _,event in ipairs(events) do
        local value=event.offset or 0
        if template then value=value+template[((event.step-1)%#template)+1] end
        assert(value>=-.49 and value<=.49,"combined event timing offset must be in -0.49..0.49 steps")
        offsets[event.step]=value
      end
      return offsets
    end
    function sequence:track(name)
      assert(type(name) == "string" and name ~= "", "track name must be nonempty")
      local runtime = self._native:track(name)
      local track = runtime:borrow_track()
      self._tracks[name] = track
      local handle=scope:module(facade:_id("sequence_track"), "sequencer_track", {}, runtime)
      handle._sequence=sequence;handle._track_name=name;handle._track_index=track
      function handle:clip(clip_name,spec) return sequence:_clip(name,clip_name,spec or {}) end
      return handle
    end
    function sequence:note_track(name, options)
      options = options or {}
      local voices = options.voices or 4
      assert(type(name) == "string" and name ~= "", "note track name must be nonempty")
      assert(type(voices) == "number" and voices >= 1 and voices <= 4 and voices % 1 == 0,
        "note track voices must be an integer in 1..4")
      local logical = { name = name, voices = {}, _sequence = self, _track_indices = {} }
      for voice = 1, voices do
        local handle = self:track(name .. " Voice " .. voice)
        logical.voices[voice] = handle
        logical._track_indices[voice] = handle._track_index
      end
      return logical
    end
    function sequence:drum_kit(values)
      assert(type(values) == "table" and type(values.voices) == "table",
        "drum kit requires an ordered voices array")
      local kit = { name = values.name or "Drums", voices = {}, by_id = {}, _sequence = self }
      assert(#values.voices >= 1 and #values.voices <= 8, "drum kit requires 1..8 voices")
      for index, voice in ipairs(values.voices) do
        assert(type(voice.id) == "string" and voice.id ~= "" and not kit.by_id[voice.id],
          "drum voice IDs must be unique nonempty strings")
        assert(type(voice.note) == "number" and voice.note >= 0 and voice.note <= 127 and voice.note % 1 == 0,
          "drum voice note must be a MIDI pitch in 0..127")
        local item = {
          id = voice.id,
          label = voice.label or voice.id,
          note = voice.note,
          channel = voice.channel or index,
          duration = voice.duration or 1,
          track = self:track((values.name or "Drums") .. " " .. voice.id),
        }
        assert(type(item.channel) == "number" and item.channel >= 1 and item.channel <= 16
          and item.channel % 1 == 0, "drum voice channel must be 1..16")
        item._track_indices = { item.track._track_index }
        kit.voices[index] = item
        kit.by_id[item.id] = item
      end
      return kit
    end
    function sequence:steps(name, values)
      local track = assert(self._tracks[name], "unknown sequencer track: " .. tostring(name))
      self._native:set_steps(track, values)
    end
    function sequence:pattern(name)
      assert(type(name)=="string" and name~="", "pattern name must be nonempty")
      local index=self._native:define_pattern(name)
      self._patterns[name]=index
      local pattern={ name=name, index=index }
      function pattern:steps(track_name, values)
        local track=assert(sequence._tracks[track_name],"unknown sequencer track: "..tostring(track_name))
        sequence._native:set_pattern_steps(self.index,track,values)
      end
      function pattern:notes(track_name, events, length)
        if type(track_name) == "table" and track_name._track_indices then
          length = length or sequence._steps
          local normalized = {}
          for index, event in ipairs(events) do
            normalized[index] = {
              id = event.id or index,
              step = event.step,
              pitch = event.pitch or event.note,
              velocity = event.velocity,
              duration = event.duration or event.gate,
              legato = event.legato,
            }
          end
          sequence._native:set_note_events(self.index, track_name._track_indices, normalized, length)
          return
        end
        local track=assert(sequence._tracks[track_name],"unknown sequencer track: "..tostring(track_name))
        local pitches, gates, velocities = {}, {}, {}
        length = length or sequence._steps
        assert(type(length)=="number" and length>=1 and length<=128 and length%1==0,"pattern length must be 1..128")
        for step=1,length do pitches[step]=440;gates[step]=0.5;velocities[step]=0 end
        for _,event in ipairs(events) do
          assert(type(event.step)=="number" and event.step>=1 and event.step<=length,"note step is out of range")
          local pitch=event.frequency
          if not pitch then assert(type(event.note)=="number","note event requires note or frequency");pitch=440*2^((event.note-69)/12) end
          pitches[event.step]=pitch;gates[event.step]=event.gate or 0.5;velocities[event.step]=event.velocity or 1.0
        end
        sequence._native:set_pattern_notes(self.index,track,pitches,gates,velocities)
        sequence._native:set_pattern_offsets(self.index,track,event_offsets(events,length,nil))
      end
      function pattern:drums(kit, lanes, length)
        assert(type(kit) == "table" and type(kit.voices) == "table" and type(lanes) == "table",
          "drum pattern requires a drum kit and lane table")
        length = length or sequence._steps
        for _, voice in ipairs(kit.voices) do
          local normalized = {}
          for index, hit in ipairs(lanes[voice.id] or {}) do
            local velocity = hit.velocity or 100
            if velocity <= 1 then velocity = math.floor(velocity * 127 + 0.5) end
            normalized[index] = {
              id = hit.id or (index + (_ - 1) * 1000),
              step = hit.step,
              pitch = voice.note,
              velocity = velocity,
              duration = hit.duration or voice.duration,
            }
          end
          self:notes(voice, normalized, length)
        end
        return self
      end
      function pattern:length(track_name, length)
        local track=assert(sequence._tracks[track_name],"unknown sequencer track: "..tostring(track_name))
        sequence._native:set_pattern_length(self.index,track,length)
      end
      return pattern
    end
    function sequence:_clip(track_name,name,spec)
      assert(type(name)=="string" and name~="" and not self._clips[name],"clip name must be unique")
      assert(type(spec)=="table","clip specification must be a table")
      local track=assert(self._tracks[track_name],"unknown clip track: "..tostring(track_name))
      local index=self._native:define_pattern("clip:"..name)
      local clip={name=name,index=index,track=track,track_name=track_name,length=spec.length or self._steps}
      assert(clip.length>=1 and clip.length<=128 and clip.length%1==0,"clip length must be 1..128")
      function clip:steps(values)
        assert(#values==self.length,"clip step data must match its declared length")
        sequence._native:set_pattern_steps(self.index,self.track,values)
      end
      function clip:events(events,groove)
        local velocities={};for step=1,self.length do velocities[step]=0 end
        for _,event in ipairs(events) do
          assert(type(event.step)=="number" and event.step>=1 and event.step<=self.length,"timed event step is out of range")
          velocities[event.step]=event.velocity or 1
        end
        sequence._native:set_pattern_steps(self.index,self.track,velocities)
        sequence._native:set_pattern_offsets(self.index,self.track,event_offsets(events,self.length,groove))
      end
      function clip:notes(events)
        local pitches,gates,velocities={},{},{}
        for step=1,self.length do pitches[step]=440;gates[step]=.5;velocities[step]=0 end
        for _,event in ipairs(events) do
          assert(event.step>=1 and event.step<=self.length,"clip note step is out of range")
          pitches[event.step]=event.frequency or 440*2^((assert(event.note)-69)/12)
          gates[event.step]=event.gate or .5;velocities[event.step]=event.velocity or 1
        end
        sequence._native:set_pattern_notes(self.index,self.track,pitches,gates,velocities)
        sequence._native:set_pattern_offsets(self.index,self.track,event_offsets(events,self.length,spec.groove))
      end
      clip.quantization=16
      function clip:launch(quantization)
        sequence._native:queue_clip(self.track,self.index,quantization or self.quantization)
      end
      if spec.events then clip:events(spec.events,spec.groove)
      elseif spec.steps then clip:steps(spec.steps)
      elseif spec.notes then clip:notes(spec.notes)
      else sequence._native:set_pattern_length(index,track,clip.length) end
      self._clips[name]=clip
      return clip
    end
    function sequence:scene(name,selections)
      assert(type(name)=="string" and name~="" and not self._scenes[name],"scene name must be unique")
      assert(type(selections)=="table","scene requires explicit track selections")
      local scene=self:pattern(name)
      local membership={}
      for track_name,track in pairs(self._tracks) do
        local clip=selections[track_name]
        if clip~=nil and clip~=false then
          assert(type(clip)=="table" and clip.track==track,"scene clip belongs to another track")
          self._native:copy_pattern_track(clip.index,scene.index,track)
          membership[track]=clip.index
        else
          membership[track]=false
        end
      end
      self._native:set_scene_membership(scene.index,membership)
      scene.quantization=16
      function scene:launch(quantization) sequence._native:queue_scene(self.index,quantization or self.quantization) end
      self._scenes[name]=scene
      return scene
    end
    function sequence:timeline(name)
      assert(type(name)=="string" and name~="","arrangement name must be nonempty")
      local timeline={name=name,entries={}}
      function timeline:at_bar(bar,scene)
        local target=type(scene)=="table" and scene or assert(sequence._scenes[scene],"unknown scene: "..tostring(scene))
        assert(type(bar)=="number" and bar>=1 and bar%1==0,"arrangement bar must be a positive integer")
        self.entries[#self.entries+1]={(bar-1)*sequence._steps_per_beat*4,target.index}
        return self
      end
      function timeline:stop_at_bar(bar)
        assert(type(bar)=="number" and bar>=2 and bar%1==0,"stop bar must be an integer after bar 1")
        sequence._native:set_timeline_arrangement(self.name,self.entries,(bar-1)*sequence._steps_per_beat*4)
        self.stop_bar=bar;return self
      end
      function timeline:automation(spec)
        assert(type(spec)=="table","automation requires a specification")
        local target=type(spec.target)=="table" and spec.target.id or spec.target
        assert(type(target)=="string" and target~="","automation target must be a control")
        local interpolation=spec.interpolation or "linear"
        assert(interpolation=="step" or interpolation=="linear" or interpolation=="smooth","invalid automation interpolation")
        local lane={points={}}
        function lane:at_bar(bar,value)
          assert(type(bar)=="number" and bar>=1 and type(value)=="number","automation point requires bar and value")
          self.points[#self.points+1]={(bar-1)*sequence._steps_per_beat*4,value};return self
        end
        facade._automations[#facade._automations+1]={native=sequence._native,target=target,
          interpolation=interpolation,points=lane.points}
        return lane
      end
      return timeline
    end
    function sequence:switch_pattern(name,boundary)
      boundary=boundary or "cycle"
      local quantization=assert(({immediate=1,beat=self._steps_per_beat,bar=self._steps_per_beat*4,cycle=0})[boundary],
        "pattern boundary must be immediate, beat, bar, or cycle")
      self._native:queue_pattern_quantized(assert(self._patterns[name],"unknown pattern: "..tostring(name)),quantization)
    end
    function sequence:copy_pattern(from,to)
      self._native:copy_pattern(assert(self._patterns[from],"unknown pattern"),assert(self._patterns[to],"unknown pattern"))
    end
    function sequence:logical_notes(pattern, track)
      local pattern_index=type(pattern)=="table" and pattern.index or assert(self._patterns[pattern],"unknown pattern: "..tostring(pattern))
      local tracks=type(track)=="table" and track._track_indices or nil
      assert(tracks and tracks[1],"logical_notes requires a logical note track or drum voice")
      return self._native:logical_notes(pattern_index,tracks[1])
    end
    function sequence:duplicate_pattern(from,to)
      local from_index=assert(self._patterns[from],"unknown pattern: "..tostring(from))
      assert(not self._patterns[to],"duplicate pattern: "..tostring(to))
      local index=self._native:duplicate_pattern(from_index,to);self._patterns[to]=index
      local pattern={name=to,index=index}
      function pattern:steps(track_name,values) local track=assert(sequence._tracks[track_name],"unknown track");sequence._native:set_pattern_steps(index,track,values) end
      function pattern:notes(track_name,events,length)
        if type(track_name)=="table" and track_name._track_indices then
          length=length or sequence._steps;local normalized={}
          for event_index,event in ipairs(events) do normalized[event_index]={id=event.id or event_index,step=event.step,pitch=event.pitch or event.note,velocity=event.velocity,duration=event.duration or event.gate,legato=event.legato} end
          sequence._native:set_note_events(index,track_name._track_indices,normalized,length);return
        end
        length=length or sequence._steps;local pitches,gates,velocities={},{},{}
        for step=1,length do pitches[step]=440;gates[step]=.5;velocities[step]=0 end
        for _,event in ipairs(events) do local pitch=event.frequency or 440*2^((assert(event.note)-69)/12);pitches[event.step]=pitch;gates[event.step]=event.gate or .5;velocities[event.step]=event.velocity or 1 end
        local track=assert(sequence._tracks[track_name],"unknown track")
        sequence._native:set_pattern_notes(index,track,pitches,gates,velocities)
        sequence._native:set_pattern_offsets(index,track,event_offsets(events,length,nil))
      end
      function pattern:length(track_name,length) sequence._native:set_pattern_length(index,assert(sequence._tracks[track_name],"unknown track"),length) end
      return pattern
    end
    function sequence:compose_pattern(name, selections)
      local target=self:pattern(name)
      for track_name,source_name in pairs(selections) do
        self._native:copy_pattern_track(assert(self._patterns[source_name],"unknown pattern: "..tostring(source_name)),target.index,assert(self._tracks[track_name],"unknown track: "..tostring(track_name)))
      end
      return target
    end
    function sequence:view_pattern(name) self._native:view_pattern(assert(self._patterns[name],"unknown pattern: "..tostring(name))) end
    function sequence:save_project(path) self._native:save_project(path) end
    function sequence:load_project(path) self._native:load_project(path) end
    function sequence:arrangement(sections)
      local resolved={};for _,section in ipairs(sections) do resolved[#resolved+1]={assert(self._patterns[section.pattern],"unknown pattern"),section.repeats or 1} end
      self._native:set_arrangement(resolved)
    end
    local function command(self, kind)
      if facade._capturing_action then
        table.insert(facade._actions, { label = facade._capturing_action, native = self._native, action = kind })
      else self._native[kind](self._native) end
    end
    function sequence:start() command(self, "start") end
    function sequence:stop() command(self, "stop") end
    function sequence:restart() command(self, "restart") end
    function sequence:on(event, callback)
      local subscription = self._native:on(event, callback)
      table.insert(facade._event_handles, subscription)
      return subscription
    end
    function sequence:event_kinds() return self._native:event_kinds() end
    function sequence:event_diagnostics() return self._native:event_diagnostics() end
    function sequence:state() return self._native:state() end
    function sequence:command(command) return self._native:execute(command) end
    return sequence
  end
  function facade:connect(source, destination)
    if source.direction == "stereo_output" and destination.direction == "stereo_input" then
      scope:connect(source.left, destination.left); scope:connect(source.right, destination.right); return
    end
    scope:connect(source, destination)
  end
  function facade:subpatch(label)
    assert(type(label) == "string" and label ~= "", "subpatch label must be nonempty")
    local id = self:_id("subpatch")
    local definition_name = prefix .. "_" .. id
    local definition = meldritch.subpatch(definition_name)
    table.insert(scope.instances, { id = id, definition = definition_name, values = {} })
    local composite = { id = id }
    decorate_scope(composite, definition, definition_name)
    function composite:expose(name, target)
      assert(type(name) == "string" and name ~= "", "exposed name must be nonempty")
      assert(type(target) == "table", "exposed target must be a port or parameter")
      if target.direction == "output" then
        definition:output(name, target)
        self[name] = { module = id, port = name, direction = "output" }
      elseif target.direction == "parameter" then
        definition:parameter(name, { id = target.module }, target.parameter)
        self[name] = { module = id, parameter = name, direction = "parameter" }
      else
        error("expose supports output ports and writable parameters")
      end
    end
    return composite
  end
end

function meldritch.instrument(name)
  assert(type(name) == "string" and name ~= "", "instrument name must be nonempty")
  instrument_serial = instrument_serial + 1
  local prefix = "instrument_" .. instrument_serial
  local definition = meldritch.subpatch(prefix)
  local instrument = {
    name = name,
    _definition = definition,
    _controls = {}, _automations = {},
    _left = nil,
    _right = nil,
    _uses_notes = false,
    _voice_mode = "poly",
    _actions = {},
    _midi_buttons = {},
    _midi_packets = {},
    _live_midi_inputs = {},
    _live_midi_modules = {},
    _live_midi_connections = {},
    _live_midi_note_source = nil,
    _live_midi_serial = 0,
    _note_channel = 1,
    _event_handles = {},
    _screens = {},
    _navigation = nil,
    note = {
      pitch = { direction = "note", signal = "pitch" },
      gate = { direction = "note", signal = "gate" },
      velocity = { direction = "note", signal = "velocity" },
    },
    output = {
      left = { direction = "terminal", channel = "left" },
      right = { direction = "terminal", channel = "right" },
    },
  }
  decorate_scope(instrument, definition, prefix)

  function instrument:midi_input(spec)
    spec = spec or {}
    local channel = spec.channel or 1
    assert(type(channel)=="number" and channel>=1 and channel<=16 and channel%1==0,
      "MIDI input channel must be an integer in 1..16")
    self._live_midi_serial = self._live_midi_serial + 1
    local id = "midi_input_" .. self._live_midi_serial
    table.insert(self._live_midi_inputs,{id=id,channel=channel})
    return {notes={direction="midi_output",node=id,port="notes"}}
  end

  function instrument:arpeggiator(spec)
    assert(type(spec)=="table" and type(spec.notes)=="table" and spec.notes.direction=="midi_output",
      "arpeggiator requires a MIDI note input")
    assert(type(spec.tempo)=="table" and spec.tempo._native,
      "arpeggiator requires a sequencer tempo input")
    self._live_midi_serial = self._live_midi_serial + 1
    local id = "arpeggiator_" .. self._live_midi_serial
    table.insert(self._live_midi_modules,{id=id,kind="arpeggiator",
      tempo=spec.tempo._native,mode=spec.mode or "up",octaves=spec.octaves or 1,
      rate=spec.rate or 4,gate=spec.gate or .72,restart_on_change=spec.restart_on_change~=false,
      seed=spec.seed or 1})
    table.insert(self._live_midi_connections,{source=spec.notes,destination={node=id,port="notes"}})
    return {notes={direction="midi_output",node=id,port="notes"}}
  end

  function instrument:key_lock(spec)
    assert(type(spec)=="table" and type(spec.key)=="table" and spec.key.direction=="midi_output",
      "key lock requires a MIDI key input")
    assert(type(spec.notes)=="table" and spec.notes.direction=="midi_output",
      "key lock requires a MIDI note input")
    self._live_midi_serial = self._live_midi_serial + 1
    local id = "key_lock_" .. self._live_midi_serial
    table.insert(self._live_midi_modules,{id=id,kind="key_lock",
      scale=spec.scale or "major",wrong_notes=spec.wrong_notes or "nearest",
      tie_break=spec.tie_break or "down",initial_key=spec.initial_key or 60})
    table.insert(self._live_midi_connections,{source=spec.key,destination={node=id,port="key"}})
    table.insert(self._live_midi_connections,{source=spec.notes,destination={node=id,port="notes"}})
    return {notes={direction="midi_output",node=id,port="notes"}}
  end

  function instrument:note_source(source)
    assert(type(source)=="table" and source.direction=="midi_output" and type(source.node)=="string",
      "note source must be a MIDI output")
    self._live_midi_note_source=source
    return self
  end

  local ordinary_connect = instrument.connect
  function instrument:voice_mode(mode)
    assert(mode == "mono" or mode == "poly", "voice mode must be mono or poly")
    self._voice_mode = mode
    return self
  end
  function instrument:connect(source, destination)
    if destination.direction == "terminal" then
      assert(source.direction == "output", "instrument output requires a signal output")
      if destination.channel == "left" then self._left = source else self._right = source end
      return
    end
    if source.direction == "note" then
      self._uses_notes = true
      local field = "_note_" .. source.signal
      if not self[field] then
        local module = definition:module("note_" .. source.signal, "constant", { value = 0.0 })
        self[field] = module
      end
      if source.signal == "pitch" then
        -- The legacy instrument note source is already a frequency in Hz,
        -- not an untyped fader. Declare that semantic boundary explicitly.
        if not self._note_pitch_hz then
          self._note_pitch_hz = definition:module("note_pitch_hz", "as_frequency_hz")
          definition:connect(self[field].out, self._note_pitch_hz.input)
        end
        definition:connect(self._note_pitch_hz.out, destination)
      else
        definition:connect(self[field].out, destination)
      end
      return
    end
    ordinary_connect(self, source, destination)
  end

  function instrument:control(label, target, range)
    if type(label) == "table" then
      local spec = label
      assert(type(spec.id) == "string" and spec.id ~= "", "control ID must be nonempty")
      assert(type(spec.label) == "string" and spec.label ~= "", "control label must be nonempty")
      assert(type(spec.target) == "table" and spec.target.direction == "parameter",
        "instrument control must target a writable parameter")
      assert(type(spec.range) == "table" and #spec.range == 2, "control range must contain two values")
      local targets = spec.targets or {}
      assert(type(targets) == "table", "instrument control targets must be a table")
      for _, target in ipairs(targets) do
        assert(type(target) == "table" and target.direction == "parameter",
          "instrument control targets must be writable parameters")
      end
      table.insert(self._controls, { id = spec.id, label = spec.label, target = spec.target,
        targets = targets,
        range = { min = spec.range[1], max = spec.range[2], scale = spec.curve } })
      return {id=spec.id}
    end
    assert(type(label) == "string" and label ~= "", "control label must be nonempty")
    assert(type(target) == "table" and target.direction == "parameter",
      "instrument control must target a writable parameter")
    assert(type(range) == "table", "instrument control requires a range")
    table.insert(self._controls, { id = label, label = label, target = target, range = range })
    return {id=label}
  end

  function instrument:screen(id, title)
    local screen = definition:screen(id, title)
    table.remove(definition.screens)
    table.insert(self._screens, screen)
    return screen
  end

  function instrument:navigation(spec)
    assert(self._navigation == nil, "navigation may be declared only once")
    local navigation = definition:navigation(spec)
    definition._navigation = nil
    self._navigation = navigation
    return navigation
  end

  function instrument:action(label, callback)
    assert(type(label) == "string" and type(callback) == "function", "action requires a label and callback")
    self._capturing_action = label; callback(); self._capturing_action = nil
    return label
  end
  function instrument:on_midi_button(spec, callback)
    assert(type(spec) == "table", "MIDI button requires a specification")
    assert(type(spec.name) == "string" and spec.name ~= "", "MIDI button requires a name")
    assert(spec.message == "note" or spec.message == "cc" or spec.message == "program",
      "MIDI button message must be note, cc, or program")
    assert(type(spec.channel) == "number" and type(spec.number) == "number",
      "MIDI button requires channel and number")
    local edge = spec.edge or "press"
    assert(edge == "press" or edge == "release", "MIDI button edge must be press or release")
    local before = #self._actions
    self:action(spec.name, callback)
    assert(#self._actions == before + 1,
      "MIDI button callback must perform exactly one supported authored action")
    table.insert(self._midi_buttons, {
      name = spec.name, message = spec.message, channel = spec.channel,
      number = spec.number, edge = edge, action_label = spec.name,
    })
  end
  function instrument:on_midi_packet(spec, callback)
    assert(type(spec) == "table", "raw MIDI hook requires a specification")
    assert(type(spec.name) == "string" and spec.name ~= "", "raw MIDI hook requires a name")
    assert(type(spec.bytes) == "table" and #spec.bytes > 0, "raw MIDI hook requires packet bytes")
    for _, byte in ipairs(spec.bytes) do
      assert(type(byte) == "number" and byte % 1 == 0 and byte >= 0 and byte <= 255,
        "raw MIDI packet bytes must be integers in 0..255")
    end
    local before = #self._actions
    self:action(spec.name, callback)
    assert(#self._actions == before + 1,
      "raw MIDI callback must perform exactly one supported authored action")
    table.insert(self._midi_packets, {
      name = spec.name, bytes = spec.bytes, action_label = spec.name,
    })
  end
  function instrument:performance(spec)
    assert(type(spec) == "table" and spec.layout == "step_grid" and spec.sequencer, "performance requires a step_grid sequencer")
    self._performance = { layout = spec.layout, native = spec.sequencer._native,
      keys = spec.keys or {}, apc = spec.apc, project_file = spec.project_file, focus = spec.focus }
  end

  function instrument:_finalize()
    assert(self._left and self._right, "instrument must connect both left and right outputs")
    definition:output("left", self._left)
    definition:output("right", self._right)

    local exports = {}
    local additional_exports = {}
    for index, control in ipairs(self._controls) do
      local exported = "control_" .. index
      definition:parameter(exported, { id = control.target.module }, control.target.parameter)
      exports[index] = exported
      additional_exports[index] = {}
      for target_index, target in ipairs(control.targets or {}) do
        local extra = exported .. "_target_" .. target_index
        definition:parameter(extra, { id = target.module }, target.parameter)
        additional_exports[index][target_index] = extra
      end
    end

    local root = meldritch.graph()
    root._devices = definition._devices
    root.actions = self._actions
    root.midi_buttons = self._midi_buttons
    root.midi_packets = self._midi_packets
    root.performance = self._performance
    root.screens = self._screens
    root._navigation = self._navigation
    root._event_handles = self._event_handles
    root._control_surfaces = definition._control_surfaces
    root.live_midi_inputs = self._live_midi_inputs
    root.live_midi_modules = self._live_midi_modules
    root.live_midi_connections = self._live_midi_connections
    if self._live_midi_note_source then
      root.live_midi_note_source = {source=self._live_midi_note_source,sink_channel=self._note_channel}
    end
    root.automations = self._automations
    local terminal = root:module("output", "stereo_output")
    if self._uses_notes then
      assert(self._note_pitch and self._note_gate, "note instruments must connect pitch and gate")
      definition:parameter("note_pitch", self._note_pitch, "value")
      definition:parameter("note_gate", self._note_gate, "value")
      local velocity = self._note_velocity or definition:module("note_velocity", "constant", { value = 1.0 })
      definition:parameter("note_velocity", velocity, "value")
    end

    if self._uses_notes and self._voice_mode == "poly" then
      local voices = {}
      local bindings = {}
      for index = 1, 4 do
        local id = "voice_" .. index
        voices[index] = root:instance(id, definition)
        local pitch = "__" .. id .. "_pitch"
        local gate = "__" .. id .. "_gate"
        local velocity_id = "__" .. id .. "_velocity"
        root:control(pitch, voices[index], "note_pitch", { min = 8.0, max = 13000.0 })
        root.controls[#root.controls].hidden = true
        root:control(gate, voices[index], "note_gate", { min = 0.0, max = 1.0 })
        root.controls[#root.controls].hidden = true
        root:control(velocity_id, voices[index], "note_velocity", { min = 0.0, max = 1.0 })
        root.controls[#root.controls].hidden = true
        bindings[index] = { pitch = pitch, gate = gate, velocity = velocity_id }
      end
      local left = root:module("left_sum", "gain", { gain = 0.25 })
      local right = root:module("right_sum", "gain", { gain = 0.25 })
      for index = 1, 4 do
        root:connect(voices[index].left, left.input)
        root:connect(voices[index].right, right.input)
      end
      root:connect(left.out, terminal.left)
      root:connect(right.out, terminal.right)
      root:midi_poly(self._note_channel, bindings)
      for index, control in ipairs(self._controls) do
        local targets = {}
        for voice = 1, 4 do
          for _, extra in ipairs(additional_exports[index]) do
            targets[#targets + 1] = { module = voices[voice].id, parameter = extra }
          end
          if voice > 1 then
            targets[#targets + 1] = { module = voices[voice].id, parameter = exports[index] }
          end
        end
        table.insert(root.controls, {
          id = control.id, label = control.label, module = voices[1].id, parameter = exports[index], targets = targets,
          min = control.range.min, max = control.range.max, scale = control.range.scale,
        })
      end
    else
      local instance = root:instance("instrument", definition)
      root:connect(instance.left, terminal.left)
      root:connect(instance.right, terminal.right)
      if self._uses_notes then
        local pitch = "__mono_pitch"
        local gate = "__mono_gate"
        local velocity = "__mono_velocity"
        root:control(pitch, instance, "note_pitch", { min = 8.0, max = 13000.0 })
        root.controls[#root.controls].hidden = true
        root:control(gate, instance, "note_gate", { min = 0.0, max = 1.0 })
        root.controls[#root.controls].hidden = true
        root:control(velocity, instance, "note_velocity", { min = 0.0, max = 1.0 })
        root.controls[#root.controls].hidden = true
        root:midi_notes(self._note_channel, pitch, gate, velocity)
      end
      for index, control in ipairs(self._controls) do
        control.range.label = control.label
        root:control(control.id, instance, exports[index], control.range)
        local targets = {}
        for _, extra in ipairs(additional_exports[index]) do
          targets[#targets + 1] = { module = instance.id, parameter = extra }
        end
        root.controls[#root.controls].targets = targets
      end
    end
    return root
  end
  return instrument
end
"#;

pub fn read(script: &str) -> Result<Graph, String> {
    let root = std::env::current_dir().map_err(|error| error.to_string())?;
    read_with_root(script, &root)
}

fn lua_path_list(paths: Option<Table>, root: &Path) -> mlua::Result<Vec<PathBuf>> {
    let Some(paths) = paths else {
        return Ok(Vec::new());
    };
    paths
        .sequence_values::<String>()
        .map(|path| {
            let path = PathBuf::from(path?);
            Ok(if path.is_absolute() {
                path
            } else {
                root.join(path)
            })
        })
        .collect()
}

fn lua_vst3_paths(spec: &Table, root: &Path) -> mlua::Result<Vec<PathBuf>> {
    lua_path_list(spec.get::<Option<Table>>("paths")?, root)
}

pub fn read_with_root(script: &str, project_root: &Path) -> Result<Graph, String> {
    read_program_with_root(script, project_root).map(Program::into_graph)
}

pub struct EventOwner {
    runtime: EventRuntime,
    _root: Table,
    lua: Lua,
    web_application: Option<crate::web::Application>,
    web_runtime: Option<(crate::web::ServerSession, crate::web::ControlExecutor)>,
    editor_controls: Vec<Arc<crate::vst3::EditorControl>>,
    editor_sessions: Vec<crate::vst3::EditorSession>,
}

impl EventOwner {
    pub(crate) fn enable_launcher_server(
        &mut self,
        output: &crate::device::DeviceOutput,
    ) -> Result<(), String> {
        if self.web_application.is_none()
            && let Some(name) = std::env::var_os("MELDRITCH_LAUNCHER_APP")
        {
            self.web_application = Some(crate::web::Application::for_launcher(
                &self.lua,
                &name.to_string_lossy(),
                output.controls(),
                output.performance(),
                output.screens(),
            )?);
        }
        Ok(())
    }

    pub fn set_audio_telemetry(&mut self, telemetry: crate::device::AudioTelemetry) {
        if let Some((_, executor)) = &mut self.web_runtime {
            executor.update_audio_telemetry(telemetry);
        } else if let Some(application) = &mut self.web_application {
            application.set_audio_telemetry(telemetry);
        }
    }

    pub fn mount_screen(&mut self, screen: &str) -> Result<(), String> {
        self.runtime.mount_screen(screen)
    }
    pub fn unmount_screen(&mut self, screen: &str) {
        self.runtime.unmount_screen(screen);
    }
    pub fn dispatch(&mut self) -> usize {
        self.runtime.dispatch(&self.lua)
    }
    pub fn take_errors(&mut self) -> Vec<String> {
        self.runtime.take_errors()
    }
    pub fn callback_count(&self) -> u64 {
        self.runtime.callback_count()
    }
    pub fn failure_count(&self) -> u64 {
        self.runtime.failure_count()
    }
    pub fn active_subscriptions(&self) -> usize {
        self.runtime.active_subscriptions()
    }
    pub fn start_server(
        &mut self,
        controls: Vec<(crate::compiler::ControlHandle, f64)>,
    ) -> Result<Option<SocketAddr>, String> {
        if self.web_runtime.is_some() {
            return Err("embedded server is already running".into());
        }
        let Some(mut application) = self.web_application.take() else {
            return Ok(None);
        };
        application.attach_controls(controls)?;
        self.web_application = Some(application.clone());
        let (session, executor) = crate::web::start(application)?;
        let address = session.address();
        self.web_runtime = Some((session, executor));
        Ok(Some(address))
    }
    pub fn dispatch_server(&mut self) {
        if let Some((_, executor)) = &mut self.web_runtime {
            executor.poll(&self.lua, 64);
        }
    }
    pub fn service_plugin_editors(&mut self) {
        for control in &self.editor_controls {
            if control.take_request()
                && !self
                    .editor_sessions
                    .iter()
                    .any(|session| Arc::ptr_eq(&session.control, control))
            {
                match crate::vst3::EditorSession::open(Arc::clone(control)) {
                    Ok(session) => self.editor_sessions.push(session),
                    Err(error) => self.runtime.report_error(error),
                }
            }
        }
        let mut index = 0;
        while index < self.editor_sessions.len() {
            match self.editor_sessions[index].service() {
                Ok(false) => index += 1,
                Ok(true) => {
                    self.editor_sessions.swap_remove(index);
                }
                Err(error) => {
                    self.runtime.report_error(error);
                    self.editor_sessions.swap_remove(index);
                }
            }
        }
    }
    pub fn server_diagnostics(&self) -> Option<crate::web::Diagnostics> {
        self.web_runtime
            .as_ref()
            .map(|(session, _)| session.diagnostics())
    }
    pub fn stop_server(&mut self) {
        self.web_runtime.take();
    }
}

pub struct Program {
    graph: Graph,
    events: EventOwner,
}

impl Program {
    pub fn graph(&self) -> &Graph {
        &self.graph
    }
    pub fn events_mut(&mut self) -> &mut EventOwner {
        &mut self.events
    }
    pub fn into_graph(self) -> Graph {
        self.graph
    }
}

pub fn read_program_with_root(script: &str, project_root: &Path) -> Result<Program, String> {
    read_program_with_root_and_libraries(script, project_root, &[])
}

fn read_program_with_root_and_libraries(
    script: &str,
    project_root: &Path,
    libraries: &[ResolvedLibrary],
) -> Result<Program, String> {
    let lua = Lua::new();
    let include_root = project_root.canonicalize().map_err(|e| e.to_string())?;
    let include = lua
        .create_function(move |lua, path: String| {
            let relative = std::path::Path::new(&path);
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(mlua::Error::external(
                    "included Lua path must stay within the project root",
                ));
            }
            let resolved = include_root
                .join(relative)
                .canonicalize()
                .map_err(mlua::Error::external)?;
            if !resolved.starts_with(&include_root) {
                return Err(mlua::Error::external(
                    "included Lua path must stay within the project root",
                ));
            }
            let source = std::fs::read_to_string(resolved).map_err(mlua::Error::external)?;
            lua.load(&source).set_name(path).eval::<Value>()
        })
        .map_err(|e| e.to_string())?;
    let discover = lua
        .create_function(|lua, kind: String| {
            let Some(c) = contract::find(&kind) else {
                return Ok(Value::Nil);
            };
            let spec = lua.create_table()?;
            let inputs = lua.create_table()?;
            for (i, p) in c.inputs.iter().enumerate() {
                inputs.set(i + 1, p.name)?;
            }
            let outputs = lua.create_table()?;
            for (i, p) in c.outputs.iter().enumerate() {
                outputs.set(i + 1, p.name)?;
            }
            let params = lua.create_table()?;
            for p in c.params {
                params.set(p.name, p.default)?;
            }
            spec.set("inputs", inputs)?;
            spec.set("outputs", outputs)?;
            spec.set("params", params)?;
            Ok(Value::Table(spec))
        })
        .map_err(|e| e.to_string())?;
    lua.load(API).exec().map_err(|e| e.to_string())?;
    let meldritch: Table = lua.globals().get("meldritch").map_err(|e| e.to_string())?;
    let host_api_version = lua
        .create_function(|_, ()| Ok(HOST_API_VERSION))
        .map_err(|error| error.to_string())?;
    meldritch
        .set("host_api_version", host_api_version)
        .map_err(|error| error.to_string())?;
    let host_capabilities = lua
        .create_function(|lua, ()| {
            let result = lua.create_table()?;
            for (index, (id, version)) in HOST_CAPABILITIES.iter().enumerate() {
                let capability = lua.create_table()?;
                capability.set("id", *id)?;
                capability.set("version", *version)?;
                result.set(index + 1, capability)?;
            }
            Ok(result)
        })
        .map_err(|error| error.to_string())?;
    meldritch
        .set("host_capabilities", host_capabilities)
        .map_err(|error| error.to_string())?;
    meldritch
        .set("_contract", discover)
        .map_err(|e| e.to_string())?;
    meldritch
        .set("include", include)
        .map_err(|e| e.to_string())?;
    let web_applications = Rc::new(RefCell::new(
        Vec::<Rc<RefCell<crate::web::Application>>>::new(),
    ));
    let editor_controls = Rc::new(RefCell::new(Vec::new()));
    let registered_web_applications = Rc::clone(&web_applications);
    let server_root = project_root.to_path_buf();
    let server = lua
        .create_function(move |lua, spec: Table| {
            if !registered_web_applications.borrow().is_empty() {
                return Err(mlua::Error::external(
                    "a composition may define only one embedded server",
                ));
            }
            let mut config = crate::web::ServerConfig::default();
            config.host = spec.get::<Option<String>>("host")?.unwrap_or(config.host);
            config.port = spec.get::<Option<u16>>("port")?.unwrap_or(config.port);
            config.queue_capacity = spec
                .get::<Option<usize>>("queue_capacity")?
                .unwrap_or(config.queue_capacity);
            config.body_limit = spec
                .get::<Option<usize>>("body_limit")?
                .unwrap_or(config.body_limit);
            config.message_limit = spec
                .get::<Option<usize>>("message_limit")?
                .unwrap_or(config.message_limit);
            config.max_connections = spec
                .get::<Option<usize>>("max_connections")?
                .unwrap_or(config.max_connections);
            config.timeout = std::time::Duration::from_millis(
                spec.get::<Option<u64>>("timeout_ms")?
                    .unwrap_or(crate::web::DEFAULT_TIMEOUT_MS),
            );
            if let Some(origins) = spec.get::<Option<Table>>("allowed_origins")? {
                config.allowed_origins = origins
                    .sequence_values::<String>()
                    .collect::<mlua::Result<_>>()?;
            }
            if let Some(directory) = spec.get::<Option<String>>("ui_dist")? {
                let directory = PathBuf::from(directory);
                config.ui_dist = Some(if directory.is_absolute() {
                    directory
                } else {
                    server_root.join(directory)
                });
            }
            let mut application = crate::web::Application::new(config);
            application.anonymous_role = spec.get("anonymous_role")?;
            let application = Rc::new(RefCell::new(application));
            registered_web_applications
                .borrow_mut()
                .push(Rc::clone(&application));
            lua.create_userdata(LuaWebServer(application))
        })
        .map_err(|error| error.to_string())?;
    meldritch
        .set("server", server)
        .map_err(|error| error.to_string())?;
    let root = project_root.to_path_buf();
    let samples = lua
        .create_function(move |lua, spec: Table| {
            let source: String = spec.get("source")?;
            let bank: String = spec.get("bank")?;
            let cache = spec.get::<Option<bool>>("cache")?.unwrap_or(true);
            let bank = match source.as_str() {
                "strudel" => SampleBank::strudel(bank, cache, root.clone()),
                "local" => {
                    let manifest: String = spec.get("manifest")?;
                    SampleBank::local(bank, PathBuf::from(manifest), cache, root.clone())
                }
                "remote" => {
                    let manifest: String = spec.get("manifest")?;
                    let base_url: String = spec.get("base_url")?;
                    let version: String = spec.get("version")?;
                    SampleBank::remote(
                        bank,
                        PathBuf::from(manifest),
                        base_url,
                        version,
                        cache,
                        root.clone(),
                    )
                }
                _ => {
                    return Err(mlua::Error::external(format!(
                        "unsupported sample source '{source}'"
                    )));
                }
            }
            .map_err(mlua::Error::external)?;
            lua.create_userdata(LuaSampleBank(bank))
        })
        .map_err(|e| e.to_string())?;
    meldritch
        .set("samples", samples)
        .map_err(|e| e.to_string())?;
    let vst3_root = project_root.to_path_buf();
    let registered_editor_controls = Rc::clone(&editor_controls);
    let vst3 = lua
        .create_function(move |lua, spec: Table| {
            let selector: String = spec.get("plugin")?;
            let paths = lua_vst3_paths(&spec, &vst3_root)?;
            let mut loaded = crate::vst3::load(&selector, &paths).map_err(mlua::Error::external)?;
            loaded.activate_all_outputs = spec
                .get::<Option<bool>>("activate_all_outputs")?
                .unwrap_or(false);
            if let Some(channels) = spec.get::<Option<Table>>("midi_channels")? {
                let channels = channels
                    .sequence_values::<u8>()
                    .collect::<mlua::Result<Vec<_>>>()?;
                if channels.is_empty()
                    || channels.len() > crate::vst3::NOTE_LANES
                    || channels.iter().any(|channel| !(1..=16).contains(channel))
                {
                    return Err(mlua::Error::external(
                        "VST3 midi_channels must contain 1..8 channels in the range 1..16",
                    ));
                }
                loaded.midi_channels[..channels.len()].copy_from_slice(&channels);
            }
            if let Some(state) = spec.get::<Option<Table>>("state")? {
                loaded.state = Some(
                    state
                        .sequence_values::<u8>()
                        .collect::<mlua::Result<Vec<_>>>()?,
                );
            }
            loaded.patch_index = spec.get::<Option<u32>>("patch_index")?;
            if let Some(presets) = spec.get::<Option<Table>>("parameter_presets")? {
                let mut patches = Vec::new();
                let mut values = Vec::new();
                for (index, preset) in presets.sequence_values::<Table>().enumerate() {
                    let preset = preset?;
                    let name: String = preset.get("name")?;
                    if name.is_empty() {
                        return Err(mlua::Error::external(
                            "managed preset names must not be empty",
                        ));
                    }
                    let id = preset
                        .get::<Option<String>>("id")?
                        .unwrap_or_else(|| format!("managed_{index}"));
                    let parameters = preset.get::<Table>("parameters")?;
                    let mut parameter_values = BTreeMap::new();
                    for pair in parameters.pairs::<u32, f64>() {
                        let (id, value) = pair?;
                        if !value.is_finite()
                            || !(0.0..=1.0).contains(&value)
                            || !loaded.parameters.iter().any(|parameter| {
                                parameter.id == id && parameter.automatable && !parameter.read_only
                            })
                        {
                            return Err(mlua::Error::external(format!(
                                "managed preset references invalid parameter {id}"
                            )));
                        }
                        parameter_values.insert(id, value);
                    }
                    patches.push(crate::vst3::CatalogPatch {
                        id,
                        name,
                        bank: spec
                            .get::<Option<String>>("preset_bank")?
                            .unwrap_or_else(|| "Meldritch".into()),
                        category: spec
                            .get::<Option<String>>("preset_category")?
                            .unwrap_or_else(|| "Drums".into()),
                        file: PathBuf::new(),
                    });
                    values.push(parameter_values);
                }
                let initial_name = spec.get::<Option<String>>("initial_preset")?;
                let initial = initial_name
                    .as_ref()
                    .map_or(Some(0), |name| {
                        patches
                            .iter()
                            .position(|patch| patch.id == *name || patch.name == *name)
                    })
                    .ok_or_else(|| {
                        mlua::Error::external("initial managed preset is unavailable")
                    })?;
                for (id, value) in &values[initial] {
                    loaded.initial_values.insert(*id, *value);
                }
                let catalog = Arc::new(
                    crate::vst3::PresetCatalog::new(patches, initial)
                        .map_err(mlua::Error::external)?,
                );
                loaded.managed_presets =
                    Some(Arc::new(crate::vst3::ManagedPresetBank { catalog, values }));
            }
            if let Some(catalog_directory) = spec.get::<Option<String>>("preset_catalog")? {
                if loaded.state.is_some() || spec.get::<Option<String>>("state_file")?.is_some() {
                    return Err(mlua::Error::external(
                        "VST3 preset_catalog cannot be combined with state or state_file",
                    ));
                }
                let directory = PathBuf::from(catalog_directory);
                let directory = if directory.is_absolute() {
                    directory
                } else {
                    vst3_root.join(directory)
                };
                let bank = crate::vst3::PatchBank::read(&directory, &loaded.descriptor)
                    .map_err(mlua::Error::external)?;
                let initial = spec
                    .get::<Option<String>>("initial_preset")?
                    .unwrap_or_else(|| bank.patches[0].id.clone());
                let initial_index = bank
                    .patches
                    .iter()
                    .position(|patch| patch.id == initial)
                    .ok_or_else(|| {
                        mlua::Error::external(format!(
                            "initial VST3 preset is unavailable: {initial}"
                        ))
                    })?;
                let patches = bank
                    .patches
                    .iter()
                    .map(|patch| {
                        let category = patch
                            .source
                            .as_ref()
                            .and_then(|source| source.get("category"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| {
                                patch
                                    .id
                                    .strip_prefix("factory_")
                                    .and_then(|rest| rest.split('_').next())
                                    .map(|value| {
                                        let mut chars = value.chars();
                                        chars
                                            .next()
                                            .map(|first| {
                                                first.to_uppercase().collect::<String>()
                                                    + chars.as_str()
                                            })
                                            .unwrap_or_default()
                                    })
                            })
                            .unwrap_or_else(|| "Uncategorized".into());
                        crate::vst3::CatalogPatch {
                            id: patch.id.clone(),
                            name: patch.name.clone(),
                            bank: patch
                                .source
                                .as_ref()
                                .and_then(|source| source.get("bank"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("Factory")
                                .to_owned(),
                            category,
                            file: directory.join(&patch.file),
                        }
                    })
                    .collect::<Vec<_>>();
                let bytes =
                    std::fs::read(&patches[initial_index].file).map_err(mlua::Error::external)?;
                let document =
                    crate::vst3::PluginState::from_bytes(&bytes).map_err(mlua::Error::external)?;
                document
                    .validate(&loaded.descriptor)
                    .map_err(mlua::Error::external)?;
                loaded.state = Some(document.state);
                loaded.preset_catalog = Some(Arc::new(
                    crate::vst3::PresetCatalog::new(patches, initial_index)
                        .map_err(mlua::Error::external)?,
                ));
                let instance =
                    crate::vst3::Instance::new(&loaded, 48_000.0).map_err(mlua::Error::external)?;
                let ids = loaded
                    .parameters
                    .iter()
                    .map(|parameter| parameter.id)
                    .collect::<Vec<_>>();
                let values = instance
                    .parameter_values(&ids)
                    .map_err(mlua::Error::external)?;
                for (id, value) in ids.into_iter().zip(values) {
                    loaded.initial_values.insert(id, value);
                }
            }
            if let Some(state_file) = spec.get::<Option<String>>("state_file")? {
                if loaded.state.is_some() {
                    return Err(mlua::Error::external(
                        "VST3 configuration cannot provide both state and state_file",
                    ));
                }
                let path = PathBuf::from(state_file);
                let path = if path.is_absolute() {
                    path
                } else {
                    vst3_root.join(path)
                };
                let metadata = std::fs::metadata(&path).map_err(mlua::Error::external)?;
                const MAX_VST3_STATE_BYTES: u64 = 65 * 1024 * 1024;
                if metadata.len() > MAX_VST3_STATE_BYTES {
                    return Err(mlua::Error::external(format!(
                        "VST3 state file exceeds the {} MiB limit",
                        MAX_VST3_STATE_BYTES / 1024 / 1024
                    )));
                }
                let bytes = std::fs::read(path).map_err(mlua::Error::external)?;
                loaded.state = Some(match crate::vst3::PluginState::from_bytes(&bytes) {
                    Ok(state) => {
                        state
                            .validate(&loaded.descriptor)
                            .map_err(mlua::Error::external)?;
                        state.state
                    }
                    Err(error) if error == "not a Meldritch VST3 state file" => bytes,
                    Err(error) => return Err(mlua::Error::external(error)),
                });
                let instance =
                    crate::vst3::Instance::new(&loaded, 48_000.0).map_err(mlua::Error::external)?;
                let ids = loaded
                    .parameters
                    .iter()
                    .map(|parameter| parameter.id)
                    .collect::<Vec<_>>();
                let values = instance
                    .parameter_values(&ids)
                    .map_err(mlua::Error::external)?;
                for (id, value) in ids.into_iter().zip(values) {
                    loaded.initial_values.insert(id, value);
                }
            }
            if spec.get::<Option<bool>>("editor")?.unwrap_or(false) {
                let editor = Arc::new(crate::vst3::EditorControl::default());
                registered_editor_controls
                    .borrow_mut()
                    .push(Arc::clone(&editor));
                loaded.editor = Some(editor);
            }
            lua.create_userdata(LuaVst3(Arc::new(loaded)))
        })
        .map_err(|e| e.to_string())?;
    meldritch.set("_vst3", vst3).map_err(|e| e.to_string())?;
    let patch_bank_root = project_root.to_path_buf();
    let vst3_patch_bank = lua
        .create_function(move |lua, spec: Table| {
            let selector: String = spec.get("plugin")?;
            let paths = lua_vst3_paths(&spec, &patch_bank_root)?;
            let descriptor =
                crate::vst3::resolve(&selector, &paths).map_err(mlua::Error::external)?;
            let directory = PathBuf::from(spec.get::<String>("patch_bank")?);
            let directory = if directory.is_absolute() {
                directory
            } else {
                patch_bank_root.join(directory)
            };
            let bank = crate::vst3::PatchBank::read(&directory, &descriptor)
                .map_err(mlua::Error::external)?;
            let patches = lua.create_table()?;
            for (index, patch) in bank.patches.iter().enumerate() {
                let item = lua.create_table()?;
                item.set("id", patch.id.as_str())?;
                item.set("name", patch.name.as_str())?;
                item.set(
                    "file",
                    directory.join(&patch.file).to_string_lossy().as_ref(),
                )?;
                patches.set(index + 1, item)?;
            }
            Ok(patches)
        })
        .map_err(|e| e.to_string())?;
    meldritch
        .set("_vst3_patch_bank", vst3_patch_bank)
        .map_err(|e| e.to_string())?;
    let discovery_root = project_root.to_path_buf();
    let vst3_plugins = lua
        .create_function(move |lua, paths: Option<Table>| {
            let paths = lua_path_list(paths, &discovery_root)?;
            let plugins = crate::vst3::discover(&paths).map_err(mlua::Error::external)?;
            let result = lua.create_table()?;
            for (index, plugin) in plugins.iter().enumerate() {
                result.set(index + 1, descriptor_table(lua, plugin)?)?;
            }
            Ok(result)
        })
        .map_err(|e| e.to_string())?;
    meldritch
        .set("vst3_plugins", vst3_plugins)
        .map_err(|e| e.to_string())?;
    let plaits_model = lua
        .create_function(|lua, name: String| {
            let model = crate::plaits::PlaitsModel::parse(&name).map_err(mlua::Error::external)?;
            lua.create_userdata(LuaPlaitsModel(model))
        })
        .map_err(|e| e.to_string())?;
    meldritch
        .set("_plaits_model", plaits_model)
        .map_err(|e| e.to_string())?;
    let subscriptions = SubscriptionRegistry::default();
    let sequencer_subscriptions = subscriptions.clone();
    let sequencer = lua
        .create_function(
            move |lua, (name, bpm, steps, resolution): (String, f64, usize, u32)| {
                lua.create_userdata(LuaSequencer {
                    control: SequencerControl::new(name, bpm, steps, resolution)
                        .map_err(mlua::Error::external)?,
                    subscriptions: sequencer_subscriptions.clone(),
                })
            },
        )
        .map_err(|e| e.to_string())?;
    meldritch
        .set("_sequencer", sequencer)
        .map_err(|e| e.to_string())?;
    let tempo = lua
        .create_function(|lua, native: AnyUserData| {
            let native = native.borrow::<LuaSequencer>()?;
            lua.create_userdata(LuaSequencerTempo(Arc::clone(&native.control)))
        })
        .map_err(|e| e.to_string())?;
    meldritch
        .set("_sequencer_tempo", tempo)
        .map_err(|e| e.to_string())?;
    let event_ui = lua
        .create_function(|lua, ()| {
            lua.create_userdata(LuaEventUiState(Arc::new(Default::default())))
        })
        .map_err(|e| e.to_string())?;
    meldritch
        .set("event_ui", event_ui)
        .map_err(|e| e.to_string())?;
    for library in libraries {
        let value: Table = lua
            .load(&library.source)
            .set_name(&library.source_name)
            .eval()
            .map_err(|error| format!("load Lua library '{}': {error}", library.id))?;
        let parts = library.id.split('.').collect::<Vec<_>>();
        let Some((first, rest)) = parts.split_first() else {
            return Err("Lua library identifier must not be empty".into());
        };
        let mut namespace: Table = lua
            .globals()
            .get(*first)
            .map_err(|error| format!("Lua library '{}' namespace: {error}", library.id))?;
        for part in &rest[..rest.len().saturating_sub(1)] {
            let child = namespace
                .get::<Option<Table>>(*part)
                .map_err(|error| format!("Lua library '{}' namespace: {error}", library.id))?
                .unwrap_or(lua.create_table().map_err(|error| error.to_string())?);
            namespace
                .set(*part, child.clone())
                .map_err(|error| error.to_string())?;
            namespace = child;
        }
        let leaf = rest.last().ok_or_else(|| {
            format!(
                "Lua library identifier '{}' has no namespace member",
                library.id
            )
        })?;
        namespace
            .set(*leaf, value)
            .map_err(|error| error.to_string())?;
    }
    let mut table: Table = lua.load(script).eval().map_err(|e| e.to_string())?;
    if let Some(finalize) = table
        .get::<Option<Function>>("_finalize")
        .map_err(|e| e.to_string())?
    {
        table = finalize.call(table.clone()).map_err(|e| e.to_string())?;
    }
    let mut graph = graph_from_table(table.clone())?;
    let definitions: Table = meldritch
        .get("_subpatches")
        .map_err(|e| format!("subpatch definitions: {e}"))?;
    for pair in definitions.pairs::<String, Table>() {
        let (name, definition) = pair.map_err(|e| e.to_string())?;
        let inputs = external_inputs(&definition)?;
        let outputs = external_ports(&definition, "external_outputs")?;
        let parameters = external_parameters(&definition)?;
        graph.subpatches.insert(
            name,
            Subpatch {
                graph: graph_from_table(definition)?,
                inputs,
                outputs,
                parameters,
            },
        );
    }
    let (screen_specs, lifecycle) = screen_runtime(&table)?;
    drop(definitions);
    drop(meldritch);
    let web_application = web_applications
        .borrow()
        .first()
        .map(|application| application.borrow().clone());
    Ok(Program {
        graph,
        events: EventOwner {
            runtime: EventRuntime::new(subscriptions, screen_specs, lifecycle),
            _root: table,
            lua,
            web_application,
            web_runtime: None,
            editor_controls: editor_controls.borrow().clone(),
            editor_sessions: Vec::new(),
        },
    })
}

fn screen_runtime(root: &Table) -> Result<(Vec<ScreenSubscription>, Vec<ScreenLifecycle>), String> {
    let screens: Table = root.get("screens").map_err(|e| e.to_string())?;
    let mut result = Vec::new();
    let mut lifecycle = Vec::new();
    for screen in screens.sequence_values::<Table>() {
        let screen = screen.map_err(|e| e.to_string())?;
        let screen_id: String = screen.get("id").map_err(|e| e.to_string())?;
        lifecycle.push(ScreenLifecycle {
            screen: screen_id.clone(),
            mount: screen.get("mount_callback").map_err(|e| e.to_string())?,
            unmount: screen.get("unmount_callback").map_err(|e| e.to_string())?,
        });
        let subscriptions: Table = screen.get("subscriptions").map_err(|e| e.to_string())?;
        for subscription in subscriptions.sequence_values::<Table>() {
            let subscription = subscription.map_err(|e| e.to_string())?;
            let native: AnyUserData = subscription.get("native").map_err(|e| e.to_string())?;
            let native = native.borrow::<LuaSequencer>().map_err(|e| e.to_string())?;
            let name: String = subscription.get("event").map_err(|e| e.to_string())?;
            let kind = EventKind::parse(&name).ok_or_else(|| format!("unknown event '{name}'"))?;
            if !native.control.event_source().supports(kind) {
                return Err(format!(
                    "source '{}' does not produce event '{name}'",
                    native.control.event_source().name()
                ));
            }
            result.push(ScreenSubscription {
                screen: screen_id.clone(),
                source: Arc::downgrade(native.control.event_source()),
                kind,
                callback: subscription.get("callback").map_err(|e| e.to_string())?,
            });
        }
    }
    Ok((result, lifecycle))
}

fn external_inputs(table: &Table) -> Result<Vec<ExternalInput>, String> {
    let inputs: Table = table.get("external_inputs").map_err(|e| e.to_string())?;
    inputs
        .sequence_values::<Table>()
        .map(|item| {
            let item = item.map_err(|e| e.to_string())?;
            let destinations: Table = item.get("destinations").map_err(|e| e.to_string())?;
            Ok(ExternalInput {
                name: item.get("name").map_err(|e| e.to_string())?,
                destinations: destinations
                    .sequence_values::<Table>()
                    .map(|target| endpoint(target.map_err(|e| e.to_string())?))
                    .collect::<Result<Vec<_>, _>>()?,
            })
        })
        .collect()
}

fn external_parameters(table: &Table) -> Result<Vec<ExternalParameter>, String> {
    let parameters: Table = table
        .get("external_parameters")
        .map_err(|e| e.to_string())?;
    parameters
        .sequence_values::<Table>()
        .map(|item| {
            let item = item.map_err(|e| e.to_string())?;
            Ok(ExternalParameter {
                name: item.get("name").map_err(|e| e.to_string())?,
                target: ParameterId::new(
                    item.get::<String>("module").map_err(|e| e.to_string())?,
                    item.get::<String>("parameter").map_err(|e| e.to_string())?,
                ),
            })
        })
        .collect()
}

fn external_ports(table: &Table, field: &str) -> Result<Vec<ExternalPort>, String> {
    let ports: Table = table.get(field).map_err(|e| format!("{field}: {e}"))?;
    ports
        .sequence_values::<Table>()
        .map(|item| {
            let item = item.map_err(|e| e.to_string())?;
            Ok(ExternalPort {
                name: item.get("name").map_err(|e| e.to_string())?,
                endpoint: endpoint(item.get("endpoint").map_err(|e| e.to_string())?)?,
            })
        })
        .collect()
}

fn surface_color(table: &Table, field: &str, fallback: [u8; 3]) -> Result<[u8; 3], String> {
    let Some(color) = table
        .get::<Option<Table>>(field)
        .map_err(|e| format!("surface {field}: {e}"))?
    else {
        return Ok(fallback);
    };
    Ok([
        color.get(1).map_err(|e| e.to_string())?,
        color.get(2).map_err(|e| e.to_string())?,
        color.get(3).map_err(|e| e.to_string())?,
    ])
}

fn surface_action(value: Option<Table>) -> Result<Option<SurfaceAction>, String> {
    let Some(action) = value else { return Ok(None) };
    if let Some(command) = action
        .get::<Option<String>>("command")
        .map_err(|e| e.to_string())?
    {
        return Ok(Some(SurfaceAction::Command(command)));
    }
    if let Some(control) = action
        .get::<Option<String>>("control")
        .map_err(|e| e.to_string())?
    {
        return Ok(Some(SurfaceAction::Control {
            id: control,
            value: action.get("value").map_err(|e| e.to_string())?,
        }));
    }
    if let Some(page) = action
        .get::<Option<String>>("page")
        .map_err(|e| e.to_string())?
    {
        return Ok(Some(SurfaceAction::Page(page)));
    }
    if action
        .get::<Option<bool>>("refresh")
        .map_err(|e| e.to_string())?
        == Some(true)
    {
        return Ok(Some(SurfaceAction::Refresh));
    }
    Err("surface action requires command, control/value, page, or refresh=true".into())
}

fn control_surfaces(table: &Table) -> Result<Vec<ControlSurface>, String> {
    let surfaces: Table = table.get("_control_surfaces").map_err(|e| e.to_string())?;
    surfaces
        .sequence_values::<Table>()
        .map(|surface| {
            let surface = surface.map_err(|e| e.to_string())?;
            let pages: Table = surface.get("pages").map_err(|e| e.to_string())?;
            let pages = pages
                .sequence_values::<Table>()
                .map(|page| {
                    let page = page.map_err(|e| e.to_string())?;
                    let buttons: Table = page.get("buttons").map_err(|e| e.to_string())?;
                    let buttons = buttons
                        .sequence_values::<Table>()
                        .map(|button| {
                            let button = button.map_err(|e| e.to_string())?;
                            let mode = match button
                                .get::<Option<String>>("mode")
                                .map_err(|e| e.to_string())?
                                .as_deref()
                                .unwrap_or("momentary")
                            {
                                "momentary" => SurfaceButtonMode::Momentary,
                                "toggle" => SurfaceButtonMode::Toggle,
                                other => {
                                    return Err(format!("unknown surface button mode '{other}'"));
                                }
                            };
                            Ok(SurfaceButton {
                                id: button.get("id").map_err(|e| e.to_string())?,
                                index: button.get("index").map_err(|e| e.to_string())?,
                                label: button.get("label").map_err(|e| e.to_string())?,
                                icon: button.get("icon").map_err(|e| e.to_string())?,
                                color: surface_color(&button, "color", [20, 20, 20])?,
                                active_color: surface_color(&button, "active_color", [0, 180, 80])?,
                                mode,
                                press: surface_action(
                                    button.get("press").map_err(|e| e.to_string())?,
                                )?,
                                release: surface_action(
                                    button.get("release").map_err(|e| e.to_string())?,
                                )?,
                            })
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    Ok(ControlPage {
                        id: page.get("id").map_err(|e| e.to_string())?,
                        buttons,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(ControlSurface {
                id: surface.get("id").map_err(|e| e.to_string())?,
                device: surface
                    .get::<Option<String>>("device")
                    .map_err(|e| e.to_string())?
                    .unwrap_or_else(|| "stream_deck_xl".into()),
                initial_page: surface.get("initial_page").map_err(|e| e.to_string())?,
                pages,
            })
        })
        .collect()
}

fn graph_from_table(table: Table) -> Result<Graph, String> {
    let mut graph = Graph {
        control_surfaces: control_surfaces(&table)?,
        ..Graph::default()
    };
    let devices: Table = table
        .get("_devices")
        .map_err(|e| format!("graph devices: {e}"))?;
    graph.devices.audio_output = devices
        .get::<Option<String>>("audio_output")
        .map_err(|e| format!("audio_output device: {e}"))?;
    graph.devices.midi_input = devices
        .get::<Option<String>>("midi_input")
        .map_err(|e| format!("midi_input device: {e}"))?;
    let midi_controls: Option<Table> = devices
        .get("midi_controls")
        .map_err(|e| format!("midi_controls devices: {e}"))?;
    graph.devices.midi_controls = match midi_controls {
        Some(controls) => controls
            .sequence_values::<String>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("midi_controls devices: {e}"))?,
        None => Vec::new(),
    };
    graph.devices.apc_mini = devices
        .get::<Option<String>>("apc_mini")
        .map_err(|e| format!("apc_mini device: {e}"))?;
    if let Some(board) = table
        .get::<Option<Table>>("apc_value_board")
        .map_err(|e| e.to_string())?
    {
        let ids = |field: &str| -> Result<[String; 8], String> {
            let values = board
                .get::<Table>(field)
                .map_err(|e| e.to_string())?
                .sequence_values::<String>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            values
                .try_into()
                .map_err(|_| format!("APC ValueSequencer {field} requires eight control IDs"))
        };
        graph.apc_value_board = Some(crate::model::ApcValueBoard {
            values: ids("values")?,
            enabled: ids("enabled")?,
            alternate: if board.get::<Option<Table>>("alternate_values").map_err(|e| e.to_string())?.is_some() {
                Some((ids("alternate_values")?, ids("alternate_enabled")?))
            } else { None },
            bank: board.get("bank").map_err(|e| e.to_string())?,
            master: board.get("master").map_err(|e| e.to_string())?,
            grid: board.get::<Option<Table>>("grid").map_err(|e| e.to_string())?
                .map(|grid| grid.sequence_values::<String>().collect::<Result<Vec<_>, _>>())
                .transpose().map_err(|e| e.to_string())?.unwrap_or_default(),
        });
    }
    let automations: Table = table.get("automations").map_err(|e| e.to_string())?;
    for automation in automations.sequence_values::<Table>() {
        let automation = automation.map_err(|e| e.to_string())?;
        let native: AnyUserData = automation.get("native").map_err(|e| e.to_string())?;
        let native = native.borrow::<LuaSequencer>().map_err(|e| e.to_string())?;
        let interpolation: String = automation.get("interpolation").map_err(|e| e.to_string())?;
        let points: Table = automation.get("points").map_err(|e| e.to_string())?;
        let mut parsed = Vec::new();
        for point in points.sequence_values::<Table>() {
            let point = point.map_err(|e| e.to_string())?;
            parsed.push((
                point.get::<u64>(1).map_err(|e| e.to_string())?,
                point.get::<f64>(2).map_err(|e| e.to_string())?,
            ));
        }
        graph.automations.push(Automation {
            sequencer: Arc::clone(&native.control),
            control_id: automation.get("target").map_err(|e| e.to_string())?,
            interpolation: match interpolation.as_str() {
                "step" => AutomationInterpolation::Step,
                "linear" => AutomationInterpolation::Linear,
                "smooth" => AutomationInterpolation::Smooth,
                _ => {
                    return Err(format!(
                        "unknown automation interpolation '{interpolation}'"
                    ));
                }
            },
            points: parsed,
        });
    }
    if let Some(performance) = table
        .get::<Option<Table>>("performance")
        .map_err(|e| e.to_string())?
    {
        let native: AnyUserData = performance.get("native").map_err(|e| e.to_string())?;
        let native = native.borrow::<LuaSequencer>().map_err(|e| e.to_string())?;
        graph.performance = Some(Performance {
            layout: performance.get("layout").map_err(|e| e.to_string())?,
            sequencer: Arc::clone(&native.control),
            key_bindings: performance
                .get::<Table>("keys")
                .map_err(|e| e.to_string())?
                .pairs::<String, String>()
                .map(|pair| {
                    pair.map(|(key, command)| crate::model::PerformanceBinding { key, command })
                        .map_err(|e| e.to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            apc: performance
                .get::<Option<Table>>("apc")
                .map_err(|e| e.to_string())?
                .map(|apc| {
                    let array = |field: &str, count: usize| -> Result<Vec<String>, String> {
                        apc.get::<Table>(field)
                            .map_err(|e| e.to_string())?
                            .sequence_values::<String>()
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| e.to_string())
                            .and_then(|v| {
                                if v.len() == count {
                                    Ok(v)
                                } else {
                                    Err(format!("APC {field} requires {count} entries"))
                                }
                            })
                    };
                    let pages = array("pages", 2)?;
                    let rows = array("performance_rows", 8)?;
                    let scene_patterns = match apc
                        .get::<Option<Table>>("scenes")
                        .map_err(|e| e.to_string())?
                    {
                        Some(scenes) => {
                            let names = native.control.pattern_names();
                            scenes
                                .sequence_values::<String>()
                                .map(|name| {
                                    let name = name.map_err(|e| e.to_string())?;
                                    names
                                        .iter()
                                        .position(|candidate| candidate == &name)
                                        .ok_or_else(|| {
                                            format!("APC scene targets unknown scene '{name}'")
                                        })
                                })
                                .collect::<Result<Vec<_>, String>>()?
                        }
                        None => Vec::new(),
                    };
                    if scene_patterns.len() > 8 {
                        return Err("APC scenes accepts at most 8 scene names".into());
                    }
                    let faders = array("faders", 8)?;
                    let fader_banks = match apc
                        .get::<Option<Table>>("fader_banks")
                        .map_err(|e| e.to_string())?
                    {
                        Some(banks) => {
                            let parsed = banks
                                .sequence_values::<Table>()
                                .map(|bank| {
                                    let values = bank
                                        .map_err(|e| e.to_string())?
                                        .sequence_values::<String>()
                                        .collect::<Result<Vec<_>, _>>()
                                        .map_err(|e| e.to_string())?;
                                    if values.len() != 8 {
                                        return Err(
                                            "each APC fader bank requires 8 entries".to_string()
                                        );
                                    }
                                    Ok(values.try_into().unwrap())
                                })
                                .collect::<Result<Vec<[String; 8]>, String>>()?;
                            if parsed.is_empty() {
                                return Err("APC fader_banks must not be empty".into());
                            }
                            parsed
                        }
                        None => vec![faders.clone().try_into().unwrap()],
                    };
                    let optional_array = |field: &str| -> Result<[String; 8], String> {
                        match apc.get::<Option<Table>>(field).map_err(|e| e.to_string())? {
                            Some(_) => array(field, 8).map(|values| values.try_into().unwrap()),
                            None => Ok(std::array::from_fn(|_| String::new())),
                        }
                    };
                    let master_control: String = apc
                        .get("master")
                        .map_err(|_| "APC mapping requires a master volume control".to_string())?;
                    let piano_roll = apc
                        .get::<Option<Table>>("piano_roll")
                        .map_err(|e| e.to_string())?
                        .map(|roll| {
                            let track_names = native.control.track_names();
                            let track = |name: String| {
                                track_names
                                    .iter()
                                    .position(|candidate| candidate == &name)
                                    .ok_or_else(|| {
                                        format!("APC piano roll targets unknown track '{name}'")
                                    })
                            };
                            let drums = roll
                                .get::<Table>("drums")
                                .map_err(|e| e.to_string())?
                                .sequence_values::<String>()
                                .map(|name| name.map_err(|e| e.to_string()).and_then(track))
                                .collect::<Result<Vec<_>, _>>()?;
                            let scale = roll
                                .get::<Table>("scale")
                                .map_err(|e| e.to_string())?
                                .sequence_values::<u8>()
                                .collect::<Result<Vec<_>, _>>()
                                .map_err(|e| e.to_string())?;
                            if drums.len() != 3 || scale.len() != 5 {
                                return Err(
                                    "APC piano_roll requires three drums and five scale degrees"
                                        .into(),
                                );
                            }
                            native
                                .control
                                .set_key_root(roll.get("root").map_err(|e| e.to_string())?)?;
                            let melodic_track =
                                track(roll.get("track").map_err(|e| e.to_string())?)?;
                            native.control.set_key_track(melodic_track)?;
                            native.control.select_track(melodic_track)?;
                            Ok::<_, String>(crate::model::ApcPianoRoll {
                                drum_tracks: drums.try_into().unwrap(),
                                melodic_track,
                                scale: scale.try_into().unwrap(),
                            })
                        })
                        .transpose()?;
                    Ok::<_, String>(crate::model::ApcMapping {
                        pages: pages.try_into().unwrap(),
                        performance_rows: rows.try_into().unwrap(),
                        scene_patterns,
                        scene_quantization: apc
                            .get::<Option<usize>>("scene_quantization")
                            .map_err(|e| e.to_string())?
                            .unwrap_or(16)
                            .max(1),
                        fader_controls: faders.try_into().unwrap(),
                        fader_banks,
                        fader_bank: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        master_control,
                        piano_roll,
                        track_button_commands: optional_array("track_buttons")?,
                        scene_button_commands: optional_array("scene_buttons")?,
                    })
                })
                .transpose()?,
            project_file: performance.get("project_file").map_err(|e| e.to_string())?,
            control_focus: performance
                .get::<Option<Table>>("focus")
                .map_err(|e| e.to_string())?
                .map(|focus| {
                    let controls = focus
                        .get::<Table>("controls")
                        .map_err(|e| e.to_string())?
                        .sequence_values::<String>()
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| e.to_string())?;
                    let midi_ccs = focus
                        .get::<Option<Table>>("midi")
                        .map_err(|e| e.to_string())?
                        .map(|mappings| {
                            mappings
                                .sequence_values::<Table>()
                                .map(|mapping| {
                                    let mapping = mapping.map_err(|e| e.to_string())?;
                                    Ok(crate::model::FocusMidiCc {
                                        channel: mapping
                                            .get("channel")
                                            .map_err(|e| e.to_string())?,
                                        number: mapping.get("cc").map_err(|e| e.to_string())?,
                                    })
                                })
                                .collect::<Result<Vec<_>, String>>()
                        })
                        .transpose()?
                        .unwrap_or_default();
                    Ok::<_, String>(crate::model::ControlFocus { controls, midi_ccs })
                })
                .transpose()?,
        });
    }
    let actions: Table = table.get("actions").map_err(|e| e.to_string())?;
    for action in actions.sequence_values::<Table>() {
        let action = action.map_err(|e| e.to_string())?;
        let native: AnyUserData = action.get("native").map_err(|e| e.to_string())?;
        let native = native.borrow::<LuaSequencer>().map_err(|e| e.to_string())?;
        let kind: String = action.get("action").map_err(|e| e.to_string())?;
        graph.actions.push(Action {
            label: action.get("label").map_err(|e| e.to_string())?,
            sequencer: Arc::clone(&native.control),
            action: match kind.as_str() {
                "start" => crate::model::TransportAction::Start,
                "stop" => crate::model::TransportAction::Stop,
                "restart" => crate::model::TransportAction::Restart,
                _ => return Err(format!("unknown transport action '{kind}'")),
            },
        });
    }
    let midi_buttons: Table = table.get("midi_buttons").map_err(|e| e.to_string())?;
    for button in midi_buttons.sequence_values::<Table>() {
        let button = button.map_err(|e| e.to_string())?;
        let message: String = button.get("message").map_err(|e| e.to_string())?;
        let edge: String = button.get("edge").map_err(|e| e.to_string())?;
        graph.midi_buttons.push(MidiButton {
            name: button.get("name").map_err(|e| e.to_string())?,
            message: match message.as_str() {
                "note" => MidiButtonMessage::Note,
                "cc" => MidiButtonMessage::ControlChange,
                "program" => MidiButtonMessage::ProgramChange,
                _ => return Err(format!("unknown MIDI button message '{message}'")),
            },
            channel: button.get("channel").map_err(|e| e.to_string())?,
            number: button.get("number").map_err(|e| e.to_string())?,
            edge: match edge.as_str() {
                "press" => MidiButtonEdge::Press,
                "release" => MidiButtonEdge::Release,
                _ => return Err(format!("unknown MIDI button edge '{edge}'")),
            },
            action_label: button.get("action_label").map_err(|e| e.to_string())?,
        });
    }
    let midi_packets: Table = table.get("midi_packets").map_err(|e| e.to_string())?;
    for packet in midi_packets.sequence_values::<Table>() {
        let packet = packet.map_err(|e| e.to_string())?;
        let bytes: Table = packet.get("bytes").map_err(|e| e.to_string())?;
        graph.midi_packets.push(MidiPacket {
            name: packet.get("name").map_err(|e| e.to_string())?,
            bytes: bytes
                .sequence_values::<u8>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("raw MIDI packet bytes: {e}"))?,
            action_label: packet.get("action_label").map_err(|e| e.to_string())?,
        });
    }
    let screens: Table = table.get("screens").map_err(|e| e.to_string())?;
    for screen in screens.sequence_values::<Table>() {
        let screen = screen.map_err(|e| e.to_string())?;
        let widgets: Table = screen.get("widgets").map_err(|e| e.to_string())?;
        let mut parsed = Vec::new();
        for widget in widgets.sequence_values::<Table>() {
            let widget = widget.map_err(|e| e.to_string())?;
            let kind: String = widget.get("kind").map_err(|e| e.to_string())?;
            parsed.push(match kind.as_str() {
                "label" => Widget::Label(widget.get("text").map_err(|e| e.to_string())?),
                "control" => Widget::Control {
                    label: widget.get("label").map_err(|e| e.to_string())?,
                    control_id: widget.get("control_id").map_err(|e| e.to_string())?,
                },
                "link" => Widget::Link {
                    label: widget.get("label").map_err(|e| e.to_string())?,
                    screen_id: widget.get("screen_id").map_err(|e| e.to_string())?,
                },
                "button" => Widget::Button {
                    label: widget.get("label").map_err(|e| e.to_string())?,
                    control_id: widget.get("control_id").map_err(|e| e.to_string())?,
                    value: widget.get("value").map_err(|e| e.to_string())?,
                },
                "value_sequencer" => {
                    let ids = |field: &str| -> Result<[String; 8], String> {
                        let values = widget
                            .get::<Table>(field)
                            .map_err(|e| e.to_string())?
                            .sequence_values::<String>()
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| e.to_string())?;
                        values.try_into().map_err(|_| {
                            format!("ValueSequencer TUI {field} requires eight controls")
                        })
                    };
                    Widget::ValueSequencer {
                        values: ids("values")?,
                        enabled: ids("enabled")?,
                        length: widget.get("length").map_err(|e| e.to_string())?,
                        looped: widget.get("looped").map_err(|e| e.to_string())?,
                    }
                }
                "drum_grid" => {
                    let lanes: Table = widget.get("lanes").map_err(|e| e.to_string())?;
                    let lanes = lanes.sequence_values::<Table>().map(|lane| {
                        let lane = lane.map_err(|e| e.to_string())?;
                        let label = lane.get::<String>("label").map_err(|e| e.to_string())?;
                        let ids: Table = lane.get("controls").map_err(|e| e.to_string())?;
                        let ids = ids.sequence_values::<String>().collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
                        Ok((label, ids))
                    }).collect::<Result<Vec<_>, String>>()?;
                    Widget::DrumGrid { lanes }
                }
                "choice" => {
                    let choices: Table = widget.get("choices").map_err(|e| e.to_string())?;
                    let choices = choices.sequence_values::<Table>().map(|choice| {
                        let choice = choice.map_err(|e| e.to_string())?;
                        Ok((choice.get::<String>("label").map_err(|e| e.to_string())?,
                            choice.get::<f64>("value").map_err(|e| e.to_string())?))
                    }).collect::<Result<Vec<_>, String>>()?;
                    Widget::Choice {
                        label: widget.get("label").map_err(|e| e.to_string())?,
                        control_id: widget.get("control_id").map_err(|e| e.to_string())?,
                        choices,
                    }
                }
                "performance_controls" => Widget::PerformanceControls,
                "control_focus" => Widget::ControlFocus,
                "performance_status" => Widget::PerformanceStatus,
                "arrangement_status" => Widget::ArrangementStatus,
                "pattern_grid" => Widget::PatternGrid,
                "transport_status" => Widget::TransportStatus,
                "performance_surface" => {
                    let tracks: Table = widget.get("tracks").map_err(|e| e.to_string())?;
                    let tracks = tracks
                        .sequence_values::<Table>()
                        .map(|track| {
                            let track = track.map_err(|e| e.to_string())?;
                            let controls = track
                                .get::<Option<Table>>("controls")
                                .map_err(|e| e.to_string())?
                                .map(|values| {
                                    values
                                        .sequence_values::<String>()
                                        .collect::<Result<Vec<_>, _>>()
                                        .map_err(|e| e.to_string())
                                })
                                .transpose()?
                                .unwrap_or_default();
                            Ok::<_, String>(PerformanceTrackView {
                                label: track.get("label").map_err(|e| e.to_string())?,
                                volume_control: track.get("volume").map_err(|e| e.to_string())?,
                                control_ids: controls,
                                color: track.get("color").map_err(|e| e.to_string())?,
                                melodic: track
                                    .get::<Option<bool>>("melodic")
                                    .map_err(|e| e.to_string())?
                                    .unwrap_or(false),
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Widget::PerformanceSurface(PerformanceSurface {
                        title: widget.get("title").map_err(|e| e.to_string())?,
                        theme: widget.get("theme").map_err(|e| e.to_string())?,
                        tracks,
                        event_state: widget
                            .get::<Option<AnyUserData>>("events")
                            .map_err(|e| e.to_string())?
                            .map(|state| {
                                state
                                    .borrow::<LuaEventUiState>()
                                    .map(|state| Arc::clone(&state.0))
                                    .map_err(|e| e.to_string())
                            })
                            .transpose()?,
                    })
                }
                "event_activity" => {
                    let state: AnyUserData = widget.get("events").map_err(|e| e.to_string())?;
                    Widget::EventActivity {
                        label: widget.get("label").map_err(|e| e.to_string())?,
                        state: Arc::clone(
                            &state
                                .borrow::<LuaEventUiState>()
                                .map_err(|e| e.to_string())?
                                .0,
                        ),
                    }
                }
                other => return Err(format!("unknown screen widget '{other}'")),
            });
        }
        graph.screens.push(Screen {
            id: screen.get("id").map_err(|e| e.to_string())?,
            title: screen.get("title").map_err(|e| e.to_string())?,
            widgets: parsed,
            instructions: screen
                .get::<Option<Vec<String>>>("instructions")
                .map_err(|e| e.to_string())?
                .unwrap_or_default(),
        });
    }
    if let Some(navigation) = table
        .get::<Option<Table>>("_navigation")
        .map_err(|e| e.to_string())?
    {
        let events: Table = navigation.get("events").map_err(|e| e.to_string())?;
        let events = events
            .sequence_values::<Table>()
            .map(|event| {
                let event = event.map_err(|e| e.to_string())?;
                Ok(NavigationEvent {
                    name: event.get("name").map_err(|e| e.to_string())?,
                    from: event.get("from").map_err(|e| e.to_string())?,
                    to: event.get("to").map_err(|e| e.to_string())?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let bindings: Table = navigation.get("bindings").map_err(|e| e.to_string())?;
        let bindings = bindings
            .sequence_values::<Table>()
            .map(|binding| {
                let binding = binding.map_err(|e| e.to_string())?;
                Ok(NavigationBinding {
                    key: binding.get("key").map_err(|e| e.to_string())?,
                    event: binding.get("event").map_err(|e| e.to_string())?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        graph.navigation = Some(Navigation {
            initial: navigation.get("initial").map_err(|e| e.to_string())?,
            events,
            bindings,
        });
    }
    let modules: Table = table
        .get("modules")
        .map_err(|e| format!("graph.modules: {e}"))?;
    for item in modules.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        let values: Table = item.get("values").map_err(|e| e.to_string())?;
        let mut params = BTreeMap::new();
        for pair in values.pairs::<String, f64>() {
            let (name, value) = pair.map_err(|e| e.to_string())?;
            params.insert(name, value);
        }
        let runtime = match item
            .get::<Option<AnyUserData>>("runtime")
            .map_err(|e| e.to_string())?
        {
            None => ModuleRuntime::Contract,
            Some(value) if value.is::<LuaSample>() => ModuleRuntime::Sample(Arc::clone(
                &value.borrow::<LuaSample>().map_err(|e| e.to_string())?.0,
            )),
            Some(value) if value.is::<LuaSequencerTrack>() => {
                let value = value
                    .borrow::<LuaSequencerTrack>()
                    .map_err(|e| e.to_string())?;
                ModuleRuntime::SequencerTrack {
                    sequencer: Arc::clone(&value.sequencer),
                    track: value.track,
                }
            }
            Some(value) if value.is::<LuaSequencerTempo>() => {
                ModuleRuntime::SequencerTempo(Arc::clone(
                    &value
                        .borrow::<LuaSequencerTempo>()
                        .map_err(|e| e.to_string())?
                        .0,
                ))
            }
            Some(value) if value.is::<LuaPlaitsModel>() => ModuleRuntime::Plaits(
                value
                    .borrow::<LuaPlaitsModel>()
                    .map_err(|e| e.to_string())?
                    .0,
            ),
            Some(value) if value.is::<LuaVst3>() => ModuleRuntime::Vst3(Arc::clone(
                &value.borrow::<LuaVst3>().map_err(|e| e.to_string())?.0,
            )),
            Some(_) => return Err("unknown module runtime payload".into()),
        };
        graph.modules.push(Module {
            id: item.get("id").map_err(|e| e.to_string())?,
            kind: item.get("kind").map_err(|e| e.to_string())?,
            values: params,
            runtime,
        });
    }
    let instances: Table = table
        .get("instances")
        .map_err(|e| format!("graph.instances: {e}"))?;
    for item in instances.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        let values: Table = item.get("values").map_err(|e| e.to_string())?;
        let mut params = BTreeMap::new();
        for pair in values.pairs::<String, f64>() {
            let (name, value) = pair.map_err(|e| e.to_string())?;
            params.insert(name, value);
        }
        graph.instances.push(SubpatchInstance {
            id: item.get("id").map_err(|e| e.to_string())?,
            definition: item.get("definition").map_err(|e| e.to_string())?,
            values: params,
        });
    }
    let connections: Table = table
        .get("connections")
        .map_err(|e| format!("graph.connections: {e}"))?;
    for item in connections.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        graph.connections.push(Connection {
            from: endpoint(item.get("from").map_err(|e| e.to_string())?)?,
            to: endpoint(item.get("to").map_err(|e| e.to_string())?)?,
        });
    }
    let normalizations: Table = table
        .get("normalizations")
        .map_err(|e| format!("graph.normalizations: {e}"))?;
    for item in normalizations.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        graph.normalizations.push(Connection {
            from: endpoint(item.get("from").map_err(|e| e.to_string())?)?,
            to: endpoint(item.get("to").map_err(|e| e.to_string())?)?,
        });
    }
    let controls: Table = table
        .get("controls")
        .map_err(|e| format!("graph.controls: {e}"))?;
    for item in controls.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        graph.controls.push(Control {
            id: item.get("id").map_err(|e| e.to_string())?,
            label: item.get("label").map_err(|e| e.to_string())?,
            target: ParameterId::new(
                item.get::<String>("module").map_err(|e| e.to_string())?,
                item.get::<String>("parameter").map_err(|e| e.to_string())?,
            ),
            additional_targets: item
                .get::<Option<Table>>("targets")
                .map_err(|e| e.to_string())?
                .map(|targets| {
                    targets
                        .sequence_values::<Table>()
                        .map(|target| {
                            let target = target.map_err(|e| e.to_string())?;
                            Ok(ParameterId::new(
                                target.get::<String>("module").map_err(|e| e.to_string())?,
                                target
                                    .get::<String>("parameter")
                                    .map_err(|e| e.to_string())?,
                            ))
                        })
                        .collect::<Result<Vec<_>, String>>()
                })
                .transpose()?
                .unwrap_or_default(),
            min: item.get("min").map_err(|e| e.to_string())?,
            max: item.get("max").map_err(|e| e.to_string())?,
            scale: match item
                .get::<Option<String>>("scale")
                .map_err(|e| e.to_string())?
                .as_deref()
            {
                None | Some("linear") => ControlScale::Linear,
                Some("log") => ControlScale::Logarithmic,
                Some(other) => return Err(format!("unknown control scale '{other}'")),
            },
            hidden: item
                .get::<Option<bool>>("hidden")
                .map_err(|e| e.to_string())?
                .unwrap_or(false),
        });
    }
    let midi_ccs: Table = table
        .get("midi_ccs")
        .map_err(|e| format!("graph.midi_ccs: {e}"))?;
    for item in midi_ccs.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        graph.midi_ccs.push(MidiCc {
            control_id: item.get("control_id").map_err(|e| e.to_string())?,
            channel: item.get("channel").map_err(|e| e.to_string())?,
            number: item.get("number").map_err(|e| e.to_string())?,
        });
    }
    let midi_notes: Table = table
        .get("note_bindings")
        .map_err(|e| format!("graph.note_bindings: {e}"))?;
    for item in midi_notes.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        graph.midi_notes.push(MidiNotes {
            channel: item.get("channel").map_err(|e| e.to_string())?,
            pitch_control_id: item.get("pitch_control_id").map_err(|e| e.to_string())?,
            gate_control_id: item.get("gate_control_id").map_err(|e| e.to_string())?,
            velocity_control_id: item.get("velocity_control_id").map_err(|e| e.to_string())?,
        });
    }
    let midi_poly: Table = table.get("poly_bindings").map_err(|e| e.to_string())?;
    for item in midi_poly.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        let voices: Table = item.get("voices").map_err(|e| e.to_string())?;
        let mut parsed = Vec::new();
        for voice in voices.sequence_values::<Table>() {
            let voice = voice.map_err(|e| e.to_string())?;
            parsed.push(MidiPolyVoice {
                pitch_control_id: voice.get("pitch").map_err(|e| e.to_string())?,
                gate_control_id: voice.get("gate").map_err(|e| e.to_string())?,
                velocity_control_id: voice.get("velocity").map_err(|e| e.to_string())?,
            });
        }
        graph.midi_poly.push(MidiPoly {
            channel: item.get("channel").map_err(|e| e.to_string())?,
            voices: parsed,
            overflow: match item
                .get::<Option<String>>("overflow")
                .map_err(|e| e.to_string())?
                .as_deref()
            {
                None => PolyOverflow::Reject,
                Some("steal_oldest") => PolyOverflow::StealOldest,
                Some(other) => return Err(format!("unknown polyphonic overflow policy '{other}'")),
            },
        });
    }
    let live_midi_inputs: Table = table
        .get("live_midi_inputs")
        .map_err(|e| format!("graph.live_midi_inputs: {e}"))?;
    for item in live_midi_inputs.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        graph.live_midi_inputs.push(LiveMidiInput {
            id: item.get("id").map_err(|e| e.to_string())?,
            channel: item.get("channel").map_err(|e| e.to_string())?,
        });
    }
    let live_midi_modules: Table = table
        .get("live_midi_modules")
        .map_err(|e| format!("graph.live_midi_modules: {e}"))?;
    for item in live_midi_modules.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        let id = item.get("id").map_err(|e| e.to_string())?;
        let kind = match item
            .get::<String>("kind")
            .map_err(|e| e.to_string())?
            .as_str()
        {
            "arpeggiator" => {
                let tempo: AnyUserData = item.get("tempo").map_err(|e| e.to_string())?;
                let tempo = Arc::clone(
                    &tempo
                        .borrow::<LuaSequencer>()
                        .map_err(|e| e.to_string())?
                        .control,
                );
                let mode = match item
                    .get::<String>("mode")
                    .map_err(|e| e.to_string())?
                    .as_str()
                {
                    "up" => meldritch_arp::Mode::Up,
                    "down" => meldritch_arp::Mode::Down,
                    "up_down" => meldritch_arp::Mode::UpDown,
                    "played" => meldritch_arp::Mode::Played,
                    "random" => meldritch_arp::Mode::Random,
                    other => return Err(format!("unknown live arpeggiator mode '{other}'")),
                };
                let config = meldritch_arp::Config {
                    mode,
                    octaves: item.get("octaves").map_err(|e| e.to_string())?,
                    rate: item.get("rate").map_err(|e| e.to_string())?,
                    gate: item.get("gate").map_err(|e| e.to_string())?,
                    restart_on_change: item.get("restart_on_change").map_err(|e| e.to_string())?,
                    seed: item.get("seed").map_err(|e| e.to_string())?,
                }
                .validate()
                .map_err(str::to_owned)?;
                LiveMidiModuleKind::Arpeggiator { tempo, config }
            }
            "key_lock" => {
                let scale = match item
                    .get::<String>("scale")
                    .map_err(|e| e.to_string())?
                    .as_str()
                {
                    "major" => meldritch_midi_utils::Scale::Major,
                    "minor" | "natural_minor" => meldritch_midi_utils::Scale::NaturalMinor,
                    "dorian" => meldritch_midi_utils::Scale::Dorian,
                    "mixolydian" => meldritch_midi_utils::Scale::Mixolydian,
                    "pentatonic" => meldritch_midi_utils::Scale::Pentatonic,
                    "chromatic" => meldritch_midi_utils::Scale::Chromatic,
                    other => return Err(format!("unknown key-lock scale '{other}'")),
                };
                let wrong_notes = match item
                    .get::<String>("wrong_notes")
                    .map_err(|e| e.to_string())?
                    .as_str()
                {
                    "suppress" => meldritch_midi_utils::WrongNotePolicy::Suppress,
                    "nearest" => meldritch_midi_utils::WrongNotePolicy::Nearest,
                    other => return Err(format!("unknown key-lock wrong-note policy '{other}'")),
                };
                let tie_break = match item
                    .get::<String>("tie_break")
                    .map_err(|e| e.to_string())?
                    .as_str()
                {
                    "down" => meldritch_midi_utils::TieBreak::Down,
                    "up" => meldritch_midi_utils::TieBreak::Up,
                    other => return Err(format!("unknown key-lock tie break '{other}'")),
                };
                LiveMidiModuleKind::KeyLock {
                    config: meldritch_midi_utils::KeyLockConfig {
                        scale,
                        wrong_notes,
                        tie_break,
                        initial_key: item.get("initial_key").map_err(|e| e.to_string())?,
                    },
                }
            }
            other => return Err(format!("unknown live MIDI module '{other}'")),
        };
        graph.live_midi_modules.push(LiveMidiModule { id, kind });
    }
    let live_midi_connections: Table = table
        .get("live_midi_connections")
        .map_err(|e| format!("graph.live_midi_connections: {e}"))?;
    for item in live_midi_connections.sequence_values::<Table>() {
        let item = item.map_err(|e| e.to_string())?;
        let source: Table = item.get("source").map_err(|e| e.to_string())?;
        let destination: Table = item.get("destination").map_err(|e| e.to_string())?;
        graph.live_midi_connections.push(LiveMidiConnection {
            source: live_midi_endpoint(source)?,
            destination: live_midi_endpoint(destination)?,
        });
    }
    if let Some(item) = table
        .get::<Option<Table>>("live_midi_note_source")
        .map_err(|e| e.to_string())?
    {
        let source: Table = item.get("source").map_err(|e| e.to_string())?;
        graph.live_midi_note_source = Some(LiveMidiNoteSource {
            source: live_midi_endpoint(source)?,
            sink_channel: item.get("sink_channel").map_err(|e| e.to_string())?,
        });
    }
    Ok(graph)
}

fn live_midi_endpoint(table: Table) -> Result<LiveMidiEndpoint, String> {
    Ok(LiveMidiEndpoint {
        node: table.get("node").map_err(|e| e.to_string())?,
        port: table.get("port").map_err(|e| e.to_string())?,
    })
}

fn endpoint(table: Table) -> Result<Endpoint, String> {
    Ok(Endpoint {
        module: table.get("module").map_err(|e| e.to_string())?,
        port: table.get("port").map_err(|e| e.to_string())?,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        HOST_API_VERSION, parse_midi_pitch, read, read_application_program_with_catalog,
        read_with_root, resolve_application,
    };
    use crate::compiler::{RenderDiagnostics, compile_at_rate};
    use crate::model::{MidiButtonEdge, MidiButtonMessage};
    use std::{fs, io::Cursor};

    #[test]
    fn public_host_api_reports_version_and_capabilities() {
        let graph = read(
            r#"
            assert(meldritch.host_api_version() == "1.0.0")
            local capabilities = {}
            for _, capability in ipairs(meldritch.host_capabilities()) do
              capabilities[capability.id] = capability.version
            end
            assert(capabilities["graph.core"] == "1.0.0")
            assert(capabilities["sequencer.persistence.v2"] == "1.0.0")
            assert(capabilities["ui.control-surfaces"] == "1.0.0")
            return meldritch.graph()
            "#,
        )
        .unwrap();
        assert!(graph.modules.is_empty());
    }

    #[test]
    fn application_manifest_is_checked_before_execution() {
        let root = std::env::temp_dir().join(format!(
            "meldritch-application-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("main.lua"),
            "error('must not execute during resolution')",
        )
        .unwrap();
        fs::write(
            root.join("application.json"),
            format!(
                r#"{{"name":"fixture","version":"1.0.0","entry":"main.lua","lua_host_api":"{HOST_API_VERSION}","capabilities":["graph.core"]}}"#
            ),
        )
        .unwrap();
        assert_eq!(resolve_application(&root).unwrap(), root.join("main.lua"));

        fs::write(
            root.join("application.json"),
            r#"{"name":"fixture","version":"1.0.0","entry":"main.lua","lua_host_api":"2.0.0","capabilities":[]}"#,
        )
        .unwrap();
        let error = resolve_application(&root).unwrap_err();
        assert!(error.contains("requires Lua host API 2.0.0"));

        fs::write(
            root.join("application.json"),
            r#"{"name":"fixture","version":"1.0.0","entry":"main.lua","lua_host_api":"1.0.0","capabilities":["future.feature"]}"#,
        )
        .unwrap();
        let error = resolve_application(&root).unwrap_err();
        assert!(error.contains("future.feature"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn application_libraries_are_explicit_validated_and_loaded_before_entry() {
        use sha2::{Digest, Sha256};

        let root = std::env::temp_dir().join(format!(
            "meldritch-library-catalog-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let application = root.join("application");
        let libraries = root.join("libraries");
        fs::create_dir_all(&application).unwrap();
        fs::create_dir_all(&libraries).unwrap();
        let library = "return { answer = 42 }";
        fs::write(libraries.join("example.lua"), library).unwrap();
        let digest = format!("{:x}", Sha256::digest(library.as_bytes()));
        fs::write(
            libraries.join("catalog.json"),
            format!(
                r#"{{"catalog_version":1,"libraries":[{{"id":"meldritch.example","version":"1.0.0","entry":"example.lua","lua_host_api":"1.0.0","sha256":"{digest}"}}]}}"#
            ),
        )
        .unwrap();
        fs::write(
            application.join("main.lua"),
            "assert(meldritch.example.answer == 42); return meldritch.graph()",
        )
        .unwrap();
        fs::write(
            application.join("application.json"),
            r#"{"name":"fixture","version":"1.0.0","entry":"main.lua","lua_host_api":"1.0.0","capabilities":["graph.core"],"libraries":["meldritch.example"]}"#,
        )
        .unwrap();
        let program = read_application_program_with_catalog(
            &application,
            Some(&libraries.join("catalog.json")),
        )
        .unwrap();
        assert!(program.graph().modules.is_empty());

        fs::write(
            application.join("application.json"),
            r#"{"name":"fixture","version":"1.0.0","entry":"main.lua","lua_host_api":"1.0.0","capabilities":["graph.core"],"libraries":["meldritch.missing"]}"#,
        )
        .unwrap();
        let error = match read_application_program_with_catalog(
            &application,
            Some(&libraries.join("catalog.json")),
        ) {
            Ok(_) => panic!("missing library unexpectedly loaded"),
            Err(error) => error,
        };
        assert!(error.contains("meldritch.missing"));
        assert!(error.contains("not present"));

        fs::write(
            application.join("main.lua"),
            "assert(meldritch.example == nil); return meldritch.graph()",
        )
        .unwrap();
        fs::write(
            application.join("application.json"),
            r#"{"name":"fixture","version":"1.0.0","entry":"main.lua","lua_host_api":"1.0.0","capabilities":["graph.core"]}"#,
        )
        .unwrap();
        let program = read_application_program_with_catalog(&application, None).unwrap();
        assert!(program.graph().modules.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn note_names_and_numeric_midi_pitches_are_validated_at_the_lua_boundary() {
        let lua = mlua::Lua::new();
        for (name, pitch) in [("C4", 60), ("F#3", 54), ("Bb2", 46), ("C-1", 0)] {
            assert_eq!(
                parse_midi_pitch(mlua::Value::String(lua.create_string(name).unwrap())).unwrap(),
                pitch
            );
        }
        assert_eq!(parse_midi_pitch(mlua::Value::Integer(127)).unwrap(), 127);
        assert!(parse_midi_pitch(mlua::Value::Integer(128)).is_err());
        assert!(parse_midi_pitch(mlua::Value::Number(60.5)).is_err());
        assert!(parse_midi_pitch(mlua::Value::String(lua.create_string("H4").unwrap())).is_err());
    }

    #[test]
    fn reads_expected_device_names_from_graph() {
        let graph = read(
            r#"
            local graph = meldritch.graph()
            graph:devices {
              audio_output = "Output Alpha",
              midi_input = "Input Beta",
              midi_controls = { "MicroLab", "MPK mini" },
            }
            return graph
            "#,
        )
        .unwrap();
        assert_eq!(graph.devices.audio_output.as_deref(), Some("Output Alpha"));
        assert_eq!(graph.devices.midi_input.as_deref(), Some("Input Beta"));
        assert_eq!(graph.devices.midi_controls, ["MicroLab", "MPK mini"]);
    }

    #[test]
    fn rejects_unknown_or_empty_device_preferences() {
        let unknown = read(
            r#"
            local graph = meldritch.graph()
            graph:devices { controller = "MicroLab" }
            return graph
            "#,
        )
        .unwrap_err();
        assert!(unknown.contains("unknown device role"));

        let empty = read(
            r#"
            local graph = meldritch.graph()
            graph:devices { midi_input = "" }
            return graph
            "#,
        )
        .unwrap_err();
        assert!(empty.contains("must be a nonempty string"));

        let empty_control = read(
            r#"
            local graph = meldritch.graph()
            graph:devices { midi_controls = { "MPK mini", "" } }
            return graph
            "#,
        )
        .unwrap_err();
        assert!(empty_control.contains("must be nonempty strings"));
    }

    #[test]
    fn instrument_finalization_keeps_device_preferences() {
        let source = include_str!("../tests/fixtures/lua/authoring/instruments/subtractive.lua");
        let graph = read(source).unwrap();
        assert_eq!(graph.devices.audio_output, None);
        assert_eq!(
            graph.devices.midi_input.as_deref(),
            Some("MicroLab mk3:MicroLab mk3")
        );
    }

    #[test]
    fn instrument_authors_note_cc_and_program_button_hooks() {
        let graph = read(include_str!(
            "../tests/fixtures/lua/engine/68-midi-buttons.lua"
        ))
        .unwrap();
        assert_eq!(graph.actions.len(), 4);
        assert_eq!(graph.midi_buttons.len(), 3);
        assert_eq!(graph.midi_packets.len(), 1);
        assert_eq!(graph.midi_buttons[0].message, MidiButtonMessage::Note);
        assert_eq!(graph.midi_buttons[1].edge, MidiButtonEdge::Release);
        assert_eq!(
            graph.midi_buttons[2].message,
            MidiButtonMessage::ProgramChange
        );
        assert_eq!(
            graph.midi_packets[0].bytes,
            [0xf0, 0x7d, 0x4d, 0x32, 0x01, 0xf7]
        );
    }

    #[test]
    fn production_tr909_example_composes_and_renders_with_local_fixture() {
        let root = std::env::temp_dir().join(format!("meldritch-tr909-lua-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut wav = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(
                &mut wav,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 800,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for frame in 0..64 {
                writer
                    .write_sample::<i16>(if frame == 0 { 24_000 } else { 4_000 })
                    .unwrap();
                writer
                    .write_sample::<i16>(if frame == 0 { -24_000 } else { -4_000 })
                    .unwrap();
            }
            writer.finalize().unwrap();
        }
        fs::write(root.join("fixture.wav"), wav.into_inner()).unwrap();
        fs::write(
            root.join("strudel.json"),
            r#"{
          "RolandTR909_bd":"fixture.wav", "RolandTR909_sd":"fixture.wav",
          "RolandTR909_cp":"fixture.wav", "RolandTR909_hh":"fixture.wav",
          "RolandTR909_oh":"fixture.wav", "RolandTR909_lt":"fixture.wav",
          "RolandTR909_ht":"fixture.wav", "RolandTR909_rd":"fixture.wav"
        }"#,
        )
        .unwrap();
        let source = include_str!("../tests/fixtures/lua/authoring/instruments/tr909.lua").replace(
            "source = \"strudel\",",
            "source = \"local\", manifest = \"strudel.json\",",
        );
        let graph = read_with_root(&source, &root).unwrap();
        assert_eq!(graph.devices.audio_output, None);
        assert!(graph.performance.is_some());
        assert_eq!(graph.actions.len(), 3);
        assert_eq!(
            graph
                .screens
                .iter()
                .map(|screen| screen.id.as_str())
                .collect::<Vec<_>>(),
            ["performance", "sequencer"]
        );
        let navigation = graph.navigation.as_ref().unwrap();
        assert_eq!(navigation.initial, "performance");
        assert_eq!(navigation.bindings[0].key, "F1");
        assert_eq!(navigation.bindings[1].key, "F2");
        let mut machine = compile_at_rate(&graph, 800.0).unwrap();
        assert_eq!(
            machine
                .order()
                .iter()
                .filter(|id| id.contains("sample_player"))
                .count(),
            8
        );
        assert_eq!(machine.sequencer_controls()[0].track_names().len(), 8);
        let mut left = vec![0.0; 800];
        let mut right = vec![0.0; 800];
        machine.process_stereo(&mut left, &mut right);
        assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        assert!(left.iter().any(|sample| sample.abs() > 0.001));
        assert!(right.iter().any(|sample| sample.abs() > 0.001));
    }

    #[test]
    fn ghosts_arrangement_renders_all_tracks_and_automation_has_clear_ownership() {
        let root =
            std::env::temp_dir().join(format!("meldritch-ghosts-lua-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut wav = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(
                &mut wav,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 800,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for frame in 0..96 {
                let sample = if frame == 0 {
                    26_000
                } else if frame < 20 {
                    5_000 - frame * 180
                } else {
                    0
                };
                writer.write_sample::<i16>(sample as i16).unwrap();
                writer.write_sample::<i16>((-sample) as i16).unwrap();
            }
            writer.finalize().unwrap();
        }
        fs::write(root.join("fixture.wav"), wav.into_inner()).unwrap();
        fs::write(
            root.join("strudel.json"),
            r#"{
              "RolandTR909_bd":"fixture.wav", "RolandTR909_sd":"fixture.wav",
              "RolandTR909_cp":"fixture.wav", "RolandTR909_hh":"fixture.wav",
              "RolandTR909_oh":"fixture.wav", "RolandTR909_lt":"fixture.wav",
              "RolandTR909_ht":"fixture.wav"
            }"#,
        )
        .unwrap();
        let source = include_str!(
            "../tests/fixtures/lua/authoring/experiments/03_ghosts_in_the_machinery.lua"
        )
        .replace(
            "source=\"strudel\",bank=\"RolandTR909\",cache=true",
            "source=\"local\",manifest=\"strudel.json\",bank=\"RolandTR909\",cache=true",
        );
        let graph = read_with_root(&source, &root).unwrap();
        assert_eq!(graph.automations.len(), 4);
        let apc = graph.performance.as_ref().unwrap().apc.as_ref().unwrap();
        assert_eq!(apc.scene_patterns.len(), 7);
        assert_eq!(apc.scene_quantization, 16);

        let mut ownership = compile_at_rate(&graph, 800.0).unwrap();
        assert_eq!(ownership.midi_notes().len(), 1);
        assert!(!ownership.has_poly_notes());
        assert!(
            ownership.order().len() < 64,
            "live note mode duplicated the composition graph"
        );
        let cutoff = ownership.control_handle("bass_cutoff").unwrap();
        let mut l = [0.0; 1];
        let mut r = [0.0; 1];
        ownership.process_stereo(&mut l, &mut r);
        assert!((cutoff.effective_value() - 260.0).abs() < 1e-9);
        cutoff.publish(777.0).unwrap();
        ownership.process_stereo(&mut l, &mut r);
        assert!((cutoff.effective_value() - 777.0).abs() < 1e-9);
        cutoff.clear().unwrap();
        ownership.process_stereo(&mut l, &mut r);
        assert!(cutoff.effective_value() < 300.0);

        let mut machine = compile_at_rate(&graph, 800.0).unwrap();
        let frames = 181 * 800;
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        let mut diagnostics = RenderDiagnostics::default();
        machine.process_stereo_diagnostic(&mut left, &mut right, &mut diagnostics);
        assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        assert!(left.iter().any(|sample| sample.abs() > 0.001));
        for name in [
            "Kick",
            "Snare + Clap",
            "Hats",
            "Break",
            "Bass",
            "Theme",
            "Arp",
            "Atmosphere",
        ] {
            diagnostics.expect_track_events(name, 1).unwrap();
        }
        let transport = &machine.sequencer_controls()[0];
        assert!(!transport.playing());
        assert!(transport.arrangement_status().unwrap().finished);
        assert_eq!(transport.position_steps(), 1536);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pressure_system_finishes_and_every_sampled_role_is_audible() {
        let root =
            std::env::temp_dir().join(format!("meldritch-pressure-lua-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut wav = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(
                &mut wav,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 800,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for frame in 0..128 {
                let sample = if frame < 32 { 24_000 - frame * 600 } else { 0 };
                writer.write_sample::<i16>(sample as i16).unwrap();
                writer.write_sample::<i16>((-sample) as i16).unwrap();
            }
            writer.finalize().unwrap();
        }
        fs::write(root.join("fixture.wav"), wav.into_inner()).unwrap();
        fs::write(
            root.join("samples.json"),
            r#"{
              "AVL_kick":["fixture.wav","fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "AVL_snare":["fixture.wav","fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "AVL_snare_edge":["fixture.wav","fixture.wav","fixture.wav"],
              "AVL_hat_closed":["fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "AVL_hat_open":["fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "AVL_floor_tom":["fixture.wav","fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "Pressure_hydraulic":"fixture.wav", "Pressure_impact":"fixture.wav",
              "Pressure_machine_room":"fixture.wav", "Pressure_creepy_drone":"fixture.wav",
              "Pressure_breath":"fixture.wav"
            }"#,
        )
        .unwrap();
        let source = include_str!("../tests/fixtures/lua/authoring/experiments/04_pressure_system.lua")
            .replace(
                r#"local avl=meldritch.samples {source="remote",bank="AVL",cache=true,
  manifest="samples/pressure-system-avl.json",
  base_url="https://raw.githubusercontent.com/studiorack/avl-drumkits/b06cb2c27359cbc68a830a82bddced05bd73d1a0/",
  version="b06cb2c27359cbc68a830a82bddced05bd73d1a0"}"#,
                r#"local avl=meldritch.samples {source="local",manifest="samples.json",bank="AVL",cache=true}"#,
            )
            .replace(
                r#"local found=meldritch.samples {source="remote",bank="Pressure",cache=true,
  manifest="samples/pressure-system-meta.json",
  base_url="https://raw.githubusercontent.com/facebookincubator/Meta-open-sound/251c0be57d5d1b3242b91f53e0cde62ab1cb42d9/",
  version="251c0be57d5d1b3242b91f53e0cde62ab1cb42d9"}"#,
                r#"local found=meldritch.samples {source="local",manifest="samples.json",bank="Pressure",cache=true}"#,
            )
            // The physical drum models require a normal audio sample rate;
            // this deliberately tiny scheduling fixture substitutes models
            // already covered by low-rate compiler tests.
            .replace(r#"model="bass_drum""#, r#"model="fm""#)
            .replace(r#"model="snare_drum""#, r#"model="noise""#);
        let graph = read_with_root(&source, &root).unwrap();
        assert_eq!(graph.automations.len(), 12);
        let apc = graph.performance.as_ref().unwrap().apc.as_ref().unwrap();
        assert_eq!(apc.scene_patterns.len(), 8);
        assert_eq!(apc.scene_quantization, 16);

        let mut machine = compile_at_rate(&graph, 800.0).unwrap();
        let frames = 418 * 800;
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        let mut diagnostics = RenderDiagnostics::default();
        machine.process_stereo_diagnostic(&mut left, &mut right, &mut diagnostics);
        assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        for name in [
            "Break Kick",
            "Break Snare",
            "Ghost Snare",
            "Closed Hat",
            "Open Hat",
            "Floor Tom",
            "Electro Kick",
            "Clap",
            "Hydraulic",
            "Impact",
            "Bass",
            "Low Drone",
            "Hook",
            "Machine Room",
            "Industrial Drone",
            "Breath Forward",
            "Breath Reverse",
        ] {
            diagnostics.expect_track_events(name, 1).unwrap();
        }
        for player in 1..=13 {
            diagnostics
                .expect_output(&format!("instrument/sample_player_{player}"), 0, 1e-8)
                .unwrap();
        }
        let rms = |start: usize, end: usize| {
            let energy: f64 = left[start..end]
                .iter()
                .zip(&right[start..end])
                .map(|(left, right)| left * left + right * right)
                .sum();
            (energy / (2 * (end - start)) as f64).sqrt()
        };
        let opening = rms(0, 24 * 800);
        let vacuum = rms(224 * 800, 256 * 800);
        let release = rms(340 * 800, 380 * 800);
        assert!(opening > 1e-8, "opening must contain actual signal");
        assert!(vacuum > 1e-8, "vacuum must contain actual signal");
        assert!(
            release > 1e-8,
            "release must contain actual signal: opening={opening} vacuum={vacuum} release={release}"
        );
        let transport = &machine.sequencer_controls()[0];
        assert!(!transport.playing());
        assert!(transport.arrangement_status().unwrap().finished);
        assert_eq!(transport.position_steps(), 3328);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn weight_of_moving_preserves_distinct_grooves_and_finishes_cleanly() {
        let root =
            std::env::temp_dir().join(format!("meldritch-weight-lua-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut wav = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(
                &mut wav,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 800,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for frame in 0..160 {
                let sample = if frame == 0 {
                    27_000
                } else if frame < 64 {
                    9_000 - frame * 120
                } else {
                    0
                };
                writer.write_sample::<i16>(sample as i16).unwrap();
                writer.write_sample::<i16>((-sample) as i16).unwrap();
            }
            writer.finalize().unwrap();
        }
        fs::write(root.join("fixture.wav"), wav.into_inner()).unwrap();
        fs::write(
            root.join("samples.json"),
            r#"{
              "Weight_kick":["fixture.wav","fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "Weight_snare":["fixture.wav","fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "Weight_snare_edge":["fixture.wav","fixture.wav","fixture.wav"],
              "Weight_hat_closed":["fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "Weight_hat_open":["fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "Weight_tambourine":["fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "Weight_rowing":["fixture.wav","fixture.wav","fixture.wav","fixture.wav","fixture.wav"],
              "Weight_typing":"fixture.wav", "Weight_breath":"fixture.wav"
            }"#,
        )
        .unwrap();
        let source = include_str!("../tests/fixtures/lua/authoring/experiments/05_the_weight_of_moving.lua")
            .replace(
                r#"local avl=meldritch.samples {source="remote",bank="Weight",cache=true,
  manifest="samples/weight-avl.json",
  base_url="https://raw.githubusercontent.com/studiorack/avl-drumkits/b06cb2c27359cbc68a830a82bddced05bd73d1a0/",
  version="b06cb2c27359cbc68a830a82bddced05bd73d1a0"}"#,
                r#"local avl=meldritch.samples {source="local",manifest="samples.json",bank="Weight",cache=true}"#,
            )
            .replace(
                r#"local found=meldritch.samples {source="remote",bank="Weight",cache=true,
  manifest="samples/weight-meta.json",
  base_url="https://raw.githubusercontent.com/facebookincubator/Meta-open-sound/251c0be57d5d1b3242b91f53e0cde62ab1cb42d9/",
  version="251c0be57d5d1b3242b91f53e0cde62ab1cb42d9"}"#,
                r#"local found=meldritch.samples {source="local",manifest="samples.json",bank="Weight",cache=true}"#,
            );
        let graph = read_with_root(&source, &root).unwrap();
        assert_eq!(graph.automations.len(), 9);
        let apc = graph.performance.as_ref().unwrap().apc.as_ref().unwrap();
        assert_eq!(apc.scene_patterns.len(), 8);
        assert_eq!(apc.scene_quantization, 16);

        let mut machine = compile_at_rate(&graph, 800.0).unwrap();
        let sequencer = &machine.sequencer_controls()[0];
        let pattern_names = sequencer.pattern_names();
        let pattern_named = |name: &str| {
            let index = pattern_names
                .iter()
                .position(|pattern| pattern == name)
                .unwrap_or_else(|| panic!("missing pattern {name}; have {pattern_names:?}"));
            sequencer.pattern_at(index).unwrap()
        };
        let kick_track = sequencer
            .track_names()
            .iter()
            .position(|name| name == "Kick")
            .unwrap();
        let deep = pattern_named("clip:Kick: deep pocket").offsets[kick_track];
        let forward = pattern_named("clip:Kick: forward motion").offsets[kick_track];
        let broken = pattern_named("clip:Kick: broken pocket").offsets[kick_track];
        assert_ne!(deep, forward);
        assert_ne!(forward, broken);
        assert_ne!(deep, broken);
        assert!(deep.iter().any(|offset| *offset > 0.1));
        assert!(forward.iter().any(|offset| *offset < 0.0));
        assert!(broken.iter().any(|offset| *offset >= 0.08));
        assert!(broken.iter().any(|offset| *offset <= -0.05));

        let frames = 368 * 800;
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        let mut diagnostics = RenderDiagnostics::default();
        machine.process_stereo_diagnostic(&mut left, &mut right, &mut diagnostics);
        assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        for name in [
            "Performed Break A",
            "Performed Break B",
            "Oar Chop A",
            "Oar Chop B",
            "Reverse Oar",
            "Kick",
            "Snare",
            "Ghost",
            "Hats",
            "Open Hat",
            "Tambourine",
            "Bass",
            "Breath Hook",
            "Reverse Breath",
            "Typing",
            "Two Note",
        ] {
            diagnostics.expect_track_events(name, 1).unwrap();
        }
        for player in 1..=14 {
            diagnostics
                .expect_output(&format!("instrument/sample_player_{player}"), 0, 1e-8)
                .unwrap();
        }
        let rms = |start: usize, end: usize| {
            let energy: f64 = left[start..end]
                .iter()
                .zip(&right[start..end])
                .map(|(left, right)| left * left + right * right)
                .sum();
            (energy / (2 * (end - start)) as f64).sqrt()
        };
        let opening = rms(0, 16 * 800);
        let deep_pocket = rms(20 * 800, 48 * 800);
        let disruption = rms(152 * 800, 196 * 800);
        let release = rms(290 * 800, 332 * 800);
        assert!(opening > 1e-8, "opening must contain actual signal");
        assert!(deep_pocket > 1e-8, "deep pocket must contain actual signal");
        assert!(disruption > 1e-8, "disruption must contain actual signal");
        assert!(release > 1e-8, "release must contain actual signal");
        let transport = &machine.sequencer_controls()[0];
        assert!(!transport.playing());
        assert!(transport.arrangement_status().unwrap().finished);
        assert_eq!(transport.position_steps(), 2816);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shape_of_standing_still_evolves_continuously_and_finishes_cleanly() {
        let source = include_str!(
            "../tests/fixtures/lua/authoring/experiments/06_the_shape_of_standing_still.lua"
        )
        // The physical percussion models require a normal audio rate; low-rate
        // composition verification substitutes engines covered independently.
        .replace(r#"model="bass_drum""#, r#"model="fm""#)
        .replace(r#"model="hihat""#, r#"model="waveshaping""#)
        .replace("frequency=1174.66", "frequency=174.66");
        let graph = read(&source).unwrap();
        assert_eq!(graph.automations.len(), 12);
        let apc = graph.performance.as_ref().unwrap().apc.as_ref().unwrap();
        assert_eq!(apc.scene_patterns.len(), 6);
        assert_eq!(apc.scene_quantization, 16);

        let mut machine = compile_at_rate(&graph, 800.0).unwrap();
        let frames = 412 * 800;
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        let mut diagnostics = RenderDiagnostics::default();
        machine.process_stereo_diagnostic(&mut left, &mut right, &mut diagnostics);
        assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        for name in ["Low Pulse", "Dust", "Harmonic Gate", "Three Notes"] {
            diagnostics.expect_track_events(name, 1).unwrap();
        }
        for module in [
            "instrument/oscillator_1",
            "instrument/oscillator_2",
            "instrument/plaits_1",
            "instrument/plaits_2",
            "instrument/oscillator_3",
            "instrument/oscillator_4",
        ] {
            diagnostics.expect_output(module, 0, 1e-8).unwrap();
        }
        let rms = |start: usize, end: usize| {
            let energy: f64 = left[start..end]
                .iter()
                .zip(&right[start..end])
                .map(|(left, right)| left * left + right * right)
                .sum();
            (energy / (2 * (end - start)) as f64).sqrt()
        };
        let field = rms(8 * 800, 48 * 800);
        let recognition = rms(128 * 800, 172 * 800);
        let instability = rms(218 * 800, 262 * 800);
        let transcendence = rms(302 * 800, 346 * 800);
        let afterimage = rms(380 * 800, 404 * 800);
        assert!(field > 1e-8, "the unsequenced drone must be audible alone");
        assert!(recognition > 1e-8);
        assert!(instability > 1e-8);
        assert!(transcendence > 1e-8);
        assert!(afterimage > 1e-8);
        assert_ne!(field, instability, "the drone must not remain static");
        assert_ne!(
            instability, transcendence,
            "the destination must transform it"
        );
        // Re-evaluate the authored source so transport/control ownership starts
        // from the same pristine state instead of sharing the completed run.
        let replica_graph = read(&source).unwrap();
        let mut replica = compile_at_rate(&replica_graph, 800.0).unwrap();
        let mut replica_left = vec![0.0; 180 * 800];
        let mut replica_right = vec![0.0; 180 * 800];
        replica.process_stereo(&mut replica_left, &mut replica_right);
        assert_eq!(replica_left, left[..replica_left.len()]);
        assert_eq!(replica_right, right[..replica_right.len()]);
        let transport = &machine.sequencer_controls()[0];
        assert!(!transport.playing());
        assert!(transport.arrangement_status().unwrap().finished);
        assert_eq!(transport.position_steps(), 2560);
    }
}
