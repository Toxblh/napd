use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::any::Any;

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, globals::GlobalListContents};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

/// Tracked state of a single toplevel window.
#[derive(Debug, Clone, Default)]
pub struct ToplevelInfo {
    pub app_id: String,
    pub title: String,
    pub is_activated: bool,
}

/// Shared state between Wayland event handlers and the main loop.
#[derive(Debug, Default)]
pub struct WaylandState {
    pub toplevels: HashMap<u32, ToplevelInfo>,
    /// Set to true whenever focus or toplevel list changes.
    pub focus_changed: bool,
    /// Set to true when the compositor sends Finished on the toplevel manager.
    /// Signals the main loop to clean up and exit (compositor is shutting down).
    pub manager_finished: bool,
}

impl WaylandState {
    /// Returns the app_id of the currently activated (focused) toplevel, if any.
    pub fn active_app_id(&self) -> Option<&str> {
        self.toplevels
            .values()
            .find(|t| t.is_activated)
            .map(|t| t.app_id.as_str())
    }

    /// Returns app_ids of all background (non-activated) toplevels, deduplicated.
    pub fn background_app_ids(&self) -> std::collections::HashSet<String> {
        self.toplevels
            .values()
            .filter(|t| !t.is_activated && !t.app_id.is_empty())
            .map(|t| t.app_id.clone())
            .collect()
    }
}

pub struct WaylandData {
    pub state: Arc<Mutex<WaylandState>>,
    toplevel_manager: Option<ZwlrForeignToplevelManagerV1>,
}

pub struct WaylandContext {
    _conn: Connection,
    pub event_queue: EventQueue<WaylandData>,
    pub data: WaylandData,
}

impl std::os::fd::AsFd for WaylandContext {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self._conn.as_fd()
    }
}

impl WaylandContext {
    pub fn dispatch(&mut self) -> anyhow::Result<()> {
        self.event_queue.dispatch_pending(&mut self.data)?;
        self.event_queue.flush()?;
        if let Some(guard) = self.event_queue.prepare_read() {
            let _ = guard.read();
        }
        self.event_queue.dispatch_pending(&mut self.data)?;
        Ok(())
    }
}

/// Connect to Wayland and bind zwlr_foreign_toplevel_manager_v1.
pub fn connect(state: Arc<Mutex<WaylandState>>) -> anyhow::Result<WaylandContext> {
    let conn = Connection::connect_to_env()?;
    let display = conn.display();

    let mut event_queue: EventQueue<WaylandData> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut data = WaylandData {
        state: Arc::clone(&state),
        toplevel_manager: None,
    };

    let _registry = display.get_registry(&qh, ());
    event_queue.roundtrip(&mut data)?;

    if data.toplevel_manager.is_none() {
        anyhow::bail!(
            "zwlr_foreign_toplevel_manager_v1 not available. \
             Make sure you're running under Niri, Sway, or another wlroots compositor."
        );
    }

    // Second roundtrip to receive initial toplevel events
    event_queue.roundtrip(&mut data)?;

    log::info!(
        "Found {} toplevel window(s)",
        data.state.lock().unwrap().toplevels.len()
    );

    Ok(WaylandContext {
        _conn: conn,
        event_queue,
        data,
    })
}

/// A no-op ObjectData implementation used as a safe fallback for unexpected
/// child objects created by the compositor. All events are silently discarded.
struct IgnoredObjectData;

impl wayland_client::backend::ObjectData for IgnoredObjectData {
    fn event(
        self: Arc<Self>,
        _backend: &wayland_client::backend::Backend,
        _msg: wayland_client::backend::protocol::Message<
            wayland_client::backend::ObjectId,
            std::os::unix::io::OwnedFd,
        >,
    ) -> Option<Arc<dyn wayland_client::backend::ObjectData>> {
        None
    }

    fn destroyed(&self, _object_id: wayland_client::backend::ObjectId) {}

    fn data_as_any(&self) -> &dyn Any {
        self
    }
}

// --- Registry dispatch ---

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandData {
    fn event(
        data: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            if interface == "zwlr_foreign_toplevel_manager_v1" {
                log::info!("Found zwlr_foreign_toplevel_manager_v1 v{}", version);
                let mgr = registry.bind::<ZwlrForeignToplevelManagerV1, _, _>(name, version.min(3), qh, ());
                data.toplevel_manager = Some(mgr);
            }
        }
    }
}

// Needed for GlobalListContents variant (used internally by wayland-client)
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandData {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

// --- Manager dispatch ---

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for WaylandData {
    fn event_created_child(
        opcode: u16,
        qhandle: &QueueHandle<Self>,
    ) -> std::sync::Arc<dyn wayland_client::backend::ObjectData> {
        match opcode {
            // toplevel event (opcode 0) creates ZwlrForeignToplevelHandleV1
            0 => qhandle.make_data::<ZwlrForeignToplevelHandleV1, _>(()),
            _ => {
                log::warn!(
                    "zwlr_foreign_toplevel_manager_v1: unexpected child opcode {}, ignoring",
                    opcode
                );
                Arc::new(IgnoredObjectData)
            }
        }
    }

    fn event(
        data: &mut Self,
        _proxy: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                let id = toplevel.id().protocol_id();
                log::debug!("New toplevel: id={}", id);
                let mut state = data.state.lock().unwrap();
                state.toplevels.entry(id).or_default();
                state.focus_changed = true;
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => {
                log::warn!("Toplevel manager finished (compositor shutting down?)");
                data.state.lock().unwrap().manager_finished = true;
            }
            _ => {}
        }
    }
}

// --- Handle dispatch ---

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for WaylandData {
    fn event(
        data: &mut Self,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let id = proxy.id().protocol_id();
        let mut state = data.state.lock().unwrap();

        match event {
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(t) = state.toplevels.get_mut(&id) {
                    log::debug!("Toplevel {} app_id: {}", id, app_id);
                    t.app_id = app_id;
                    state.focus_changed = true;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(t) = state.toplevels.get_mut(&id) {
                    log::debug!("Toplevel {} title: {}", id, title);
                    t.title = title;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state: wl_state } => {
                // State is a byte array of u32 state values
                // zwlr uses: 0=maximized, 1=minimized, 2=activated, 3=fullscreen
                let activated = wl_state
                    .chunks_exact(4)
                    .any(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) == 2);

                if let Some(t) = state.toplevels.get_mut(&id) {
                    if t.is_activated != activated {
                        log::debug!("Toplevel {} activated={}", id, activated);
                        t.is_activated = activated;
                        state.focus_changed = true;
                    }
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => {
                log::debug!("Toplevel {} done", id);
                // focus_changed is set only in State/AppId/Closed events that
                // actually affect activation — Done just signals batch end.
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some(t) = state.toplevels.remove(&id) {
                    log::info!("Toplevel {} closed (app_id='{}')", id, t.app_id);
                }
                state.focus_changed = true;
            }
            zwlr_foreign_toplevel_handle_v1::Event::OutputEnter { .. }
            | zwlr_foreign_toplevel_handle_v1::Event::OutputLeave { .. }
            | zwlr_foreign_toplevel_handle_v1::Event::Parent { .. } => {}
            _ => {}
        }
    }
}
