use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pipewire::node::NodeState;
use pipewire::registry::GlobalObject;
use pipewire::spa::utils::dict::DictRef;
use pipewire::types::ObjectType;

/// Shared set of app names with active audio streams (running PipeWire nodes).
pub type AudioApps = Arc<Mutex<HashSet<String>>>;

/// Handle returned by `spawn_audio_monitor`. Call `shutdown()` to stop the
/// background PipeWire thread cleanly.
pub struct AudioMonitor {
    shutdown: Arc<AtomicBool>,
}

impl AudioMonitor {
    pub fn shutdown(self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

/// Per-node state tracked inside the PipeWire thread.
struct NodeEntry {
    app_name: String,
    running: bool,
}

/// Spawn a background thread that monitors PipeWire for active audio streams.
/// Returns a shared handle updated in real-time and an `AudioMonitor` for clean shutdown.
pub fn spawn_audio_monitor() -> (AudioApps, AudioMonitor) {
    // Bug 3 fix: init() must be called before any PipeWire objects are created,
    // i.e. before the thread is spawned.
    pipewire::init();

    let apps: AudioApps = Arc::new(Mutex::new(HashSet::new()));
    let apps_clone = Arc::clone(&apps);

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown);

    thread::Builder::new()
        .name("pw-audio-monitor".into())
        .spawn(move || {
            if let Err(e) = run_pipewire_monitor(apps_clone, shutdown_clone) {
                log::warn!("PipeWire audio monitor exited: {}", e);
            }
        })
        .expect("failed to spawn pw-audio-monitor thread");

    (apps, AudioMonitor { shutdown })
}

fn run_pipewire_monitor(
    apps: AudioApps,
    shutdown: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mainloop = pipewire::main_loop::MainLoop::new(None)?;
    let context = pipewire::context::Context::new(&mainloop)?;
    let core = context.connect(None)?;
    let registry = core.get_registry()?;

    // Per-thread node tracking: id -> NodeEntry.
    // Uses Rc<RefCell<...>> because it never leaves this thread.
    let nodes: Rc<RefCell<HashMap<u32, NodeEntry>>> = Rc::new(RefCell::new(HashMap::new()));

    // Keep node proxies and their listeners alive for the duration of the loop.
    // Stored as Box<dyn Any> to erase the concrete Proxy/Listener types.
    let live_objects: Rc<RefCell<HashMap<u32, Vec<Box<dyn Any>>>>> =
        Rc::new(RefCell::new(HashMap::new()));

    // Bug 2 fix: periodic timer to check the shutdown flag and call mainloop.quit().
    let mainloop_weak = mainloop.downgrade();
    let shutdown_for_timer = Arc::clone(&shutdown);
    let _timer = mainloop.loop_().add_timer(move |_expirations| {
        if shutdown_for_timer.load(Ordering::Relaxed) {
            if let Some(ml) = mainloop_weak.upgrade() {
                ml.quit();
            }
        }
    });
    // Arm the timer: first fire after 200 ms, then every 200 ms.
    _timer.update_timer(
        Some(Duration::from_millis(200)),
        Some(Duration::from_millis(200)),
    );

    // Bug 1 fix: bind each audio Node proxy and subscribe to its `info` events
    // to track actual NodeState::Running rather than mere presence in the registry.
    let nodes_for_global = Rc::clone(&nodes);
    let live_for_global = Rc::clone(&live_objects);
    let apps_for_global = Arc::clone(&apps);

    let nodes_for_remove = Rc::clone(&nodes);
    let live_for_remove = Rc::clone(&live_objects);
    let apps_for_remove = Arc::clone(&apps);

    // SAFETY: `registry` lives on the stack of this function.
    // Rust drops locals in reverse declaration order (RFC 1857), so `_listener`
    // (declared below) is dropped before `registry`. The closure cannot outlive
    // `_listener`, therefore `registry_ptr` is always valid while the closure executes.
    let registry_ptr = std::ptr::NonNull::from(&registry);

    let _listener = registry
        .add_listener_local()
        .global({
            move |global: &GlobalObject<&DictRef>| {
                let registry = unsafe { registry_ptr.as_ref() };
                if global.type_ != ObjectType::Node {
                    return;
                }
                let props = match global.props {
                    Some(p) => p,
                    None => return,
                };
                let media_class = props.get("media.class").unwrap_or("");
                if !media_class.contains("Stream") || !media_class.contains("Audio") {
                    return;
                }
                let app_name = props
                    .get("application.name")
                    .or_else(|| props.get("node.name"))
                    .unwrap_or("")
                    .to_string();
                if app_name.is_empty() {
                    return;
                }

                let id = global.id;

                // Bind the node so we can receive info events.
                let node: pipewire::node::Node = match registry.bind(global) {
                    Ok(n) => n,
                    Err(e) => {
                        log::warn!("Failed to bind PipeWire node {}: {}", id, e);
                        return;
                    }
                };

                // Register initial entry as not running; the info callback will update it.
                nodes_for_global.borrow_mut().insert(
                    id,
                    NodeEntry {
                        app_name: app_name.clone(),
                        running: false,
                    },
                );

                let nodes_for_info = Rc::clone(&nodes_for_global);
                let apps_for_info = Arc::clone(&apps_for_global);
                let app_name_for_info = app_name.clone();

                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        let new_running = matches!(info.state(), NodeState::Running);
                        let mut map = nodes_for_info.borrow_mut();
                        if let Some(entry) = map.get_mut(&id) {
                            if entry.running == new_running {
                                return; // no change
                            }
                            entry.running = new_running;
                            if new_running {
                                log::debug!(
                                    "PipeWire node {} ('{}') started running",
                                    id, app_name_for_info
                                );
                            } else {
                                log::debug!(
                                    "PipeWire node {} ('{}') stopped running",
                                    id, app_name_for_info
                                );
                            }
                        } else {
                            return;
                        }
                        // Rebuild the shared AudioApps set from all currently running nodes.
                        let running_set: HashSet<String> = map
                            .values()
                            .filter(|e| e.running)
                            .map(|e| e.app_name.to_lowercase())
                            .collect();
                        drop(map);
                        *apps_for_info.lock().unwrap() = running_set;
                    })
                    .register();

                // Keep both the proxy and its listener alive.
                live_for_global
                    .borrow_mut()
                    .entry(id)
                    .or_default()
                    .push(Box::new(node) as Box<dyn Any>);
                live_for_global
                    .borrow_mut()
                    .entry(id)
                    .or_default()
                    .push(Box::new(listener) as Box<dyn Any>);

                log::debug!(
                    "PipeWire audio stream appeared: id={} app='{}'",
                    id, app_name
                );
            }
        })
        .global_remove(move |id| {
            let removed = nodes_for_remove.borrow_mut().remove(&id);
            // Drop proxy + listener — stops further callbacks for this node.
            live_for_remove.borrow_mut().remove(&id);

            if let Some(entry) = removed {
                // Rebuild the set from remaining running nodes.
                let running_set: HashSet<String> = nodes_for_remove
                    .borrow()
                    .values()
                    .filter(|e| e.running)
                    .map(|e| e.app_name.to_lowercase())
                    .collect();
                *apps_for_remove.lock().unwrap() = running_set;
                log::debug!(
                    "PipeWire audio stream removed: id={} app='{}'",
                    id, entry.app_name
                );
            }
        })
        .register();

    // Bug 2 fix: mainloop.run() will return when mainloop.quit() is called
    // from the timer callback above.
    mainloop.run();
    Ok(())
}

/// Check if an app_id should be bypassed due to active audio.
/// Matches case-insensitively and handles reverse-domain IDs.
pub fn is_playing_audio(app_id: &str, audio_apps: &HashSet<String>) -> bool {
    let app_id_lower = app_id.to_lowercase();

    for audio_app in audio_apps {
        let audio_lower = audio_app.to_lowercase();

        if app_id_lower == audio_lower {
            return true;
        }

        if app_id.contains('.') {
            if let Some(last) = app_id.rsplit('.').next() {
                if last.to_lowercase() == audio_lower {
                    return true;
                }
            }
        }
    }

    false
}
