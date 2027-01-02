//! A machine's desktop. Like StreamRenderer.swift, wake the UI once, then take the newest
//! whole picture as late as possible, when GTK snapshots the widget or an overview tile.

mod dmabuf;
mod gpu;
mod overlay;
#[cfg(test)]
mod tests;

use super::{Frames, Picture, Pixels, SharedFrames, Timing};
use crate::notify::Notifier;
use crate::stats::Stats;
use gtk::{gdk, glib, graphene, prelude::*, subclass::prelude::*};
use parking_lot::Mutex;
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::Arc;
use voxl_client_core::exact::Layer;
use voxl_client_core::fit::DesktopFit;
use voxl_client_core::protocol::CursorImage;
use voxl_client_core::stream::{AfterDrawing, StreamCanvas, VideoStream};

type Failure = Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Default)]
struct Pending {
    canvas: StreamCanvas<Arc<Picture>>,
    revision: u64,
    timing: Option<Timing>,
    failure: Option<Failure>,
    exact_failure: Option<Failure>,
    layer: Option<Arc<Layer>>,
    paused: bool,
    dirty: u16,
    frame: u32,
}

struct Inbox {
    stats: Arc<Stats>,
    pending: Mutex<Pending>,
    wake: async_channel::Sender<()>,
}

impl Frames for Inbox {
    fn on_dmabuf_failure(&self, notify: Failure) {
        self.pending.lock().failure = Some(notify);
    }

    fn began(&self, stream: VideoStream) {
        let mut p = self.pending.lock();
        if p.canvas.stream().is_some_and(|s| s.id >= stream.id) {
            return;
        }
        p.canvas.begin(stream);
        p.paused = false;
        if p.dirty != 0 {
            self.stats.skipped_display(p.dirty.count_ones());
            p.dirty = 0;
        }
        if p.layer.take().is_some() {
            let _ = self.wake.try_send(());
        }
    }

    fn ended(&self, stream: u64) {
        let mut p = self.pending.lock();
        if p.canvas.stream().is_some_and(|s| s.id == stream) {
            p.canvas.end(stream);
            p.paused = true;
            if p.layer.take().is_some() {
                let _ = self.wake.try_send(());
            }
        }
    }

    fn on_exact_failure(&self, notify: Failure) {
        self.pending.lock().exact_failure = Some(notify);
    }

    fn exact(&self, stream: u64, layer: Option<Arc<Layer>>) {
        let mut p = self.pending.lock();
        if !p.paused
            && p.canvas.stream().is_some_and(|s| s.id == stream)
            && (layer.is_some() || p.layer.is_some())
        {
            p.layer = layer;
            let _ = self.wake.try_send(());
        }
    }

    fn frame(&self, stream: u64, stripes: Vec<(usize, Picture)>) {
        self.frame_with_timing(stream, stripes, 0, None);
    }

    fn frame_with_timing(
        &self,
        stream: u64,
        stripes: Vec<(usize, Picture)>,
        frame: u32,
        timing: Option<Timing>,
    ) {
        let mut pending = self.pending.lock();
        let mut changed = false;
        for (i, picture) in stripes {
            if i < 16 && pending.canvas.add(Arc::new(picture), i, stream) {
                let bit = 1 << i;
                if pending.dirty & bit != 0 {
                    self.stats.skipped_display(1);
                }
                pending.dirty |= bit;
                changed = true;
            } else {
                self.stats.skipped_display(1);
            }
        }
        if changed {
            pending.revision += 1;
            pending.frame = frame;
            pending.timing = timing;
            drop(pending);
            let _ = self.wake.try_send(());
        }
    }
}

struct Image {
    frame: u32,
    revision: u64,
    timing: Option<Timing>,
    stream: VideoStream,
    sharpen: bool,
    texture: gdk::Texture,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Screen {
        pub(super) inbox: OnceCell<Arc<Inbox>>,
        pub(super) tile: OnceCell<TilePaintable>,
        pub(super) preview: glib::WeakRef<gtk::Picture>,
        pub(super) gpu: RefCell<Option<gpu::Renderer>>,
        pub(super) image: RefCell<Option<Image>>,
        pub(super) overlay: RefCell<overlay::Overlay>,
        pub(super) desktop: Cell<(u32, u32)>,
        pub(super) shown: Cell<bool>,
        pub(super) sharpen: Cell<bool>,
        pub(super) sharpening_changed: Notifier<bool>,
        pub(super) cursor: RefCell<Option<CursorImage>>,
        pub(super) interactive: Cell<bool>,
        pub(super) presented: Notifier<u64>,
        pub(super) reported: Cell<Option<u64>>,
        pub(super) traced_revision: Cell<u64>,
        pub(super) scale_handler: RefCell<Option<(gdk::Surface, glib::SignalHandlerId)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Screen {
        const NAME: &'static str = "VoxlScreen";
        type Type = super::ScreenWidget;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Screen {}
    impl WidgetImpl for Screen {
        fn realize(&self) {
            self.parent_realize();
            if let Some(surface) = self.obj().native().and_then(|n| n.surface()) {
                let weak = self.obj().downgrade();
                let id = surface.connect_scale_notify(move |_| {
                    if let Some(view) = weak.upgrade() {
                        view.apply_cursor();
                        view.queue_draw();
                    }
                });
                self.scale_handler.replace(Some((surface, id)));
            }
        }

        fn unrealize(&self) {
            if let Some((surface, id)) = self.scale_handler.take() {
                surface.disconnect(id);
            }
            self.parent_unrealize();
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().apply_cursor();
        }

        // Leave the default pointer in the black margins. GTK still delivers
        // a drag that started on the desktop, even beyond its edges.
        fn contains(&self, x: f64, y: f64) -> bool {
            let view = self.obj();
            let Some(fit) = view.fit(self.desktop.get()) else {
                return false;
            };
            let scale = view.scale();
            (fit.x..fit.x + fit.width).contains(&(x * scale))
                && (fit.y..fit.y + fit.height).contains(&(y * scale))
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let view = self.obj();
            let (w, h) = (view.width() as f32, view.height() as f32);
            snapshot.append_color(&gdk::RGBA::BLACK, &graphene::Rect::new(0., 0., w, h));
            view.draw(snapshot, None);
        }
    }

    #[derive(Default)]
    pub struct Tile {
        pub(super) view: glib::WeakRef<ScreenWidget>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Tile {
        const NAME: &'static str = "VoxlDesktopPaintable";
        type Type = super::TilePaintable;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for Tile {}
    impl PaintableImpl for Tile {
        fn intrinsic_width(&self) -> i32 {
            self.view
                .upgrade()
                .map_or(0, |v| v.imp().desktop.get().0 as i32)
        }
        fn intrinsic_height(&self) -> i32 {
            self.view
                .upgrade()
                .map_or(0, |v| v.imp().desktop.get().1 as i32)
        }
        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            if let (Some(view), Some(snapshot)) = (self.view.upgrade(), snapshot.downcast_ref()) {
                view.draw(snapshot, Some((width, height)));
            }
        }
    }
}

glib::wrapper! {
    pub struct ScreenWidget(ObjectSubclass<imp::Screen>)
        @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}
glib::wrapper! {
    pub struct TilePaintable(ObjectSubclass<imp::Tile>) @implements gdk::Paintable;
}

impl ScreenWidget {
    fn scale(&self) -> f64 {
        self.native()
            .and_then(|n| n.surface())
            .map_or(1., |s| s.scale())
    }

    fn fit(&self, (width, height): (u32, u32)) -> Option<DesktopFit> {
        let scale = self.scale();
        // At fractional scale the widget may itself start halfway through a backing
        // pixel (e.g. under a title bar). Align the picture in surface coordinates.
        let (x, y) = self
            .native()
            .and_then(|native| {
                let (sx, sy) = native.surface_transform();
                let widget = native.dynamic_cast::<gtk::Widget>().ok()?;
                let p = self.compute_point(&widget, &graphene::Point::new(0., 0.))?;
                Some(((p.x() as f64 - sx) * scale, (p.y() as f64 - sy) * scale))
            })
            .unwrap_or_default();
        let mut fit = DesktopFit::new(
            width,
            height,
            (self.width() as f64 * scale).round(),
            (self.height() as f64 * scale).round(),
        )?;
        fit.x += x.round() - x;
        fit.y += y.round() - y;
        Some(fit)
    }

    fn apply_cursor(&self) {
        let imp = self.imp();
        let cursor = imp.cursor.borrow();
        let Some(c) = cursor.as_ref().filter(|_| imp.interactive.get()) else {
            return self.set_cursor(None);
        };
        if c.rgba.is_empty() {
            return self.set_cursor_from_name(Some("none"));
        }
        let Some(fit) = self.fit(imp.desktop.get()) else {
            return;
        };
        let longest = c.width.max(c.height) as f64;
        let k = (1. / (fit.desktop_per_view() * self.scale())).clamp(24. / longest, 128. / longest);
        let dimension = |v| (v as f64 * k).round().max(1.) as i32;
        let (w, h) = (dimension(c.width), dimension(c.height));
        let src = gtk::gdk_pixbuf::Pixbuf::from_bytes(
            &glib::Bytes::from_owned(c.rgba.clone()),
            gtk::gdk_pixbuf::Colorspace::Rgb,
            true,
            8,
            c.width as i32,
            c.height as i32,
            c.width as i32 * 4,
        );
        if let Some(scaled) = src.scale_simple(w, h, gtk::gdk_pixbuf::InterpType::Bilinear) {
            let hot = |v, limit| ((v as f64 * k).round() as i32).min(limit - 1);
            self.set_cursor(Some(&gdk::Cursor::from_texture(
                &gdk::Texture::for_pixbuf(&scaled),
                hot(c.hot_x, w),
                hot(c.hot_y, h),
                None,
            )));
        }
    }

    fn redraw(&self) {
        let imp = self.imp();
        if imp.shown.get() {
            self.queue_draw();
        }
        if let Some(tile) = imp.tile.get() {
            tile.invalidate_contents();
        }
    }

    fn update_texture(&self, tile: Option<(f64, f64)>) {
        let imp = self.imp();
        let Some(inbox) = imp.inbox.get() else { return };
        let mut pending = inbox.pending.lock();
        let Some(stream) = pending.canvas.stream() else {
            return;
        };
        // Take a complete snapshot before calling GTK. The decoder can deliver
        // new pictures while we query the surface, upload and draw.
        let Some(pictures) = pending.canvas.picture() else {
            return;
        };
        let stream = stream.clone();
        let revision = pending.revision;
        let frame = pending.frame;
        let timing = pending.timing;
        pending.dirty = 0;
        let exact_failure = pending.exact_failure.clone();
        let failure = pending.failure.clone();
        drop(pending);

        // If both are visible, the tile uses exactly the desktop's texture.
        let preview = tile.filter(|_| !imp.shown.get());
        let fit = if let Some((w, h)) = preview {
            let scale = imp
                .preview
                .upgrade()
                .and_then(|p| p.native())
                .and_then(|n| n.surface())
                .map_or(1., |s| s.scale());
            DesktopFit::new(
                stream.width,
                stream.height,
                (w * scale).ceil(),
                (h * scale).ceil(),
            )
        } else {
            self.fit((stream.width, stream.height))
        };
        let Some(fit) = fit else { return };
        let size = (fit.width as i32, fit.height as i32);
        let sharpen = imp.sharpen.get() && fit.height > stream.height as f64;
        if imp.image.borrow().as_ref().is_some_and(|last| {
            last.revision == revision
                && (preview.is_some()
                    || (last.sharpen == sharpen
                        && (last.texture.width(), last.texture.height()) == size))
        }) {
            return;
        }
        let render = || {
            let mut gpu = imp.gpu.borrow_mut();
            if gpu.is_none() {
                *gpu = Some(gpu::Renderer::new(&self.display())?);
            }
            gpu.as_mut()
                .expect("initialized")
                .render(&stream, &pictures, size, sharpen)
        };
        match render() {
            Ok(texture) => {
                imp.image.replace(Some(Image {
                    texture,
                    frame,
                    stream,
                    revision,
                    timing,
                    sharpen,
                }));
            }
            Err(error) => {
                log::debug!("Desktop rendering failed: {error}");
                if let Some(notify) = exact_failure {
                    inbox.exact(stream.id, None);
                    notify(stream.id);
                }
                if let Some(notify) = failure
                    && pictures
                        .iter()
                        .any(|p| matches!(p.pixels, Pixels::Dmabuf { .. }))
                {
                    notify(stream.id);
                }
                self.finished(stream.id, 0, false);
            }
        }
    }

    fn draw(&self, snapshot: &gtk::Snapshot, tile: Option<(f64, f64)>) {
        self.update_texture(tile);
        let imp = self.imp();
        let image = imp.image.borrow();
        let Some(image) = image.as_ref() else { return };
        let overlay = |rect: &graphene::Rect| {
            let layer = imp.inbox.get().and_then(|inbox| {
                let p = inbox.pending.lock();
                (p.canvas.stream()?.id == image.stream.id)
                    .then(|| p.layer.clone())
                    .flatten()
            });
            imp.overlay.borrow_mut().draw(
                snapshot,
                rect,
                image.stream.width,
                image.stream.height,
                layer,
            );
        };
        if let Some((width, height)) = tile {
            image.texture.snapshot(snapshot, width, height);
            overlay(&graphene::Rect::new(0., 0., width as f32, height as f32));
            if !imp.shown.get()
                && let Some(target) = imp.preview.upgrade()
            {
                self.after_paint(image, target.upcast_ref());
            }
            return;
        }
        let Some(fit) = self.fit((image.stream.width, image.stream.height)) else {
            return;
        };
        let scale = self.scale();
        let logical = |x| (x / scale) as f32;
        let rect = graphene::Rect::new(
            logical(fit.x),
            logical(fit.y),
            logical(fit.width),
            logical(fit.height),
        );
        // append_scaled_texture would resample to logical pixels before GTK applies
        // the surface scale. Keep the native resolution all the way to the window.
        snapshot.append_texture(&image.texture, &rect);
        overlay(&rect);
        if imp.shown.get() {
            self.after_paint(image, self.upcast_ref());
        }
    }

    fn after_paint(&self, image: &Image, target: &gtk::Widget) {
        let stream = image.stream.id;
        let first = self.imp().reported.get() != Some(stream);
        if !target.is_mapped() {
            return;
        }
        // Resizes, overlays and a failed replacement can repaint an old image.
        // Only the first paint of each decoded update measures video latency.
        let fresh = self.imp().traced_revision.replace(image.revision) != image.revision;
        if fresh && let Some(inbox) = self.imp().inbox.get() {
            inbox.stats.shown(image.frame);
        }
        let timing = image.timing.filter(|_| fresh);
        if !first && timing.is_none() {
            return;
        }
        let Some(clock) = target.frame_clock() else {
            return self.finished(stream, 0, false);
        };
        let count = image.stream.stripes.len();
        let weak = self.downgrade();
        let target = target.downgrade();
        let handler = std::rc::Rc::new(Cell::new(None));
        let once = handler.clone();
        handler.set(Some(clock.connect_after_paint(move |clock| {
            if let Some(id) = once.take() {
                clock.disconnect(id);
            }
            if let Some(timing) = timing {
                trace_paint(clock, stream, timing);
            }
            if first && let Some(view) = weak.upgrade() {
                let visible = target.upgrade().is_some_and(|t| t.is_mapped());
                view.finished(stream, count, visible);
            }
        })));
    }

    fn finished(&self, stream: u64, count: usize, completed: bool) {
        let imp = self.imp();
        let Some(inbox) = imp.inbox.get() else { return };
        let next = inbox.pending.lock().canvas.drew(stream, count, completed);
        match next {
            AfterDrawing::Presented => {
                imp.reported.set(Some(stream));
                imp.presented.emit(&stream);
            }
            AfterDrawing::Retry(delay) => {
                let weak = self.downgrade();
                glib::timeout_add_local_once(delay, move || {
                    if let Some(view) = weak.upgrade()
                        && let Some(inbox) = view.imp().inbox.get()
                        && inbox.pending.lock().canvas.retry(stream)
                    {
                        view.redraw();
                    }
                });
            }
            AfterDrawing::Nothing => {}
        }
    }
}

// Presentation feedback arrives later. Never hold up a draw or request another
// frame for it. A missing timestamp means the backend only confirmed submission.
fn trace_paint(clock: &gdk::FrameClock, stream: u64, timing: Timing) {
    let paint = glib::monotonic_time() - timing.arrived;
    let timings = clock.current_timings();
    glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
        let shown = timings
            .filter(|t| t.is_complete() && t.presentation_time() > 0)
            .map_or(-1, |t| t.presentation_time() - timing.arrived);
        log::debug!(
            "stream={stream} frame={} arrival_us={} decode_us={} paint_us={paint} present_us={shown}",
            timing.frame,
            timing.arrived,
            timing.decoded - timing.arrived
        );
    });
}

#[derive(Clone)]
pub struct StreamView {
    widget: ScreenWidget,
    inbox: Arc<Inbox>,
}

impl StreamView {
    pub fn new(stats: Arc<Stats>) -> Self {
        let widget: ScreenWidget = glib::Object::builder()
            .property("hexpand", true)
            .property("vexpand", true)
            .property("focusable", true)
            .build();
        let (wake, rx) = async_channel::bounded(1);
        let inbox = Arc::new(Inbox {
            stats,
            pending: Mutex::default(),
            wake,
        });
        let _ = widget.imp().inbox.set(inbox.clone());
        let weak = widget.downgrade();
        glib::spawn_future_local(async move {
            while rx.recv().await.is_ok() {
                let Some(view) = weak.upgrade() else { break };
                view.redraw();
            }
        });
        Self { widget, inbox }
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.widget.upcast_ref()
    }
    /// The actual decoder output, including any fallback from VAAPI.
    pub fn decoding(&self) -> &'static str {
        let Some(pictures) = self.inbox.pending.lock().canvas.picture() else {
            return "unknown";
        };
        let hardware = pictures
            .iter()
            .filter(|p| matches!(p.pixels, Pixels::Dmabuf { .. }))
            .count();
        match hardware {
            0 => "software",
            n if n == pictures.len() => "hardware (VAAPI)",
            _ => "hardware (VAAPI) and software",
        }
    }

    pub fn frames(&self) -> SharedFrames {
        self.inbox.clone()
    }
    pub fn connect_presented(&self, f: impl Fn(u64) + 'static) {
        self.widget.imp().presented.connect(move |id| f(*id));
    }
    pub fn set_desktop(&self, width: u32, height: u32) {
        let imp = self.widget.imp();
        imp.desktop.set((width, height));
        imp.cursor.take();
        self.widget.apply_cursor();
        if let Some(tile) = imp.tile.get() {
            tile.invalidate_size();
        }
        self.widget.redraw();
    }
    pub fn set_shown(&self, on: bool) {
        if self.widget.imp().shown.replace(on) != on {
            if !on {
                let mut p = self.inbox.pending.lock();
                p.paused = true;
                p.layer = None;
                drop(p);
                self.widget.imp().overlay.take();
            }
            self.widget.redraw();
        }
    }
    pub fn set_sharpening(&self, on: bool) {
        let imp = self.widget.imp();
        if imp.sharpen.replace(on) != on {
            self.widget.redraw();
            if imp.shown.get() && imp.reported.get().is_some() {
                imp.sharpening_changed.emit(&on);
            }
        }
    }
    pub fn on_sharpening_change(&self, owner: &impl IsA<gtk::Widget>, f: impl Fn(bool) + 'static) {
        let id = self
            .widget
            .imp()
            .sharpening_changed
            .connect(move |on| f(*on));
        let weak = self.widget.downgrade();
        owner.connect_destroy(move |_| {
            if let Some(widget) = weak.upgrade() {
                widget.imp().sharpening_changed.disconnect(id);
            }
        });
    }
    pub fn set_interactive(&self, on: bool) {
        if self.widget.imp().interactive.replace(on) != on {
            self.widget.apply_cursor();
        }
    }
    pub fn set_cursor(&self, cursor: &CursorImage) {
        if !cursor.rgba.is_empty()
            && (cursor.width == 0
                || cursor.height == 0
                || cursor.width > i32::MAX as u32 / 4
                || cursor.height > i32::MAX as u32
                || cursor.width as usize * cursor.height as usize * 4 != cursor.rgba.len())
        {
            return;
        }
        self.widget.imp().cursor.replace(Some(cursor.clone()));
        self.widget.apply_cursor();
    }
    /// Widget coordinates to desktop pixels, clamped to the desktop.
    pub fn desktop_point(&self, x: f64, y: f64) -> Option<(i32, i32)> {
        let scale = self.widget.scale();
        Some(
            self.widget
                .fit(self.widget.imp().desktop.get())?
                .desktop_point(x * scale, y * scale),
        )
    }
    /// Desktop pixels per widget unit.
    pub fn desktop_per_view(&self) -> f64 {
        self.widget
            .fit(self.widget.imp().desktop.get())
            .map_or(1., |fit| fit.desktop_per_view() * self.widget.scale())
    }
    /// GdkPaintable's snapshot does not carry the frame clock of the overview window.
    pub fn set_preview_target(&self, target: &gtk::Picture) {
        self.widget.imp().preview.set(Some(target));
    }

    /// The latest picture, live, for the overview. Shares the textures; no copy.
    pub fn paintable(&self) -> Option<gdk::Paintable> {
        let tile = self.widget.imp().tile.get_or_init(|| {
            let tile: TilePaintable = glib::Object::new();
            tile.imp().view.set(Some(&self.widget));
            tile
        });
        Some(tile.clone().upcast())
    }
}
