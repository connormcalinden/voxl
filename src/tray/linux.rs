//! The icon on a Linux desktop: a StatusNotifierItem over D-Bus, which KDE Plasma and most
//! others show; GNOME needs its AppIndicator extension.

use super::{read_menus, tell, Item, Menu, NO_TRAY};
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};

struct Icon {
    menu: Menu,
    image: Vec<ksni::Icon>,
}

pub fn run(parse: impl Fn(&str) -> Option<Menu>) -> ! {
    let icon = Icon {
        menu: Menu::default(),
        image: [16, 22, 24, 32, 48].map(image).into(),
    };
    // voxl can start before the panel does.
    match icon.assume_sni_available(true).spawn() {
        Ok(handle) => read_menus(parse, |menu| {
            let _ = handle.update(|icon| icon.menu = menu);
        }),
        Err(e) => {
            eprintln!("no system tray: {e}");
            std::process::exit(NO_TRAY)
        }
    }
}

impl ksni::Tray for Icon {
    // A plain click opens the menu too: there is nothing else to open.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "voxl".into()
    }
    fn title(&self) -> String {
        "Voxl".into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.image.clone()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Voxl".into(),
            description: self.menu.tip.clone(),
            ..Default::default()
        }
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.menu.items.iter().map(entry).collect()
    }
}

/// Underscores mark a menu's shortcut letters.
fn label(item: &Item) -> String {
    item.label.replace('_', "__")
}

fn entry(item: &Item) -> MenuItem<Icon> {
    if item.label.is_empty() {
        return MenuItem::Separator;
    }
    let (label, enabled, id) = (label(item), item.enabled, item.id.clone());
    if !item.items.is_empty() {
        let options = &item.items;
        let ids: Vec<String> = options.iter().map(|o| o.id.clone()).collect();
        let group = RadioGroup {
            selected: options
                .iter()
                .position(|o| o.on == Some(true))
                .unwrap_or(usize::MAX),
            select: Box::new(move |_, n| tell(&ids[n])),
            options: options
                .iter()
                .map(|o| RadioItem {
                    label: self::label(o),
                    enabled: o.enabled,
                    ..Default::default()
                })
                .collect(),
        };
        return SubMenu {
            label,
            enabled,
            submenu: vec![group.into()],
            ..Default::default()
        }
        .into();
    }
    match item.on {
        // The tick follows when voxl sends the next menu.
        Some(checked) => CheckmarkItem {
            label,
            enabled,
            checked,
            activate: Box::new(move |_| tell(&id)),
            ..Default::default()
        }
        .into(),
        None => StandardItem {
            label,
            enabled,
            activate: Box::new(move |_| tell(&id)),
            ..Default::default()
        }
        .into(),
    }
}

/// Voxl's mark, `size` pixels wide, as the tray wants it: ARGB. It has no background, since
/// many panels paint every icon in one colour, and its own colour shows on light and dark ones.
fn image(size: usize) -> ksni::Icon {
    const MARK: [[bool; 3]; 3] = [
        [true, true, true],
        [false, true, false],
        [true, false, true],
    ];
    let cell = size * 3 / 4 / 3;
    let margin = (size - 3 * cell) / 2;
    let at = |i: usize| i.checked_sub(margin).map(|i| i / cell);
    let inked = |x, y| {
        at(y)
            .zip(at(x))
            .and_then(|(y, x)| MARK.get(y)?.get(x).copied())
            .unwrap_or(false)
    };
    ksni::Icon {
        width: size as i32,
        height: size as i32,
        data: (0..size * size)
            .flat_map(|i| match inked(i % size, i / size) {
                true => [0xff, 0x4c, 0x8d, 0xff],
                false => [0; 4],
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn draws_the_mark_without_a_background() {
        for size in [16, 22, 24, 32, 48] {
            let icon = super::image(size);
            assert_eq!(icon.data.len(), size * size * 4);
            let alpha = |x: usize, y: usize| icon.data[(y * size + x) * 4];
            let (first, middle, last) = (size / 4, size / 2, size - 1 - size / 4);
            assert_eq!(alpha(0, 0), 0);
            assert_eq!([first, middle, last].map(|x| alpha(x, first)), [255; 3]);
            assert_eq!([first, middle, last].map(|x| alpha(x, middle)), [0, 255, 0]);
            assert_eq!([first, middle, last].map(|x| alpha(x, last)), [255, 0, 255]);
        }
    }
}
