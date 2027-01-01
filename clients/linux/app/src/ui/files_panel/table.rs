use super::{LocalName, Panel, RemoteFile, drag};
use gtk::{gdk, gio, glib, prelude::*};
use std::collections::HashSet;
use std::rc::{Rc, Weak};

pub(super) struct Table {
    pub view: gtk::ColumnView,
    rows: gio::ListStore,
    selection: gtk::MultiSelection,
}

impl Table {
    pub fn new() -> Self {
        let rows = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::MultiSelection::new(Some(rows.clone()));
        let view = gtk::ColumnView::new(Some(selection.clone()));
        view.set_reorderable(false);
        view.set_enable_rubberband(true);
        view.update_property(&[gtk::accessible::Property::Label("Files")]);
        Self {
            view,
            rows,
            selection,
        }
    }

    pub fn connect(&self, panel: &Rc<Panel>) {
        let weak = Rc::downgrade(panel);
        let name = column("Name", move |item, file| {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let name = LocalName::clean(&file.name);
            let icon = if file.is_folder {
                "folder-symbolic"
            } else {
                "text-x-generic-symbolic"
            };
            row.append(&gtk::Image::from_icon_name(icon));
            row.append(&label(&name));
            row.set_tooltip_text(Some(&name));
            row.add_controller(source(weak.clone(), item.downgrade()));
            row.upcast()
        });
        name.set_expand(true);
        self.view.append_column(&name);
        self.view.append_column(&column("Size", |_, file| {
            let size = if file.is_folder {
                "–".into()
            } else {
                glib::format_size(file.size)
            };
            detail(&size)
        }));
        self.view.append_column(&column("Date Modified", |_, file| {
            detail(&modified(file.modified))
        }));
        self.view.connect_activate(glib::clone!(
            #[weak]
            panel,
            move |_, index| {
                panel.table.select(index);
                panel.open();
            }
        ));
        self.selection.connect_selection_changed(glib::clone!(
            #[weak]
            panel,
            move |_, _, _| panel.update_download()
        ));
    }

    fn select(&self, index: u32) {
        if !self.selection.is_selected(index) {
            self.selection.select_item(index, true);
        }
    }

    pub fn has_selection(&self) -> bool {
        !self.selection.selection().is_empty()
    }

    pub fn chosen(&self) -> Vec<RemoteFile> {
        let set = self.selection.selection();
        (0..set.size() as u32)
            .filter_map(|n| {
                let item = self
                    .rows
                    .item(set.nth(n))?
                    .downcast::<glib::BoxedAnyObject>()
                    .ok()?;
                Some(item.borrow::<RemoteFile>().clone())
            })
            .collect()
    }

    pub fn clear(&self) {
        self.rows.remove_all();
    }

    /// Keep the same files selected even if a new upload moves them down the list.
    pub fn fill(&self, files: Vec<RemoteFile>) {
        if files.len() == self.rows.n_items() as usize
            && self
                .rows
                .iter::<glib::BoxedAnyObject>()
                .zip(&files)
                .all(|(row, f)| row.is_ok_and(|row| &*row.borrow::<RemoteFile>() == f))
        {
            return;
        }
        let names: HashSet<_> = self.chosen().into_iter().map(|f| f.name).collect();
        let selected = gtk::Bitset::new_empty();
        let rows: Vec<_> = files
            .into_iter()
            .enumerate()
            .map(|(i, file)| {
                if names.contains(&file.name) {
                    selected.add(i as u32);
                }
                glib::BoxedAnyObject::new(file)
            })
            .collect();
        self.rows.splice(0, self.rows.n_items(), &rows);
        self.selection
            .set_selection(&selected, &gtk::Bitset::new_range(0, self.rows.n_items()));
    }
}

fn source(panel: Weak<Panel>, item: glib::WeakRef<gtk::ListItem>) -> gtk::DragSource {
    let source = gtk::DragSource::builder()
        .actions(gdk::DragAction::COPY)
        .build();
    source.connect_prepare(move |_, _, _| {
        let panel = panel.upgrade()?;
        let session = panel.session()?;
        if !session.file_access()?.download {
            return None;
        }
        let position = item.upgrade()?.position();
        if position == gtk::INVALID_LIST_POSITION {
            return None;
        }
        panel.table.select(position);
        let folder = panel.folder(&session);
        Some(drag::promise(session, folder, panel.table.chosen()))
    });
    source
}

fn column(
    title: &str,
    cell: impl Fn(&gtk::ListItem, &RemoteFile) -> gtk::Widget + 'static,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_bind(move |_, object| {
        let item = object.downcast_ref::<gtk::ListItem>().expect("column cell");
        if let Some(row) = item.item().and_downcast::<glib::BoxedAnyObject>() {
            item.set_child(Some(&cell(item, &row.borrow::<RemoteFile>())));
        }
    });
    gtk::ColumnViewColumn::new(Some(title), Some(factory))
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build()
}

fn detail(text: &str) -> gtk::Widget {
    let label = label(text);
    label.add_css_class("dim-label");
    label.upcast()
}

fn modified(ms: f64) -> String {
    let Ok(date) = glib::DateTime::from_unix_local((ms / 1000.0).floor() as i64) else {
        return "–".into();
    };
    let today = glib::DateTime::now_local().is_ok_and(|now| now.ymd() == date.ymd());
    date.format(if today { "%H:%M" } else { "%x" })
        .map_or_else(|_| "–".into(), |s| s.to_string())
}

#[test]
#[ignore = "run only under test-desktop.sh"]
fn refresh_keeps_selection_by_remote_name() {
    assert!(std::env::var_os("VOXL_TEST_ROOT").is_some());
    gtk::test_synced(|| {
        let file = |name: &str| RemoteFile {
            name: name.into(),
            is_folder: false,
            size: 1,
            modified: 1.0,
        };
        let table = Table::new();
        // Two names look alike after cleaning. Only the one actually chosen is saved.
        table.fill(vec![file("a"), file("b"), file("a\u{202e}")]);
        table.selection.select_item(1, false);
        table.selection.select_item(2, false);
        table.fill(vec![file("c"), file("a\u{202e}"), file("a"), file("b")]);
        assert_eq!(table.chosen(), [file("a\u{202e}"), file("b")]);
        table.fill(vec![file("a")]);
        assert!(!table.has_selection());
    });
}
