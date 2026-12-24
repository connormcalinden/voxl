//! The icon in a Mac's menu bar. AppKit wants the main thread and its own event loop, both of
//! which this process has to itself.

use super::{read_menus, tell, Item, Menu};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSControlStateValueOff, NSControlStateValueOn,
    NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSStatusBar,
};
use objc2_foundation::{NSData, NSObject, NSObjectProtocol, NSSize, NSString};
use parking_lot::Mutex;

static MENU: Mutex<Menu> = Mutex::new(Menu {
    tip: String::new(),
    items: Vec::new(),
});

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Target doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VoxlTrayTarget"]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSMenuDelegate for Target {
        /// The menu is only filled when it's about to open, so it never changes under the mouse.
        #[unsafe(method(menuNeedsUpdate:))]
        fn needs_update(&self, menu: &NSMenu) {
            menu.removeAllItems();
            let latest = MENU.lock().clone();
            for item in &latest.items {
                menu.addItem(&self.entry(item));
            }
        }
    }

    impl Target {
        #[unsafe(method(pick:))]
        fn pick(&self, item: &NSMenuItem) {
            if let Some(id) = item.representedObject() {
                if let Ok(id) = id.downcast::<NSString>() {
                    tell(&id.to_string());
                }
            }
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }

    fn entry(&self, item: &Item) -> Retained<NSMenuItem> {
        let mtm = self.mtm();
        if item.label.is_empty() {
            return NSMenuItem::separatorItem(mtm);
        }
        let entry = NSMenuItem::new(mtm);
        entry.setTitle(&NSString::from_str(&item.label));
        entry.setEnabled(item.enabled);
        entry.setState(if item.on == Some(true) {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        if !item.items.is_empty() {
            let menu = NSMenu::new(mtm);
            menu.setAutoenablesItems(false);
            for option in &item.items {
                menu.addItem(&self.entry(option));
            }
            entry.setSubmenu(Some(&menu));
        } else if !item.id.is_empty() {
            // SAFETY: the target has this method, and lives as long as the process.
            unsafe {
                entry.setTarget(Some(self));
                entry.setAction(Some(sel!(pick:)));
                entry.setRepresentedObject(Some(&NSString::from_str(&item.id)));
            }
        }
        entry
    }
}

pub fn run(parse: impl Fn(&str) -> Option<Menu> + Send + 'static) -> ! {
    let Some(mtm) = MainThreadMarker::new() else {
        std::process::exit(super::NO_TRAY)
    };
    let app = NSApplication::sharedApplication(mtm);
    // No icon in the Dock, and it never comes to the front.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let target = Target::new(mtm);
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
    // NSSquareStatusItemLength
    let status = NSStatusBar::systemStatusBar().statusItemWithLength(-2.0);
    status.setMenu(Some(&menu));
    if let Some(button) = status.button(mtm) {
        let data = NSData::with_bytes(include_bytes!("mac.png"));
        match NSImage::initWithData(NSImage::alloc(), &data) {
            Some(image) => {
                image.setSize(NSSize::new(18.0, 18.0));
                // macOS draws it black or white, whichever the menu bar needs.
                image.setTemplate(true);
                button.setImage(Some(&image));
            }
            None => button.setTitle(&NSString::from_str("Voxl")),
        }
        button.setToolTip(Some(&NSString::from_str("Voxl")));
    }
    std::thread::spawn(move || read_menus(parse, |menu| *MENU.lock() = menu));
    app.run();
    std::process::exit(0)
}
