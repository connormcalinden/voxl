//! An extra display that exists only in software, with whatever shape and sharpness a viewer
//! asks for. macOS has no public API for one. CoreGraphics carries four undocumented classes
//! that every such app uses: CGVirtualDisplayDescriptor (the monitor: name, identity, size),
//! CGVirtualDisplayMode, CGVirtualDisplaySettings (its modes) and CGVirtualDisplay (the
//! display, which lasts as long as the object does, and at most as long as the process).
//!
//! Because Apple may change them in any update, they are looked up at run time and every
//! method's argument types are compared with the ones below before it is called. Calls go
//! through `send`, which also catches Objective-C exceptions. So a macOS that moved them
//! costs this feature and nothing else.
//!
//! What is known about the classes comes from (read, not copied):
//! - declarations: class dumps in github.com/w0lfschild/macOS_headers (CoreGraphics 1336) and
//!   Chromium's ui/display/mac/test/virtual_display_mac_util.mm (BSD)
//! - measured behaviour on macOS 26: github.com/go-macos/virtualdisplay (BSD)
//! - HiDPI modes: github.com/sammcj/force-hidpi, lyonDan/vdscreen and
//!   knightynite/HiDPIVirtualDisplay (all MIT)

use super::ffi::*;
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, NSObject, Sel};
use objc2::{msg_send, ClassType};
use objc2_foundation::{NSArray, NSException, NSInvocation, NSMethodSignature, NSString};
use plan::{Attempt, Kind, Seen, Snapshot};
use std::ffi::{c_void, CStr};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub use plan::Spec;

/// The parts that need no Mac: sizes, identities and which recipes to try.
mod plan {
    /// A display's size in points (what windows are laid out in), whether each point is two
    /// pixels wide and high, and its refresh rate (0 for 60).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Spec {
        pub points: (u32, u32),
        pub hidpi: bool,
        pub hz: u32,
    }

    pub const MIN: (u32, u32) = (640, 480);
    pub const MAX: (u32, u32) = (3840, 2400);
    /// The most pixels the display may ever have. It's fixed when the display is made, so
    /// asking for the largest leaves room to resize it in place.
    pub const RESERVE: (u32, u32) = (MAX.0 * 2, MAX.1 * 2);

    impl Spec {
        /// The nearest display Voxl offers: within the limits, and even, as the encoder and
        /// halved modes need.
        pub fn fit(self) -> Spec {
            Spec {
                points: (
                    self.points.0.clamp(MIN.0, MAX.0) & !1,
                    self.points.1.clamp(MIN.1, MAX.1) & !1,
                ),
                hidpi: self.hidpi,
                hz: match self.hz {
                    0 => 60,
                    hz => hz.clamp(30, 240),
                },
            }
        }

        pub fn pixels(self) -> (u32, u32) {
            let scale = if self.hidpi { 2 } else { 1 };
            (self.points.0 * scale, self.points.1 * scale)
        }
    }

    /// The monitor's size in millimetres: 110 points per inch, like Apple's. macOS 26 never
    /// brings up a small monitor (under some 160 cm2) that has many pixels reserved, so
    /// small ones claim to be larger.
    pub fn millimetres(points: (u32, u32)) -> (f64, f64) {
        const LEAST: f64 = 40_000.0;
        let (w, h) = (
            points.0 as f64 * 25.4 / 110.0,
            points.1 as f64 * 25.4 / 110.0,
        );
        let grow = (LEAST / (w * h)).sqrt().max(1.0);
        (w * grow, h * grow)
    }

    /// "VXL" as monitors encode their maker. Creation fails when it's zero.
    pub const VENDOR: u32 = 0x5b0c;
    pub const PRODUCT: u32 = 0x5644;
    /// macOS refuses a second display with the identity of one that exists, so there are a
    /// few. It also remembers settings and stores a colour profile for each identity for
    /// good, so there are only a few, and always the same ones.
    pub const SLOTS: u32 = 8;

    /// The serial number of an identity. Sharp and plain displays have their own, as macOS
    /// brings a monitor it knows back at the scale it had.
    pub fn serial(hidpi: bool, slot: u32) -> u32 {
        0x100 + if hidpi { 0x10 } else { 0 } + slot
    }

    /// One way to ask for a display.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Attempt {
        pub spec: Spec,
        /// The most pixels it may have, now and after resizing.
        pub limit: (u32, u32),
        /// Whether to also offer the mode in which every pixel is a point.
        pub both: bool,
    }

    impl Attempt {
        /// Modes are given in points. With HiDPI on and enough pixels allowed, macOS makes
        /// the sharp version of each by itself.
        pub fn modes(&self) -> Vec<(u32, u32)> {
            let mut modes = vec![self.spec.points];
            if self.both && self.spec.hidpi {
                modes.push(self.spec.pixels());
            }
            modes
        }
    }

    /// The ways to ask for `spec`, best first. The last ones give up sharpness: macOS has no
    /// HiDPI modes for some small displays, and some chips none for the largest.
    pub fn attempts(spec: Spec) -> Vec<Attempt> {
        let ask = |spec: Spec, limit, both| Attempt { spec, limit, both };
        let safe = Spec { hz: 60, ..spec };
        let plain = Spec {
            hidpi: false,
            ..safe
        };
        let mut list = vec![ask(spec, RESERVE, false)];
        if spec.hidpi {
            list.push(ask(safe, safe.pixels(), true));
            list.push(ask(plain, RESERVE, false));
        }
        list.push(ask(plain, plain.points, false));
        list
    }

    /// What macOS says about a display.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Snapshot {
        pub active: bool,
        pub mirrored: bool,
        pub main: bool,
        /// No other display is active.
        pub alone: bool,
        pub points: (u32, u32),
        /// Unknown when macOS won't tell this process the display's mode.
        pub pixels: Option<(u32, u32)>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Seen {
        Ready,
        /// Right as far as macOS tells.
        Unconfirmed,
        Missing,
        Mirrored,
        /// It took the menu bar from a real display.
        Main,
        Size,
        Scale,
    }

    pub fn judge(s: &Snapshot, want: Spec) -> Seen {
        if s.mirrored {
            Seen::Mirrored
        } else if !s.active {
            Seen::Missing
        } else if s.points != want.points {
            Seen::Size
        } else if s.main && !s.alone {
            Seen::Main
        } else {
            match s.pixels {
                None => Seen::Unconfirmed,
                Some(p) if p == want.pixels() => Seen::Ready,
                Some(_) => Seen::Scale,
            }
        }
    }

    /// The types in the methods Voxl calls.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Kind {
        Void,
        Object,
        U32,
        F64,
        Size,
        Point,
        Bool,
    }

    impl Kind {
        /// Whether the Objective-C runtime's name for a type is this one.
        pub fn is(self, encoding: &str) -> bool {
            // Qualifiers (const, in, out, oneway...) don't change how a value is passed.
            let e = encoding.trim_start_matches(['r', 'n', 'N', 'o', 'O', 'R', 'V']);
            match self {
                Kind::Void => e == "v",
                // "@", a class name after it, or "@?" for a block.
                Kind::Object => e.starts_with('@'),
                Kind::U32 => e == "I",
                Kind::F64 => e == "d",
                Kind::Size => e == "{CGSize=dd}",
                Kind::Point => e == "{CGPoint=dd}",
                // A real bool on Apple silicon, a signed char on Intel.
                Kind::Bool => e == "B" || e == "c",
            }
        }
    }
}

struct Method {
    class: &'static CStr,
    selector: &'static CStr,
    args: &'static [Kind],
    ret: Kind,
}

macro_rules! methods {
    ($($name:ident = $class:literal $selector:literal ($($arg:ident),*) -> $ret:ident;)*) => {
        $(const $name: Method = Method {
            class: $class,
            selector: $selector,
            args: &[$(Kind::$arg),*],
            ret: Kind::$ret,
        };)*
    };
}

methods! {
    DESCRIPTOR = c"CGVirtualDisplayDescriptor" c"init" () -> Object;
    SET_NAME = c"CGVirtualDisplayDescriptor" c"setName:" (Object) -> Void;
    SET_MAX_WIDE = c"CGVirtualDisplayDescriptor" c"setMaxPixelsWide:" (U32) -> Void;
    SET_MAX_HIGH = c"CGVirtualDisplayDescriptor" c"setMaxPixelsHigh:" (U32) -> Void;
    SET_SIZE = c"CGVirtualDisplayDescriptor" c"setSizeInMillimeters:" (Size) -> Void;
    SET_VENDOR = c"CGVirtualDisplayDescriptor" c"setVendorID:" (U32) -> Void;
    SET_PRODUCT = c"CGVirtualDisplayDescriptor" c"setProductID:" (U32) -> Void;
    SET_SERIAL = c"CGVirtualDisplayDescriptor" c"setSerialNum:" (U32) -> Void;
    SET_SERIAL_NEW = c"CGVirtualDisplayDescriptor" c"setSerialNumber:" (U32) -> Void;
    SET_QUEUE = c"CGVirtualDisplayDescriptor" c"setQueue:" (Object) -> Void;
    SET_QUEUE_OLD = c"CGVirtualDisplayDescriptor" c"setDispatchQueue:" (Object) -> Void;
    SET_RED = c"CGVirtualDisplayDescriptor" c"setRedPrimary:" (Point) -> Void;
    SET_GREEN = c"CGVirtualDisplayDescriptor" c"setGreenPrimary:" (Point) -> Void;
    SET_BLUE = c"CGVirtualDisplayDescriptor" c"setBluePrimary:" (Point) -> Void;
    SET_WHITE = c"CGVirtualDisplayDescriptor" c"setWhitePoint:" (Point) -> Void;
    SET_ENDED = c"CGVirtualDisplayDescriptor" c"setTerminationHandler:" (Object) -> Void;
    MODE = c"CGVirtualDisplayMode" c"initWithWidth:height:refreshRate:" (U32, U32, F64) -> Object;
    SETTINGS = c"CGVirtualDisplaySettings" c"init" () -> Object;
    SET_MODES = c"CGVirtualDisplaySettings" c"setModes:" (Object) -> Void;
    SET_HIDPI = c"CGVirtualDisplaySettings" c"setHiDPI:" (U32) -> Void;
    DISPLAY = c"CGVirtualDisplay" c"initWithDescriptor:" (Object) -> Object;
    APPLY = c"CGVirtualDisplay" c"applySettings:" (Object) -> Bool;
    DISPLAY_ID = c"CGVirtualDisplay" c"displayID" () -> U32;
}

/// Methods there is no display without. Of a row, the first that this macOS has is used.
const REQUIRED: [&[Method]; 16] = [
    &[DESCRIPTOR],
    &[SET_NAME],
    &[SET_MAX_WIDE],
    &[SET_MAX_HIGH],
    &[SET_SIZE],
    &[SET_VENDOR],
    &[SET_PRODUCT],
    SET_SERIALS,
    SET_QUEUES,
    &[MODE],
    &[SETTINGS],
    &[SET_MODES],
    &[SET_HIDPI],
    &[DISPLAY],
    &[APPLY],
    &[DISPLAY_ID],
];
const SET_SERIALS: &[Method] = &[SET_SERIAL, SET_SERIAL_NEW];
const SET_QUEUES: &[Method] = &[SET_QUEUE, SET_QUEUE_OLD];

impl Method {
    fn name(&self) -> String {
        format!(
            "[{} {}]",
            self.class.to_string_lossy(),
            self.selector.to_string_lossy()
        )
    }

    /// The method's signature, if this macOS has it with the expected types.
    fn signature(&self) -> Result<Retained<NSMethodSignature>, String> {
        let class = AnyClass::get(self.class)
            .ok_or_else(|| format!("this macOS has no {}", self.class.to_string_lossy()))?;
        // The question below is one only NSObject's subclasses answer.
        let mut root = class;
        while let Some(parent) = root.superclass() {
            root = parent;
        }
        if root != NSObject::class() {
            return Err(format!("{} changed", self.class.to_string_lossy()));
        }
        let selector = Sel::register(self.selector);
        // Nil when the class lacks the method.
        let signature: Option<Retained<NSMethodSignature>> =
            unsafe { msg_send![class, instanceMethodSignatureForSelector: selector] };
        let signature = signature.ok_or_else(|| format!("this macOS has no {}", self.name()))?;
        let is = |kind: Kind, encoding: NonNull<std::ffi::c_char>| {
            kind.is(&unsafe { CStr::from_ptr(encoding.as_ptr()) }.to_string_lossy())
        };
        // Two arguments are the object and the selector.
        let same = signature.numberOfArguments() == self.args.len() + 2
            && is(self.ret, signature.methodReturnType())
            && (self.args.iter().enumerate())
                .all(|(i, &kind)| is(kind, signature.getArgumentTypeAtIndex(i + 2)));
        if same {
            Ok(signature)
        } else {
            Err(format!("{} takes other values on this macOS", self.name()))
        }
    }
}

/// The first of `methods` that this macOS has.
fn first(methods: &'static [Method]) -> Result<&'static Method, String> {
    let mut error = String::new();
    for m in methods {
        match m.signature() {
            Ok(_) => return Ok(m),
            Err(e) => error = e,
        }
    }
    Err(error)
}

// Sends the message without arguments in the `Message` it is given. An Objective-C exception
// may not pass through a Rust function: release builds (panic = "abort") would end voxl
// there, which is also why `objc2::exception::catch` is no use. This jumps to objc_msgSend,
// so it is not on the stack when the exception goes by.
#[cfg(target_arch = "aarch64")]
std::arch::global_asm!(
    ".section __TEXT,__text,regular,pure_instructions",
    ".private_extern _voxl_send_message",
    ".globl _voxl_send_message",
    ".p2align 2",
    "_voxl_send_message:",
    "ldp x0, x1, [x0]",
    "b _objc_msgSend",
);
#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    ".section __TEXT,__text,regular,pure_instructions",
    ".private_extern _voxl_send_message",
    ".globl _voxl_send_message",
    ".p2align 4",
    "_voxl_send_message:",
    "mov rsi, qword ptr [rdi + 8]",
    "mov rdi, qword ptr [rdi]",
    "jmp _objc_msgSend",
);

extern "C-unwind" {
    fn voxl_send_message(message: *mut c_void);
}

#[repr(C)]
struct Message {
    object: *mut AnyObject,
    selector: Sel,
}

/// Sends a message without arguments or result, and catches an exception.
unsafe fn guarded(object: *mut AnyObject, selector: &CStr) -> Result<(), String> {
    let mut message = Message {
        object,
        selector: Sel::register(selector),
    };
    // The helper wants a function that is safe to call, as it's the one that calls it. This
    // one is, with the message it gets here.
    let send = std::mem::transmute::<
        unsafe extern "C-unwind" fn(*mut c_void),
        extern "C-unwind" fn(*mut c_void),
    >(voxl_send_message);
    let mut thrown: *mut c_void = ptr::null_mut();
    let failed = objc2_exception_helper::try_catch(send, (&raw mut message).cast(), &mut thrown);
    if failed == 0 {
        return Ok(());
    }
    // The helper retained it.
    let thrown: Option<Retained<AnyObject>> = Retained::from_raw(thrown.cast());
    Err(match thrown {
        None => "an exception".into(),
        Some(e) => match e.downcast_ref::<NSException>() {
            Some(e) => match e.reason() {
                Some(why) => format!("{}: {why}", e.name()),
                None => e.name().to_string(),
            },
            None => e.class().name().to_string_lossy().into_owned(),
        },
    })
}

enum Arg<'a> {
    Object(&'a AnyObject),
    Block(&'a RcBlock<dyn Fn()>),
    U32(u32),
    F64(f64),
    Size(CGSize),
    Point(CGPoint),
}

impl Arg<'_> {
    fn fits(&self, kind: Kind) -> bool {
        kind == match self {
            Arg::Object(_) | Arg::Block(_) => Kind::Object,
            Arg::U32(_) => Kind::U32,
            Arg::F64(_) => Kind::F64,
            Arg::Size(_) => Kind::Size,
            Arg::Point(_) => Kind::Point,
        }
    }
}

/// Calls a method after checking it, and returns the bytes of its result (at most 8). An
/// invocation passes each argument the way the method's own signature says.
///
/// `object` must be of the method's class. Must run in an autorelease pool.
unsafe fn send(object: *mut AnyObject, method: &Method, args: &[Arg]) -> Result<u64, String> {
    let signature = method.signature()?;
    if args.len() != method.args.len() || !args.iter().zip(method.args).all(|(a, &k)| a.fits(k)) {
        return Err(format!("wrong arguments for {}", method.name()));
    }
    let call = NSInvocation::invocationWithMethodSignature(&signature);
    call.setSelector(Sel::register(method.selector));
    // Copies the pointer without retaining it, like every argument below.
    call.setTarget(Some(&*object));
    for (i, arg) in args.iter().enumerate() {
        let set = |value: *const c_void| {
            call.setArgument_atIndex(NonNull::new_unchecked(value.cast_mut()), i as isize + 2)
        };
        match arg {
            Arg::Object(o) => set((&raw const *o).cast()),
            Arg::Block(b) => {
                let block = RcBlock::as_ptr(b);
                set((&raw const block).cast())
            }
            Arg::U32(v) => set((&raw const *v).cast()),
            Arg::F64(v) => set((&raw const *v).cast()),
            Arg::Size(v) => set((&raw const *v).cast()),
            Arg::Point(v) => set((&raw const *v).cast()),
        }
    }
    let target: *const NSInvocation = &*call;
    guarded(target.cast_mut().cast(), c"invoke")
        .map_err(|e| format!("{} failed: {e}", method.name()))?;
    let mut result = 0u64;
    if method.ret != Kind::Void {
        // No result in `Kind` is larger than 8 bytes except the structs, which no method in
        // the list returns.
        if signature.methodReturnLength() > size_of::<u64>() {
            return Err(format!("{} returned too much", method.name()));
        }
        call.getReturnValue(NonNull::from(&mut result).cast());
    }
    Ok(result)
}

/// Allocates an object and initialises it with `init`; `None` if that returned nil.
unsafe fn make(init: &Method, args: &[Arg]) -> Result<Option<Retained<AnyObject>>, String> {
    init.signature()?;
    let class = AnyClass::get(init.class).ok_or("no such class")?;
    let object: Allocated<AnyObject> = msg_send![class, alloc];
    let raw = Allocated::as_ptr(&object).cast_mut();
    if raw.is_null() {
        return Err("out of memory".into());
    }
    // `init` takes over the reference `alloc` gave, also when it returns nil or another
    // object, and returns one of its own. If it threw, the object is left to leak.
    std::mem::forget(object);
    let made = send(raw, init, args)?;
    Ok(Retained::from_raw(made as usize as *mut AnyObject))
}

fn object(o: &Retained<AnyObject>) -> *mut AnyObject {
    Retained::as_ptr(o).cast_mut()
}

/// Whether this macOS can make virtual displays, or what's missing. Makes nothing.
fn check() -> Result<(), String> {
    autoreleasepool(|_| {
        for row in REQUIRED {
            first(row)?;
        }
        Ok(())
    })
}

/// The descriptor of a new display. macOS calls the handler if it takes the display away.
unsafe fn descriptor(
    a: &Attempt,
    serial: u32,
    queue: &DispatchQueue,
    ended: &Arc<AtomicBool>,
) -> Result<Retained<AnyObject>, String> {
    let made = make(&DESCRIPTOR, &[])?.ok_or("macOS made no display descriptor")?;
    let d = object(&made);
    send(
        d,
        &SET_NAME,
        &[Arg::Object(&NSString::from_str("Voxl Display"))],
    )?;
    let (w, h) = plan::millimetres(a.spec.points);
    let size = CGSize {
        width: w,
        height: h,
    };
    send(d, &SET_SIZE, &[Arg::Size(size)])?;
    send(d, &SET_MAX_WIDE, &[Arg::U32(a.limit.0)])?;
    send(d, &SET_MAX_HIGH, &[Arg::U32(a.limit.1)])?;
    send(d, &SET_VENDOR, &[Arg::U32(plan::VENDOR)])?;
    send(d, &SET_PRODUCT, &[Arg::U32(plan::PRODUCT)])?;
    send(d, first(SET_SERIALS)?, &[Arg::U32(serial)])?;
    // A queue is an Objective-C object; the descriptor retains it. One of our own, as voxl's
    // main thread may be busy.
    let queue = &*ptr::from_ref(queue).cast::<AnyObject>();
    send(d, first(SET_QUEUES)?, &[Arg::Object(queue)])?;
    // sRGB. Newer versions make no display without colours; without the methods the default
    // has to do.
    for (method, x, y) in [
        (&SET_RED, 0.64, 0.33),
        (&SET_GREEN, 0.30, 0.60),
        (&SET_BLUE, 0.15, 0.06),
        (&SET_WHITE, 0.3127, 0.3290),
    ] {
        if let Err(e) = send(d, method, &[Arg::Point(CGPoint { x, y })]) {
            log::debug!("virtual display: {e}");
        }
    }
    // The handler is said to get two objects. The block looks at none, which is right for
    // any number of them, and touches only its own flag, as it may run while voxl exits.
    // The descriptor copies it, which retains it.
    let flag = ended.clone();
    let handler: RcBlock<dyn Fn()> = RcBlock::new(move || flag.store(true, Ordering::Release));
    if let Err(e) = send(d, &SET_ENDED, &[Arg::Block(&handler)]) {
        log::debug!("virtual display: {e}");
    }
    Ok(made)
}

/// The settings that give a display its modes.
unsafe fn settings(a: &Attempt) -> Result<Retained<AnyObject>, String> {
    let mut modes = Vec::new();
    for (w, h) in a.modes() {
        let args = [Arg::U32(w), Arg::U32(h), Arg::F64(a.spec.hz as f64)];
        modes.push(make(&MODE, &args)?.ok_or("macOS made no display mode")?);
    }
    let made = make(&SETTINGS, &[])?.ok_or("macOS made no display settings")?;
    let modes = NSArray::from_retained_slice(&modes);
    send(object(&made), &SET_MODES, &[Arg::Object(&modes)])?;
    send(object(&made), &SET_HIDPI, &[Arg::U32(a.spec.hidpi as u32)])?;
    Ok(made)
}

/// How long a new or changed display may take to be there with the right size, and then to
/// be sharp. An Intel Mac was measured to need 1.8 s.
const APPEAR: Duration = Duration::from_secs(5);
const SHARPEN: Duration = Duration::from_secs(3);
/// How long its mode may be unreadable before that is taken to be for good: a process that
/// looked at the displays earlier often can't read the mode of one it made.
const UNREADABLE: Duration = Duration::from_millis(500);
/// How long macOS may take to remove one.
const VANISH: Duration = Duration::from_secs(3);
/// When to stop trying further ways to make a display.
const CREATE: Duration = Duration::from_secs(10);

fn active() -> Vec<u32> {
    let mut ids = [0u32; 32];
    let mut n = 0;
    let e = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
    if e != 0 {
        n = 0;
    }
    ids[..(n as usize).min(ids.len())].to_vec()
}

/// Refuses while the Mac's displays mirror each other: adding one then made macOS 26 put a
/// mirroring display into another mode, 800x600, and leave it there once ours was gone.
fn undisturbed() -> Result<(), String> {
    let mut ids = [0u32; 32];
    let mut n = 0;
    let e = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
    if e != 0 {
        return Err(format!("macOS won't list this Mac's displays ({e})"));
    }
    let ids = &ids[..(n as usize).min(ids.len())];
    if ids
        .iter()
        .any(|&id| unsafe { CGDisplayIsInMirrorSet(id) } != 0)
    {
        return Err(
            "this Mac mirrors its displays, and adding one could change their resolution; \
             stop mirroring in System Settings > Displays first"
                .into(),
        );
    }
    Ok(())
}

fn look(id: u32) -> Snapshot {
    // First, as this is what refreshes the process's idea of the displays.
    let ids = active();
    unsafe {
        let bounds = CGDisplayBounds(id);
        let mode = CGDisplayCopyDisplayMode(id);
        let pixels = (!mode.is_null()).then(|| {
            let size = (
                CGDisplayModeGetPixelWidth(mode) as u32,
                CGDisplayModeGetPixelHeight(mode) as u32,
            );
            CGDisplayModeRelease(mode);
            size
        });
        Snapshot {
            active: ids.contains(&id),
            mirrored: CGDisplayIsInMirrorSet(id) != 0,
            main: CGDisplayIsMain(id) != 0,
            alone: ids == [id],
            points: (bounds.size.width as u32, bounds.size.height as u32),
            pixels,
        }
    }
}

/// A short pause that also lets the thread's run loop turn: in a process that ever ran an
/// AppKit event loop, new displays were seen to appear only then.
fn pause() {
    unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, false) };
    std::thread::sleep(Duration::from_millis(20));
}

/// Waits until the display is as asked.
fn wait_for(id: u32, want: Spec, ended: &AtomicBool) -> Result<(), String> {
    let start = Instant::now();
    let mut sized: Option<Instant> = None;
    let mut main: Option<Instant> = None;
    loop {
        let now = look(id);
        let seen = plan::judge(&now, want);
        // It must never keep the menu bar. macOS may pass it around while displays change.
        if seen != Seen::Main {
            main = None;
        } else if main.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(500) {
            return Err("macOS made it the main display".into());
        }
        match seen {
            Seen::Ready => return Ok(()),
            Seen::Unconfirmed | Seen::Scale => {
                let since = sized.get_or_insert_with(Instant::now).elapsed();
                if seen == Seen::Unconfirmed && since > UNREADABLE {
                    log::debug!("virtual display: macOS won't tell its mode");
                    return Ok(());
                }
                if since > SHARPEN {
                    return Err("macOS shows it at another scale".into());
                }
            }
            _ => sized = None,
        }
        if ended.load(Ordering::Acquire) {
            return Err("macOS removed it".into());
        }
        if start.elapsed() > APPEAR {
            return Err(match seen {
                Seen::Mirrored => "macOS mirrors another display on it; choose to extend the \
                                   desktop in System Settings > Displays"
                    .into(),
                Seen::Main => "macOS made it the main display".into(),
                Seen::Size => format!("macOS gave it {}x{} points", now.points.0, now.points.1),
                Seen::Missing => "it never appeared; macOS may be asking about it in Control \
                                  Center > Screen Mirroring"
                    .into(),
                _ => "macOS shows it at another scale".into(),
            });
        }
        pause();
    }
}

/// The macOS object. Dropping it removes the display.
struct Display {
    object: Option<Retained<AnyObject>>,
    id: u32,
    limit: (u32, u32),
    /// How it was asked for (`Attempt::both`): resizing has to ask in the same way.
    both: bool,
    ended: Arc<AtomicBool>,
    _queue: DispatchRetained<DispatchQueue>,
}

enum Failure {
    /// macOS made no object; another identity may do.
    Refused(String),
    Other(String),
}

impl Display {
    fn open(a: &Attempt, serial: u32) -> Result<Self, Failure> {
        let other = Failure::Other;
        let ended = Arc::new(AtomicBool::new(false));
        let queue = DispatchQueue::new("voxl.virtual-display", None);
        let display = autoreleasepool(|_| unsafe {
            let descriptor = descriptor(a, serial, &queue, &ended).map_err(other)?;
            let made = make(&DISPLAY, &[Arg::Object(&descriptor)]).map_err(other)?;
            let made = made.ok_or_else(|| Failure::Refused("macOS refused it".into()))?;
            // From here on dropping it cleans up.
            let mut display = Display {
                object: Some(made),
                id: 0,
                limit: a.limit,
                both: a.both,
                ended,
                _queue: queue,
            };
            display.apply(a).map_err(other)?;
            display.id = send(display.raw(), &DISPLAY_ID, &[]).map_err(other)? as u32;
            if display.id == 0 {
                return Err(other("macOS gave it no number".into()));
            }
            Ok(display)
        })?;
        wait_for(display.id, a.spec, &display.ended).map_err(other)?;
        Ok(display)
    }

    fn raw(&self) -> *mut AnyObject {
        // Only `drop` takes it.
        object(self.object.as_ref().unwrap())
    }

    /// Gives the display its modes; it changes soon after.
    fn apply(&self, a: &Attempt) -> Result<(), String> {
        autoreleasepool(|_| unsafe {
            let settings = settings(a)?;
            let applied = send(self.raw(), &APPLY, &[Arg::Object(&settings)])?;
            // Only the first byte is the BOOL.
            if applied as u8 == 0 {
                let (w, h) = a.spec.pixels();
                return Err(format!("macOS refused {w}x{h} pixels"));
            }
            Ok(())
        })
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        let Some(display) = self.object.take() else {
            return;
        };
        let gone = autoreleasepool(|_| unsafe {
            // Ours is the only reference, so this ends it.
            guarded(Retained::into_raw(display), c"release")
        });
        if let Err(e) = gone {
            log::warn!("removing the virtual display: {e}");
        }
        if self.id == 0 {
            return;
        }
        // macOS removes it a moment later, and until then its identity is taken.
        let start = Instant::now();
        while active().contains(&self.id) {
            if start.elapsed() > VANISH {
                log::warn!("macOS still shows the virtual display; it goes when voxl exits");
                return;
            }
            pause();
        }
    }
}

/// A display that macOS treats like a real one, for as long as this exists. It blocks its
/// caller: for seconds when macOS is slow, so don't use it on an async thread.
pub struct VirtualDisplay {
    display: Display,
    spec: Spec,
    /// macOS gave no HiDPI when it was asked for.
    plain: bool,
}

// SAFETY: the object has no thread of its own (its events come on a queue), and it's only
// used through a `VirtualDisplay`, one call at a time.
unsafe impl Send for VirtualDisplay {}

impl VirtualDisplay {
    /// Whether this Mac can have one; the error says what is missing. Changes nothing.
    pub fn available() -> Result<(), String> {
        static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
        CHECKED.get_or_init(check).clone()
    }

    /// Adds a display and waits until macOS shows it. The size is brought within the limits
    /// and made even. If macOS has no HiDPI at that size the display is a plain one with the
    /// same points; `spec` tells.
    pub fn create(spec: Spec) -> Result<Self, String> {
        Self::available()?;
        undisturbed()?;
        let start = Instant::now();
        let wanted = spec.fit();
        // An identity is tried once: macOS holds on to one that failed.
        let mut used = [0u32; 2];
        let mut error = String::new();
        for attempt in plan::attempts(wanted) {
            let hidpi = attempt.spec.hidpi;
            let used = &mut used[hidpi as usize];
            let mut refused = 0;
            while *used < plan::SLOTS && refused < 3 && start.elapsed() < CREATE {
                let serial = plan::serial(hidpi, *used);
                *used += 1;
                match Display::open(&attempt, serial) {
                    Ok(display) => {
                        let spec = attempt.spec;
                        log::info!(
                            "virtual display {} added: {}x{} points{}",
                            display.id,
                            spec.points.0,
                            spec.points.1,
                            if hidpi { ", HiDPI" } else { "" }
                        );
                        return Ok(VirtualDisplay {
                            display,
                            spec,
                            plain: wanted.hidpi && !hidpi,
                        });
                    }
                    Err(Failure::Refused(e)) => {
                        error = e;
                        refused += 1;
                    }
                    Err(Failure::Other(e)) => {
                        log::debug!("virtual display {attempt:?}: {e}");
                        error = e;
                        break;
                    }
                }
            }
        }
        Err(format!("no virtual display: {error}"))
    }

    /// Changes the size and waits for it. Normally the display stays the same one. If macOS
    /// won't change it a new one replaces it, so read `id` again afterwards. After an error
    /// the old display is still there.
    pub fn resize(&mut self, spec: Spec) -> Result<(), String> {
        let mut want = spec.fit();
        // Don't replace the display on every resize to ask again for what macOS doesn't have.
        want.hidpi &= !self.plain;
        if self.alive() && want == self.spec {
            return Ok(());
        }
        undisturbed()?;
        let (limit, both) = (self.display.limit, self.display.both);
        let pixels = want.pixels();
        let ask = |spec| Attempt { spec, limit, both };
        if self.alive() && pixels.0 <= limit.0 && pixels.1 <= limit.1 {
            let changed = self
                .display
                .apply(&ask(want))
                .and_then(|()| wait_for(self.display.id, want, &self.display.ended));
            match changed {
                Ok(()) => {
                    self.spec = want;
                    return Ok(());
                }
                Err(e) => log::info!("virtual display not resized ({e}); making a new one"),
            }
        }
        // The new one first, so that windows have somewhere to go and a failure loses nothing.
        match Self::create(spec) {
            Ok(new) => {
                *self = new;
                Ok(())
            }
            Err(e) => {
                if self.alive() {
                    let back = self
                        .display
                        .apply(&ask(self.spec))
                        .and_then(|()| wait_for(self.display.id, self.spec, &self.display.ended));
                    if let Err(e) = back {
                        log::warn!("virtual display: could not restore its size: {e}");
                    }
                }
                Err(e)
            }
        }
    }

    /// Its CGDirectDisplayID.
    pub fn id(&self) -> u32 {
        self.display.id
    }

    /// What macOS gave, which may differ from what was asked for.
    pub fn spec(&self) -> Spec {
        self.spec
    }

    /// False once macOS has taken the display away by itself.
    pub fn alive(&self) -> bool {
        !self.display.ended.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod plan_tests {
    use super::plan::*;

    fn spec(w: u32, h: u32, hidpi: bool) -> Spec {
        Spec {
            points: (w, h),
            hidpi,
            hz: 60,
        }
    }

    #[test]
    fn sizes_are_brought_within_the_limits_and_even() {
        assert_eq!(spec(1, 1, true).fit().points, MIN);
        assert_eq!(spec(9999, u32::MAX, false).fit().points, MAX);
        assert_eq!(spec(1513, 945, true).fit().points, (1512, 944));
        assert_eq!(spec(900, 1100, false).fit(), spec(900, 1100, false));
        let hz = |hz| {
            Spec {
                hz,
                ..spec(800, 600, false)
            }
            .fit()
            .hz
        };
        assert_eq!([hz(0), hz(1), hz(120), hz(9999)], [60, 30, 120, 240]);
    }

    #[test]
    fn every_size_fits_in_the_reserved_pixels() {
        let largest = spec(u32::MAX, u32::MAX, true).fit().pixels();
        assert_eq!(largest, RESERVE);
        assert_eq!(spec(1440, 900, true).pixels(), (2880, 1800));
        assert_eq!(spec(1440, 900, false).pixels(), (1440, 900));
    }

    #[test]
    fn the_monitor_is_never_too_small_for_its_pixels() {
        for (w, h) in [
            (640, 480),
            (640, 2400),
            (3840, 480),
            (1440, 900),
            (3840, 2400),
        ] {
            let (mw, mh) = millimetres((w, h));
            assert!(mw * mh > 39_999.0, "{w}x{h}: {mw}x{mh}");
            assert!((mw / mh - w as f64 / h as f64).abs() < 1e-9);
        }
        assert_eq!(millimetres((1100, 1100)).0.round(), 254.0);
    }

    #[test]
    fn sharp_modes_are_asked_for_in_points() {
        let list = attempts(spec(1440, 900, true));
        assert_eq!(list[0].modes(), [(1440, 900)]);
        assert_eq!(list[0].limit, RESERVE);
        assert_eq!(list[1].modes(), [(1440, 900), (2880, 1800)]);
        assert_eq!(list[1].limit, (2880, 1800));
        assert!(list[2..].iter().all(|a| !a.spec.hidpi));
    }

    #[test]
    fn every_attempt_keeps_the_shape_and_fits_its_own_limit() {
        for hidpi in [false, true] {
            let want = Spec {
                hz: 120,
                ..spec(3840, 2400, hidpi)
            };
            let list = attempts(want);
            assert_eq!(list[0].spec, want);
            for a in list {
                assert_eq!(a.spec.points, want.points);
                for (w, h) in a.modes().into_iter().chain([a.spec.pixels()]) {
                    assert!(w <= a.limit.0 && h <= a.limit.1, "{a:?}");
                }
            }
        }
    }

    #[test]
    fn identities_are_few_and_distinct() {
        let mut all: Vec<u32> = (0..SLOTS)
            .flat_map(|s| [serial(false, s), serial(true, s)])
            .collect();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), SLOTS as usize * 2);
        assert!(!all.contains(&0));
        // "VXL", five bits a letter.
        let letters = "VXL".bytes().fold(0, |v, c| v << 5 | (c - b'@') as u32);
        assert_eq!(VENDOR, letters);
    }

    #[test]
    fn a_display_is_judged_by_what_macos_says() {
        let want = spec(1440, 900, true);
        let good = Snapshot {
            active: true,
            points: (1440, 900),
            pixels: Some((2880, 1800)),
            ..Snapshot::default()
        };
        assert_eq!(judge(&good, want), Seen::Ready);
        assert_eq!(judge(&Snapshot::default(), want), Seen::Missing);
        let with = |f: fn(&mut Snapshot)| {
            let mut s = good;
            f(&mut s);
            judge(&s, want)
        };
        assert_eq!(with(|s| s.mirrored = true), Seen::Mirrored);
        assert_eq!(with(|s| s.points = (2880, 1800)), Seen::Size);
        assert_eq!(with(|s| s.pixels = Some((1440, 900))), Seen::Scale);
        assert_eq!(with(|s| s.pixels = None), Seen::Unconfirmed);
        assert_eq!(with(|s| s.main = true), Seen::Main);
        // The only display is always the main one.
        assert_eq!(with(|s| (s.main, s.alone) = (true, true)), Seen::Ready);
    }

    #[test]
    fn type_names_are_matched_exactly() {
        assert!(Kind::U32.is("I") && !Kind::U32.is("Q") && !Kind::U32.is("d"));
        assert!(Kind::Bool.is("B") && Kind::Bool.is("c") && !Kind::Bool.is("I"));
        assert!(Kind::Object.is("@") && Kind::Object.is("@?") && Kind::Object.is("r@"));
        assert!(Kind::Size.is("{CGSize=dd}") && !Kind::Size.is("{CGPoint=dd}"));
        assert!(Kind::Void.is("v") && Kind::Void.is("Vv") && !Kind::Void.is("@"));
    }
}

/// Tests that need a Mac. The one that adds a display is `--ignored`: it needs a logged-in
/// desktop and moves things on it for some seconds. macOS removes the display with the test's
/// process whatever happens.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_whether_it_is_available_changes_nothing() {
        let before = active();
        let answer = VirtualDisplay::available();
        eprintln!("virtual displays: {answer:?}");
        assert_eq!(answer, VirtualDisplay::available());
        assert_eq!(active(), before);
    }

    #[test]
    fn missing_classes_methods_and_types_are_errors() {
        const fn method(class: &'static CStr, selector: &'static CStr) -> Method {
            Method {
                class,
                selector,
                args: &[],
                ret: Kind::Object,
            }
        }
        autoreleasepool(|_| {
            assert!(method(c"VoxlNoSuchClass", c"init").signature().is_err());
            assert!(method(c"NSObject", c"voxlNoSuchMethod")
                .signature()
                .is_err());
            assert!(method(c"NSObject", c"hash").signature().is_err());
            assert!(method(c"NSObject", c"init").signature().is_ok());
        });
    }

    #[test]
    fn exceptions_are_caught() {
        const RAISE: Method = Method {
            class: c"NSException",
            selector: c"raise",
            args: &[],
            ret: Kind::Void,
        };
        autoreleasepool(|_| unsafe {
            let name = NSString::from_str("VoxlTest");
            let reason = NSString::from_str("on purpose");
            let e = NSException::exceptionWithName_reason_userInfo(&name, Some(&reason), None);
            let e: *const NSException = &*e;
            let error = send(e.cast_mut().cast(), &RAISE, &[]).unwrap_err();
            assert!(error.contains("VoxlTest: on purpose"), "{error}");
        });
    }

    #[test]
    #[ignore = "adds a display to this Mac for some seconds"]
    fn a_display_is_added_resized_and_removed() {
        VirtualDisplay::available().unwrap();
        let before = active();
        let main = unsafe { CGMainDisplayID() };
        let ask = |w, h, hidpi| Spec {
            points: (w, h),
            hidpi,
            hz: 60,
        };
        // Twice, as macOS could hold on to the identity of the first.
        for _ in 0..2 {
            let mut display = VirtualDisplay::create(ask(1280, 800, true)).unwrap();
            let id = display.id();
            eprintln!("display {id}: {:?}, {:?}", display.spec(), look(id));
            assert!(display.alive() && active().contains(&id));
            for want in [ask(1512, 944, true), ask(900, 1100, false)] {
                display.resize(want).unwrap();
                let now = look(display.id());
                eprintln!("display {}: {:?}, {now:?}", display.id(), display.spec());
                assert_eq!(now.points, want.points);
            }
            if !before.is_empty() {
                assert_eq!(unsafe { CGMainDisplayID() }, main);
            }
            drop(display);
            assert_eq!(active(), before);
        }
    }
}
