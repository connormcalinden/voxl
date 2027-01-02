use super::tile::{CAPTION, Tile};
use crate::model::AppModel;
use crate::ui::tabs::Status;
use gtk::{gdk, glib, graphene, gsk, prelude::*, subclass::prelude::*};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;
use uuid::Uuid;
use voxl_client_core::grid::{Direction, MachineGrid};
use voxl_client_core::{library::Machine, probe};

#[derive(Clone, Copy)]
struct Zoom {
    id: Uuid,
    // 0 at the tile, 1 at the desktop.
    amount: f64,
    frozen: Option<(i32, i32)>,
}

mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    pub struct Tiles {
        pub(super) items: RefCell<Vec<Tile>>,
        pub(super) origin: glib::WeakRef<gtk::Window>,
        pub(super) pointer: Cell<Option<(f64, f64)>>,
        pub(super) zoom: Cell<Option<Zoom>>,
        pub(super) tick: Cell<Option<gtk::TickCallbackId>>,
        /// What machines without a tab answered, and which round of questions is the last.
        pub(super) answers: RefCell<HashMap<Uuid, (Machine, Status)>>,
        pub(super) round: Cell<u64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Tiles {
        const NAME: &'static str = "VoxlOverviewTiles";
        type Type = super::Tiles;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Tiles {
        fn dispose(&self) {
            self.items.borrow_mut().clear();
        }
    }

    impl WidgetImpl for Tiles {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(zoom) = self.zoom.get() else {
                return self.parent_snapshot(snapshot);
            };
            let items = self.items.borrow();
            snapshot.push_opacity(1.0 - zoom.amount);
            for tile in items.iter() {
                if tile.id == Some(zoom.id) {
                    // Fade its caption without drawing a second, stationary desktop.
                    if let Some(card) = tile.picture.compute_bounds(&*self.obj()) {
                        snapshot.push_clip(&graphene::Rect::new(
                            card.x(),
                            card.y() + card.height(),
                            card.width(),
                            CAPTION as f32,
                        ));
                        self.obj().snapshot_child(&tile.button, snapshot);
                        snapshot.pop();
                    }
                } else {
                    self.obj().snapshot_child(&tile.button, snapshot);
                }
            }
            snapshot.pop();
            if let Some(tile) = items.iter().find(|t| t.id == Some(zoom.id)) {
                self.obj().draw_zoom(snapshot, tile, zoom.amount);
            }
        }

        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, direction: gtk::Orientation, width: i32) -> (i32, i32, i32, i32) {
            // Tell the viewport how tall the grid is with its smallest pictures.
            let min = if direction == gtk::Orientation::Vertical && width > 0 {
                self.obj().layout(width, 0).height as i32
            } else {
                0
            };
            (min, min, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            let (width, height) = self
                .zoom
                .get()
                .and_then(|z| z.frozen)
                .unwrap_or((width, height));
            let layout = self.obj().layout(width, height);
            for (item, r) in self.items.borrow().iter().zip(layout.pictures) {
                let rect = gtk::Allocation::new(
                    r.x as i32,
                    r.y as i32,
                    r.width as i32,
                    r.height as i32 + CAPTION,
                );
                item.button.size_allocate(&rect, -1);
            }
        }
    }
}

glib::wrapper! {
    pub struct Tiles(ObjectSubclass<imp::Tiles>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Tiles {
    fn layout(&self, width: i32, height: i32) -> MachineGrid {
        let aspects: Vec<_> = self.imp().items.borrow().iter().map(|t| t.aspect).collect();
        MachineGrid::new(&aspects, width.into(), height.into(), CAPTION.into())
    }

    // GTK can send motion when a tile appears or scrolls under a stationary
    // pointer. Only a change in surface coordinates should override the keyboard.
    pub fn track_pointer(&self) {
        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(|motion, x, y| {
            let Some(tiles) = motion.widget().and_downcast::<Tiles>() else {
                return;
            };
            let Some(point) = motion.current_event().and_then(|e| e.position()) else {
                return;
            };
            if tiles.imp().pointer.replace(Some(point)) == Some(point) {
                return;
            }
            if let Some(hit) = tiles.pick(x, y, gtk::PickFlags::DEFAULT)
                && let Some(button) = std::iter::successors(Some(hit), WidgetExt::parent)
                    .find(|widget| widget.is::<gtk::Button>())
                && !button.is_focus()
            {
                button.grab_focus();
            }
        });
        self.add_controller(motion);
    }

    pub fn stop_zoom(&self) {
        if let Some(tick) = self.imp().tick.take() {
            tick.remove();
        }
        self.imp().zoom.set(None);
    }

    // A live picture travels between its actual allocations, including any
    // letterboxing, scroll offset and the new desktop size on the way out.
    pub fn zoom(&self, model: &AppModel, panel: &gtk::Revealer, opening: bool) -> bool {
        if !panel.is_mapped()
            || !panel.settings().is_gtk_enable_animations()
            || !panel
                .root()
                .and_downcast::<gtk::Window>()
                .is_some_and(|w| w.is_active())
        {
            return false;
        }
        let Some(session) = model.selected().filter(|s| s.is_live()) else {
            return false;
        };
        let zoom = Zoom {
            id: session.id,
            amount: if opening { 1.0 } else { 0.0 },
            frozen: (!opening).then(|| (self.width(), self.height())),
        };
        self.imp().zoom.set(Some(zoom));
        let session = Rc::downgrade(&session);
        let panel = panel.downgrade();
        let start = glib::monotonic_time();
        let tick = self.add_tick_callback(move |tiles, clock| {
            let elapsed = (clock.frame_time() - start).max(0);
            let progress = (elapsed as f64 / 280_000.0).min(1.0);
            let remaining = (1.0 - progress).powi(3);
            let amount = if opening { remaining } else { 1.0 - remaining };
            tiles.imp().zoom.set(Some(Zoom { amount, ..zoom }));
            tiles.queue_draw();
            // Give the first full-size frame up to another 480 ms to arrive.
            let waiting = !opening
                && elapsed < 760_000
                && session.upgrade().is_some_and(|s| {
                    s.is_live() && !s.takes_input() && !s.hello().is_some_and(|h| h.read_only)
                });
            if progress < 1.0 || waiting {
                return glib::ControlFlow::Continue;
            }
            tiles.imp().tick.take();
            tiles.imp().zoom.set(None);
            if !opening && let Some(panel) = panel.upgrade() {
                panel.set_reveal_child(false);
            }
            glib::ControlFlow::Break
        });
        self.imp().tick.set(Some(tick));
        true
    }

    fn draw_zoom(&self, snapshot: &gtk::Snapshot, tile: &Tile, amount: f64) {
        let Some(session) = tile.session.upgrade() else {
            return;
        };
        let Some(area) = session.view.widget().compute_bounds(self) else {
            return;
        };
        let Some(from) = tile.picture.compute_bounds(self) else {
            return;
        };
        let Some(picture) = tile.picture.paintable() else {
            return;
        };
        let aspect = tile.aspect as f32;
        let w = area.width().min(area.height() * aspect);
        let h = w / aspect;
        let to = graphene::Rect::new(
            area.x() + (area.width() - w) / 2.0,
            area.y() + (area.height() - h) / 2.0,
            w,
            h,
        );
        let frame = from.interpolate(&to, amount);
        if frame.width() <= 0.0 || frame.height() <= 0.0 {
            return;
        }
        snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(frame, 11.0));
        snapshot.translate(&graphene::Point::new(frame.x(), frame.y()));
        picture.snapshot(snapshot, frame.width().into(), frame.height().into());
        snapshot.pop();
    }

    pub fn clear(&self) {
        self.imp().items.borrow_mut().clear();
    }

    pub fn cancel(&self, model: &AppModel) {
        let origin = self.imp().origin.upgrade();
        model.set_showing_all(false);
        if let Some(window) = origin.filter(|w| w.is_visible()) {
            window.present();
        }
    }

    pub fn refresh(&self, model: &Rc<AppModel>, opening: bool) {
        let expanded: HashSet<_> = model.expanded().iter().map(|s| s.id).collect();
        let open: HashMap<_, _> = model
            .tab_order()
            .into_iter()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        let mut machines = model.machines();
        machines.sort_by_key(|m| open.get(&m.id).copied().unwrap_or(usize::MAX));

        let mut old: HashMap<_, _> = self
            .imp()
            .items
            .take()
            .into_iter()
            .map(|t| (t.id, t))
            .collect();
        let selected = if opening {
            let pointer = self
                .display()
                .default_seat()
                .and_then(|seat| seat.pointer());
            self.imp().pointer.set(pointer.and_then(|p| {
                let (x, y, _) = self.native()?.surface()?.device_position(&p)?;
                Some((x, y))
            }));
            // The main window was just presented. The machine that invoked the
            // overview may still have focus in a window of its own.
            let origin = model.expanded().into_iter().find_map(|s| {
                let window = s.view.widget().root().and_downcast::<gtk::Window>()?;
                window.is_active().then_some((s.id, window))
            });
            self.imp().origin.set(origin.as_ref().map(|(_, w)| w));
            origin
                .map(|(id, _)| id)
                .or_else(|| model.selected().map(|s| s.id))
                .map(Some)
        } else {
            old.values().find(|t| t.button.is_focus()).map(|t| t.id)
        };
        // Keep cached health checks only for machines that still exist at
        // the same address and with the same certificate.
        let mut cached = self.imp().answers.take();
        let mut items = Vec::with_capacity(machines.len() + 1);
        for machine in machines {
            let id = Some(machine.id);
            let mut tile = old.remove(&id).unwrap_or_else(|| Tile::new(id, model));
            tile.show(
                &machine.name,
                model.session(machine.id).as_ref(),
                expanded.contains(&machine.id),
            );
            if let Some(answer) = cached.remove(&machine.id).filter(|(m, _)| m == &machine) {
                tile.answered(Some(answer.1));
                self.imp().answers.borrow_mut().insert(machine.id, answer);
            }
            items.push(tile);
        }
        items.push(old.remove(&None).unwrap_or_else(|| Tile::new(None, model)));
        drop(old);
        let mut previous = None;
        for tile in &items {
            tile.button.insert_after(self, previous);
            previous = Some(&tile.button);
        }
        let target = items
            .iter()
            .find(|t| Some(t.id) == selected)
            .unwrap_or(&items[0])
            .button
            .clone();
        self.imp().items.replace(items);
        self.queue_resize();
        self.preview(true);
        target.grab_focus();
    }

    pub fn update(&self, model: &AppModel, id: Uuid) {
        let mut items = self.imp().items.borrow_mut();
        if let Some(tile) = items.iter_mut().find(|t| t.id == Some(id))
            && let Some(machine) = model.machine(id)
        {
            let aspect = tile.aspect;
            tile.show(
                &machine.name,
                model.session(id).as_ref(),
                model.expanded().iter().any(|s| s.id == id),
            );
            tile.answered(self.imp().answers.borrow().get(&id).map(|a| a.1));
            if tile.aspect != aspect {
                self.queue_resize();
            }
        }
    }

    /// Asks the machines without a tab whether they answer, and again while the overview is
    /// open. As in the tray's menu: no password, and nothing that wakes a display.
    pub fn ask(&self, model: &Rc<AppModel>) {
        const AGAIN: Duration = Duration::from_secs(10);
        let round = self.imp().round.get() + 1;
        self.imp().round.set(round);
        for machine in model.machines() {
            if model.session(machine.id).is_some() {
                continue;
            }
            let id = machine.id;
            let asked = model.runtime().spawn(async move {
                let problem = probe::problem(&machine).await;
                (machine, problem)
            });
            let (weak, model) = (self.downgrade(), Rc::downgrade(model));
            glib::spawn_future_local(async move {
                let Ok((machine, problem)) = asked.await else {
                    return;
                };
                let (Some(tiles), Some(model)) = (weak.upgrade(), model.upgrade()) else {
                    return;
                };
                if tiles.imp().round.get() != round || model.machine(id).as_ref() != Some(&machine)
                {
                    return;
                }
                let status = problem.map_or(Status::AVAILABLE, |p| Status::of_state(&p));
                tiles
                    .imp()
                    .answers
                    .borrow_mut()
                    .insert(id, (machine, status));
                tiles.update(&model, id);
            });
        }
        let (weak, model) = (self.downgrade(), Rc::downgrade(model));
        glib::timeout_add_local_once(AGAIN, move || {
            if let (Some(tiles), Some(model)) = (weak.upgrade(), model.upgrade())
                && tiles.imp().round.get() == round
                && tiles.is_mapped()
                && model.is_showing_all()
            {
                tiles.ask(&model);
            }
        });
    }

    pub fn preview(&self, on: bool) {
        let on = on
            && self.is_mapped()
            && self.toplevel().is_some_and(|t| {
                !t.state()
                    .intersects(gdk::ToplevelState::MINIMIZED | gdk::ToplevelState::SUSPENDED)
            });
        for tile in self.imp().items.borrow().iter() {
            tile.preview(on);
        }
    }

    pub fn toplevel(&self) -> Option<gdk::Toplevel> {
        self.native()?.surface()?.dynamic_cast().ok()
    }

    pub fn navigate(&self, direction: Direction) {
        let items = self.imp().items.borrow();
        let Some(index) = items.iter().position(|t| t.button.is_focus()) else {
            return;
        };
        let next = self
            .layout(self.width(), self.height())
            .move_from(index, direction);
        items[next].button.grab_focus();
    }
}
