// SPDX-License-Identifier: GPL-3.0-or-later
//! Follows sinks, sound cards and links to find out where the sound goes.
//!
//! The output in use is the sink that our playback stream is linked to. That is right no matter
//! who decided on it: the user, WirePlumber's priorities or a device that just went away.
//!
//! The headphone jack and the speakers of a sound card usually share one sink and differ only in
//! the card's active *route*. The route is therefore part of a device's identity.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use pipewire::{
    core::CoreRc,
    device::{Device, DeviceListener},
    node::{Node, NodeChangeMask, NodeListener},
    registry::{GlobalObject, Listener, RegistryRc},
    spa::{
        param::ParamType,
        pod::{Pod, Value, deserialize::PodDeserializer},
        sys as spa_sys,
        utils::dict::DictRef,
    },
    types::ObjectType,
};

use koondsp_core::calibration::HARDWARE_ID;
use koondsp_ipc::OutputKind;

use koondsp_daemon::session::Output;

/// Switching devices takes PipeWire several steps. Waiting for them to finish avoids passing
/// through states that only exist for an instant.
const SETTLE_TIME: Duration = Duration::from_millis(150);

#[derive(Debug, Default)]
struct Sink {
    name: String,
    description: String,
    card: Option<u32>,
    /// Which of the card's routes belong to this sink.
    card_device: Option<i32>,
    /// Codecs of the sound card.
    components: String,
    bus: String,
    form_factor: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    device: i32,
    name: String,
    description: String,
    /// Such as "speaker" or "headphones"
    port_type: String,
}

impl Route {
    fn is_speaker(&self) -> bool {
        self.port_type == "speaker" || self.name.to_lowercase().contains("speaker")
    }
}

/// What a port type or form factor says about the output, if anything.
fn kind_of(word: &str) -> Option<OutputKind> {
    match word {
        "headphone" | "headphones" | "headset" | "handset" | "earpiece" => {
            Some(OutputKind::Headphone)
        }
        "speaker" | "internal" | "hdmi" | "line" | "tv" | "hifi" | "car" | "portable" => {
            Some(OutputKind::Speaker)
        }
        _ => None,
    }
}

impl Sink {
    fn kind(&self, route: Option<&Route>) -> OutputKind {
        route
            .and_then(|r| kind_of(&r.port_type))
            .or_else(|| kind_of(&self.form_factor))
            .unwrap_or_else(|| {
                // Most of what does not say more is a headset, earbuds or a headphone amplifier.
                if self.bus == "usb" || self.bus == "bluetooth" || self.name.starts_with("bluez") {
                    OutputKind::Headphone
                } else {
                    OutputKind::Speaker
                }
            })
    }

    /// Whether codec and subsystem are those that the calibration was made for.
    fn has_calibration(&self) -> bool {
        let mut codecs = self.components.split_whitespace();
        codecs.any(|c| c.starts_with(HARDWARE_ID))
    }

    /// Whether these are the very speakers that the calibration was made for.
    fn is_calibrated(&self, route: Option<&Route>) -> bool {
        route.is_some_and(Route::is_speaker) && self.has_calibration()
    }
}

#[derive(Debug, Default)]
struct Graph {
    sinks: BTreeMap<u32, Sink>,
    /// Active output routes of each card.
    routes: BTreeMap<u32, Vec<Route>>,
    /// Output and input node of each link.
    links: BTreeMap<u32, (u32, u32)>,
    changed: Option<Instant>,
}

impl Graph {
    fn touch(&mut self) {
        self.changed = Some(Instant::now());
    }

    fn describe(&self, sink: &Sink) -> Output {
        let route = sink
            .card
            .and_then(|card| self.routes.get(&card))
            .and_then(|routes| routes.iter().find(|r| Some(r.device) == sink.card_device));
        let (id, label) = match route {
            Some(route) => (
                format!("{}#{}", sink.name, route.name),
                format!("{} – {}", sink.description, route.description),
            ),
            None => (sink.name.clone(), sink.description.clone()),
        };
        Output {
            id,
            label,
            kind: sink.kind(route),
            has_calibration: sink.has_calibration(),
            is_calibrated: sink.is_calibrated(route),
        }
    }

    fn outputs(&self, playback: u32) -> (Vec<Output>, Option<String>) {
        let outputs = self.sinks.values().map(|s| self.describe(s)).collect();
        let active = self
            .links
            .values()
            .filter(|(from, _)| *from == playback)
            .find_map(|(_, to)| self.sinks.get(to))
            .map(|sink| self.describe(sink).id);
        (outputs, active)
    }
}

/// Proxies must be kept alive for their listeners to be called.
enum Watched {
    Node(#[allow(dead_code)] NodeListener, #[allow(dead_code)] Node),
    Card(
        #[allow(dead_code)] DeviceListener,
        #[allow(dead_code)] Device,
    ),
}

type Watches = Rc<RefCell<BTreeMap<u32, Watched>>>;

/// Keeps an up-to-date picture of the devices while the event loop runs.
pub struct Devices {
    graph: Rc<RefCell<Graph>>,
    _watches: Watches,
    _listener: Listener,
    _registry: RegistryRc,
}

impl Devices {
    pub fn watch(core: &CoreRc) -> Result<Self, pipewire::Error> {
        let registry = core.get_registry_rc()?;
        let graph = Rc::new(RefCell::new(Graph::default()));
        let watches = Watches::default();

        let listener = registry
            .add_listener_local()
            .global({
                let registry = registry.downgrade();
                let graph = Rc::clone(&graph);
                let watches = Rc::downgrade(&watches);
                move |global| {
                    if let Some(registry) = registry.upgrade() {
                        add(&registry, &graph, &watches, global);
                    }
                }
            })
            .global_remove({
                let graph = Rc::clone(&graph);
                let watches = Rc::downgrade(&watches);
                move |id| {
                    let mut graph = graph.borrow_mut();
                    let was_known = graph.sinks.remove(&id).is_some()
                        | graph.routes.remove(&id).is_some()
                        | graph.links.remove(&id).is_some();
                    if was_known {
                        graph.touch();
                    }
                    if let Some(watches) = watches.upgrade() {
                        watches.borrow_mut().remove(&id);
                    }
                }
            })
            .register();

        Ok(Self {
            graph,
            _watches: watches,
            _listener: listener,
            _registry: registry,
        })
    }

    /// How long to wait at most before calling [`Devices::take_settled`]. `None` if nothing has
    /// changed.
    pub fn time_until_settled(&self) -> Option<Duration> {
        let changed = self.graph.borrow().changed?;
        // Rounded up, because the event loop only counts whole milliseconds.
        Some(SETTLE_TIME.saturating_sub(changed.elapsed()) + Duration::from_millis(1))
    }

    /// Returns all outputs and the one that the node `playback` plays to, once after each change.
    pub fn take_settled(&self, playback: u32) -> Option<(Vec<Output>, Option<String>)> {
        let mut graph = self.graph.borrow_mut();
        if graph.changed?.elapsed() < SETTLE_TIME {
            return None;
        }
        graph.changed = None;
        Some(graph.outputs(playback))
    }
}

fn add(
    registry: &RegistryRc,
    graph: &Rc<RefCell<Graph>>,
    watches: &Weak<RefCell<BTreeMap<u32, Watched>>>,
    global: &GlobalObject<&DictRef>,
) {
    let Some(props) = global.props else { return };
    let id = global.id;
    let class = props.get("media.class").unwrap_or_default();

    let watched = match global.type_ {
        ObjectType::Link => {
            let node = |key| props.get(key).and_then(|v| v.parse().ok());
            if let (Some(from), Some(to)) = (node("link.output.node"), node("link.input.node")) {
                let mut graph = graph.borrow_mut();
                graph.links.insert(id, (from, to));
                graph.touch();
            }
            return;
        }
        ObjectType::Node
            if class == "Audio/Sink" && props.get("node.name") != Some(super::SINK_NAME) =>
        {
            // The announcement lacks some properties, so ask for all of them.
            let Ok(node) = registry.bind::<Node, _>(global) else {
                return;
            };
            let graph = Rc::clone(graph);
            let listener = node
                .add_listener_local()
                .info(move |info| {
                    // State changes arrive here as well, without the properties.
                    if info.change_mask().contains(NodeChangeMask::PROPS)
                        && let Some(props) = info.props()
                    {
                        let mut graph = graph.borrow_mut();
                        graph.sinks.insert(id, read_sink(props));
                        graph.touch();
                    }
                })
                .register();
            Watched::Node(listener, node)
        }
        ObjectType::Device if class == "Audio/Device" => {
            let Ok(card) = registry.bind::<Device, _>(global) else {
                return;
            };
            let graph = Rc::clone(graph);
            let listener = card
                .add_listener_local()
                .param(move |_, kind, index, _, param| {
                    if kind != ParamType::Route {
                        return;
                    }
                    let mut graph = graph.borrow_mut();
                    let routes = graph.routes.entry(id).or_default();
                    // Every change is announced by sending the whole list again.
                    if index == 0 {
                        routes.clear();
                    }
                    routes.extend(param.and_then(read_output_route));
                    graph.touch();
                })
                .register();
            card.subscribe_params(&[ParamType::Route]);
            Watched::Card(listener, card)
        }
        _ => return,
    };
    if let Some(watches) = watches.upgrade() {
        watches.borrow_mut().insert(id, watched);
    }
}

fn read_sink(props: &DictRef) -> Sink {
    let name = props.get("node.name").unwrap_or_default();
    let text = |key| props.get(key).unwrap_or_default().to_owned();
    Sink {
        name: name.to_owned(),
        description: props
            .get("node.description")
            .or_else(|| props.get("node.nick"))
            .unwrap_or(name)
            .to_owned(),
        card: props.get("device.id").and_then(|v| v.parse().ok()),
        card_device: props
            .get("card.profile.device")
            .and_then(|v| v.parse().ok()),
        components: text("alsa.components"),
        bus: text("device.bus"),
        form_factor: text("device.form-factor"),
    }
}

/// Returns `None` for input routes.
fn read_output_route(param: &Pod) -> Option<Route> {
    let (_, value) = PodDeserializer::deserialize_any_from(param.as_bytes()).ok()?;
    let Value::Object(object) = value else {
        return None;
    };
    let mut route = Route {
        device: -1,
        name: String::new(),
        description: String::new(),
        port_type: String::new(),
    };
    let mut is_output = false;
    for property in object.properties {
        match (property.key, property.value) {
            (spa_sys::SPA_PARAM_ROUTE_direction, Value::Id(direction)) => {
                is_output = direction.0 == spa_sys::SPA_DIRECTION_OUTPUT;
            }
            (spa_sys::SPA_PARAM_ROUTE_device, Value::Int(device)) => route.device = device,
            (spa_sys::SPA_PARAM_ROUTE_name, Value::String(name)) => route.name = name,
            (spa_sys::SPA_PARAM_ROUTE_description, Value::String(text)) => {
                route.description = text;
            }
            (spa_sys::SPA_PARAM_ROUTE_info, Value::Struct(info)) => {
                route.port_type = port_type(&info).unwrap_or_default();
            }
            _ => {}
        }
    }
    (is_output && !route.name.is_empty()).then_some(route)
}

/// Looks for the type among the keys and values that describe a route.
fn port_type(info: &[Value]) -> Option<String> {
    // The number of pairs comes first.
    let (pairs, _) = info.get(1..)?.as_chunks::<2>();
    pairs.iter().find_map(|pair| match pair {
        [Value::String(key), Value::String(value)] if key == "port.type" => Some(value.clone()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYBACK: u32 = 90;

    fn sink(name: &str, card: Option<u32>, card_device: Option<i32>) -> Sink {
        Sink {
            name: name.into(),
            description: name.to_uppercase(),
            card,
            card_device,
            ..Sink::default()
        }
    }

    fn route(device: i32, name: &str) -> Route {
        Route {
            device,
            name: name.into(),
            description: name.to_uppercase(),
            port_type: String::new(),
        }
    }

    /// The sound card of the laptop, as PipeWire describes it.
    fn built_in() -> Sink {
        Sink {
            components: "HDA:10ec0255,15582566,00100002 HDA:8086281f,80860101,00100000".into(),
            bus: "pci".into(),
            form_factor: "internal".into(),
            ..sink("card", Some(10), Some(7))
        }
    }

    fn port(name: &str, port_type: &str) -> Route {
        Route {
            port_type: port_type.into(),
            ..route(7, name)
        }
    }

    #[test]
    fn only_the_speakers_of_the_laptop_are_calibrated() {
        let speaker = port("analog-output-speaker", "speaker");
        let jack = port("analog-output-headphones", "headphones");
        let sink = built_in();
        assert!(sink.is_calibrated(Some(&speaker)));
        assert!(!sink.is_calibrated(Some(&jack)));
        assert!(!sink.is_calibrated(None));
        // The same codec in another laptop
        let mut other = built_in();
        other.components = "HDA:10ec0255,10431234,00100002".into();
        assert!(!other.is_calibrated(Some(&speaker)) && !other.has_calibration());
        // Another codec in the same laptop
        other.components = "HDA:10ec0256,15582566,00100002".into();
        assert!(!other.is_calibrated(Some(&speaker)) && !other.has_calibration());
        // Older versions do not tell the type.
        assert!(sink.is_calibrated(Some(&port("[Out] Speaker", ""))));

        let mut graph = Graph::default();
        graph.sinks.insert(1, built_in());
        graph.links.insert(50, (PLAYBACK, 1));
        for (route, kind, is_calibrated) in [
            (speaker, OutputKind::Speaker, true),
            (jack, OutputKind::Headphone, false),
        ] {
            graph.routes.insert(10, vec![route]);
            let output = graph.outputs(PLAYBACK).0.remove(0);
            assert_eq!((output.kind, output.is_calibrated), (kind, is_calibrated));
            assert!(output.has_calibration);
        }
    }

    #[test]
    fn headphones_are_told_from_speakers() {
        use OutputKind::{Headphone, Speaker};
        let with = |name: &str, bus: &str, form_factor: &str| Sink {
            bus: bus.into(),
            form_factor: form_factor.into(),
            ..sink(name, None, None)
        };
        for (sink, port_type, kind) in [
            (built_in(), Some("headphones"), Headphone),
            (with("bluez_output.AA.1", "bluetooth", ""), None, Headphone),
            (with("bluez_output.AA.1", "", "portable"), None, Speaker),
            (
                with("alsa_output.usb", "usb", ""),
                Some("analog"),
                Headphone,
            ),
            (with("alsa_output.usb", "usb", ""), Some("speaker"), Speaker),
            (with("alsa_output.hdmi", "pci", ""), Some("hdmi"), Speaker),
            (with("tunnel", "", ""), None, Speaker),
        ] {
            let route = port_type.map(|t| port("output", t));
            assert_eq!(sink.kind(route.as_ref()), kind, "{sink:?} {port_type:?}");
        }
    }

    #[test]
    fn the_port_type_is_found_among_the_properties() {
        let text = |s: &str| Value::String(s.into());
        let info = [
            Value::Int(2),
            text("card.profile.port"),
            text("2"),
            text("port.type"),
            text("speaker"),
        ];
        assert_eq!(port_type(&info).as_deref(), Some("speaker"));
        assert_eq!(port_type(&info[..3]), None);
        assert_eq!(port_type(&[]), None);
    }

    #[test]
    fn the_active_output_is_where_our_stream_is_linked() {
        let mut graph = Graph::default();
        graph.sinks.insert(1, sink("card", Some(10), Some(3)));
        graph.sinks.insert(2, sink("buds", Some(11), None));
        graph
            .routes
            .insert(10, vec![route(2, "hdmi"), route(3, "jack")]);
        // Another application plays to the buds directly.
        graph.links.insert(50, (70, 2));
        graph.links.insert(51, (PLAYBACK, 1));

        let (outputs, active) = graph.outputs(PLAYBACK);
        assert_eq!(active.as_deref(), Some("card#jack"));
        assert_eq!(outputs[0].label, "CARD – JACK");
        assert_eq!(outputs[1].id, "buds");

        graph.links.insert(51, (PLAYBACK, 2));
        assert_eq!(graph.outputs(PLAYBACK).1.as_deref(), Some("buds"));
        graph.links.remove(&51);
        assert_eq!(graph.outputs(PLAYBACK).1, None);
    }
}
