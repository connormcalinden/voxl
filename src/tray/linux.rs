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
        image: image(include_bytes!("../../web/favicon.ico")),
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

/// The PNGs in an .ico file, as the tray wants them: ARGB, big-endian.
fn image(ico: &[u8]) -> Vec<ksni::Icon> {
    let u32_at = |at: usize| -> Option<usize> {
        let b = ico.get(at..at + 4)?;
        Some(u32::from_le_bytes(b.try_into().ok()?) as usize)
    };
    let count = ico.get(4).copied().unwrap_or(0) as usize;
    (0..count)
        .filter_map(|i| {
            let (len, at) = (u32_at(6 + 16 * i + 8)?, u32_at(6 + 16 * i + 12)?);
            let png = ico.get(at..at.checked_add(len)?)?;
            let mut reader = png::Decoder::new(std::io::Cursor::new(png))
                .read_info()
                .ok()?;
            let mut data = vec![0; reader.output_buffer_size()?];
            let frame = reader.next_frame(&mut data).ok()?;
            if (frame.color_type, frame.bit_depth) != (png::ColorType::Rgba, png::BitDepth::Eight) {
                return None;
            }
            data.truncate(frame.buffer_size());
            data.chunks_exact_mut(4).for_each(|p| p.rotate_right(1));
            Some(ksni::Icon {
                width: frame.width as i32,
                height: frame.height as i32,
                data,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_the_icon() {
        let icons = super::image(include_bytes!("../../web/favicon.ico"));
        let sizes: Vec<_> = icons
            .iter()
            .map(|i| (i.width, i.height, i.data.len()))
            .collect();
        assert_eq!(sizes, [(16, 16, 1024), (32, 32, 4096)]);
        // Alpha first.
        assert!(icons[1]
            .data
            .chunks_exact(4)
            .any(|p| p == [255, 255, 255, 255]));
        assert!(super::image(b"\0\0\x01\0\x09\0short").is_empty());
    }
}
