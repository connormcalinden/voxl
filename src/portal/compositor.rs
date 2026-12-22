//! What DMA-BUF capture (gpu.rs, pipewire.rs) needs to know of the compositor, asked over
//! its Wayland socket: the GPU it renders on and whether it is KWin. Everything here is
//! optional: without a socket or an answer the capture decides from the stream itself.

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::{
    self as feedback, ZwpLinuxDmabufFeedbackV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::{
    self as dmabuf, ZwpLinuxDmabufV1,
};

#[derive(Default, Debug)]
pub struct Compositor {
    /// Device number of a DRM node of the GPU it renders on.
    pub gpu: Option<libc::dev_t>,
    pub kwin: bool,
}

#[derive(Default)]
struct State {
    out: Compositor,
    dmabuf: Option<(u32, u32)>,
}

/// zwp_linux_dmabuf_v1 has a default feedback, with the main device, since this version.
const FEEDBACK: u32 = 4;

pub fn query() -> Compositor {
    let mut st = State::default();
    if let Err(e) = ask(&mut st) {
        log::debug!("portal: asking the compositor for its GPU: {e}");
    }
    log::debug!("portal: {:?}", st.out);
    st.out
}

fn ask(st: &mut State) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let registry = conn.display().get_registry(&qh, ());
    queue.roundtrip(st).map_err(|e| e.to_string())?;
    let (name, version) = st.dmabuf.ok_or("no zwp_linux_dmabuf_v1")?;
    if version < FEEDBACK {
        return Err(format!("zwp_linux_dmabuf_v1 version {version}"));
    }
    let dmabuf: ZwpLinuxDmabufV1 = registry.bind(name, FEEDBACK, &qh, ());
    let _feedback = dmabuf.get_default_feedback(&qh, ());
    queue.roundtrip(st).map_err(|e| e.to_string())?;
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        s: &mut Self,
        _: &wl_registry::WlRegistry,
        e: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = e
        {
            match interface.as_str() {
                "zwp_linux_dmabuf_v1" => s.dmabuf = Some((name, version)),
                // Others implement some of KDE's protocols, but not its output devices.
                "kde_output_device_registry_v2" | "kde_output_device_v2" => s.out.kwin = true,
                _ => {}
            }
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxDmabufV1,
        _: dmabuf::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        e: feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let feedback::Event::MainDevice { device } = e {
            s.out.gpu = device
                .try_into()
                .ok()
                .map(|b: [u8; std::mem::size_of::<libc::dev_t>()]| libc::dev_t::from_ne_bytes(b));
        }
    }
}
