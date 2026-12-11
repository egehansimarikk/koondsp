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

use crate::session::Output;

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    device: i32,
    name: String,
    description: String,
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
        match route {
            Some(route) => Output {
                id: format!("{}#{}", sink.name, route.name),
                label: format!("{} – {}", sink.description, route.description),
            },
            None => Output {
                id: sink.name.clone(),
                label: sink.description.clone(),
            },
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
            _ => {}
        }
    }
    (is_output && !route.name.is_empty()).then_some(route)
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
        }
    }

    fn route(device: i32, name: &str) -> Route {
        Route {
            device,
            name: name.into(),
            description: name.to_uppercase(),
        }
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
