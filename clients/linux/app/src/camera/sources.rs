//! PipeWire's registry is consulted on a worker. Remember names, never reusable IDs.
use pipewire as pw;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Sources {
    pub microphones: Vec<(String, String)>,
    pub cameras: Vec<(String, String)>,
}

pub fn sources() -> Option<Sources> {
    let main = pw::main_loop::MainLoopRc::new(None).ok()?;
    let context = pw::context::ContextRc::new(&main, None).ok()?;
    let core = context.connect_rc(None).ok()?;
    let registry = core.get_registry().ok()?;
    let found = Rc::new(RefCell::new(Sources::default()));
    let nodes = found.clone();
    let _registry = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != pw::types::ObjectType::Node {
                return;
            }
            let Some(props) = global.props else { return };
            let mut nodes = nodes.borrow_mut();
            let list = match props.get("media.class") {
                Some("Audio/Source" | "Audio/Source/Virtual") => &mut nodes.microphones,
                Some("Video/Source" | "Video/Source/Virtual") => &mut nodes.cameras,
                _ => return,
            };
            let Some(name) = props
                .get("node.name")
                .filter(|s| !s.is_empty() && s.len() <= 512)
            else {
                return;
            };
            if list.len() >= 128 || list.iter().any(|(n, _)| n == name) {
                return;
            }
            let label = props
                .get("node.description")
                .or_else(|| props.get("node.nick"))
                .unwrap_or(name);
            list.push((name.into(), label.chars().take(160).collect()));
        })
        .register();
    let done = Rc::new(Cell::new(false));
    let flag = done.clone();
    let pending = core.sync(0).ok()?;
    let _sync = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                flag.set(true)
            }
        })
        .register();
    let until = Instant::now() + Duration::from_secs(1);
    while !done.get() {
        let wait = until.checked_duration_since(Instant::now())?;
        if main.loop_().iterate(pw::loop_::Timeout::Finite(wait)) < 0 {
            return None;
        }
    }
    Some(found.take())
}
