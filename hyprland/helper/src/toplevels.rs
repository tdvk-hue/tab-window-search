//! Wayland's own names for the open windows (ext-foreign-toplevel-list), which
//! `grim -T` needs to capture one window wherever it is.
use wayland_client::protocol::wl_registry;
use wayland_client::{event_created_child, Connection, Dispatch, QueueHandle};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};

#[derive(Default, Clone, Debug)]
pub struct Toplevel {
    pub identifier: String,
    pub app_id: String,
    pub title: String,
}

#[derive(Default)]
struct State {
    list: Vec<Toplevel>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(_: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            if interface == "ext_foreign_toplevel_list_v1" {
                registry.bind::<ExtForeignToplevelListV1, _, _>(name, 1, qh, ());
            }
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(state: &mut Self, _: &ExtForeignToplevelListV1, event: ext_foreign_toplevel_list_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { .. } = event {
            state.list.push(Toplevel::default());
        }
    }
    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, usize::MAX),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, usize> for State {
    fn event(state: &mut Self, _: &ExtForeignToplevelHandleV1, event: ext_foreign_toplevel_handle_v1::Event, _: &usize, _: &Connection, _: &QueueHandle<Self>) {
        // Handles arrive one at a time, each followed by its own properties.
        let Some(t) = state.list.last_mut() else { return };
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => t.identifier = identifier,
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => t.app_id = app_id,
            ext_foreign_toplevel_handle_v1::Event::Title { title } => t.title = title,
            _ => {}
        }
    }
}

pub fn list() -> Vec<Toplevel> {
    let Ok(conn) = Connection::connect_to_env() else { return Vec::new() };
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = State::default();
    for _ in 0..3 {
        if queue.roundtrip(&mut state).is_err() {
            break;
        }
    }
    state.list
}
