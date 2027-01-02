use super::*;
use crate::video::{Colour, Matrix, Plane};
use std::rc::Rc;
use std::time::{Duration, Instant};

fn stream(id: u64) -> VideoStream {
    VideoStream {
        id,
        width: 8,
        height: 8,
        stripes: vec![(0, 4).into(), (4, 4).into()],
    }
}

fn stripe(y: u8, u: u8, v: u8, matrix: Matrix, full_range: bool, nv12: bool) -> Picture {
    // Padded rows with poison bytes outside the visible rectangle.
    let plane = |samples: &[u8], width: usize, height| {
        let stride = width * samples.len() + 8;
        let mut data = vec![255; height * stride];
        for row in data.chunks_exact_mut(stride) {
            row[..width * samples.len()].copy_from_slice(&samples.repeat(width));
        }
        Plane {
            data: data.into(),
            stride,
        }
    };
    let y = plane(&[y], 8, 4);
    let pixels = if nv12 {
        Pixels::Nv12([y, plane(&[u, v], 4, 2)])
    } else {
        Pixels::Planar {
            planes: [y, plane(&[u], 8, 4), plane(&[v], 8, 4)],
            chroma_444: true,
        }
    };
    Picture {
        width: 8,
        height: 4,
        colour: Colour { matrix, full_range },
        pixels,
    }
}

#[test]
fn only_one_wakeup_and_latest_of_each_stripe() {
    let (wake, rx) = async_channel::bounded(1);
    let inbox = Inbox {
        stats: Arc::default(),
        pending: Mutex::default(),
        wake,
    };
    inbox.began(stream(2));
    let gray = |y| stripe(y, 128, 128, Matrix::Bt601, true, true);
    inbox.frame(1, vec![(0, gray(1))]);
    assert!(rx.is_empty());
    inbox.frame(2, vec![(0, gray(2))]);
    assert!(inbox.pending.lock().canvas.picture().is_none());
    for value in 0..=255 {
        inbox.frame(2, vec![(1, gray(value))]);
    }
    let pictures = inbox.pending.lock().canvas.picture().unwrap();
    let luma = |p: &Picture| match &p.pixels {
        Pixels::Nv12(planes) => planes[0].data[0],
        _ => unreachable!(),
    };
    assert_eq!([luma(&pictures[0]), luma(&pictures[1])], [2, 255]);
    assert_eq!(rx.len(), 1);
}

fn patch() -> Arc<Layer> {
    // A single clipped 8x8 block with RGB (15,125,240).
    let mut layer = Layer::new(8, 8).unwrap();
    layer
        .apply(&[
            7, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 1, 0, 1, 1, 137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0,
            13, 73, 72, 68, 82, 0, 0, 0, 8, 0, 0, 0, 8, 8, 2, 0, 0, 0, 75, 109, 41, 220, 0, 0, 0,
            17, 73, 68, 65, 84, 120, 156, 99, 224, 175, 253, 128, 21, 49, 12, 45, 9, 0, 230, 164,
            95, 1, 106, 228, 105, 204, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ])
        .unwrap();
    Arc::new(layer)
}

#[test]
fn stream_change_and_pause_reject_late_patches() {
    let (wake, rx) = async_channel::bounded(1);
    let inbox = Inbox {
        stats: Arc::default(),
        pending: Mutex::default(),
        wake,
    };
    inbox.began(stream(1));
    inbox.exact(1, Some(patch()));
    assert!(rx.try_recv().is_ok());
    inbox.began(stream(2));
    assert!(rx.try_recv().is_ok());
    inbox.exact(1, Some(patch()));
    assert!(inbox.pending.lock().layer.is_none());
    inbox.exact(2, Some(patch()));
    inbox.ended(1);
    assert!(inbox.pending.lock().layer.is_some());
    inbox.ended(2);
    inbox.exact(2, Some(patch()));
    assert!(inbox.pending.lock().layer.is_none());
}

fn pump(until: impl Fn() -> bool) {
    let context = glib::MainContext::default();
    let start = Instant::now();
    while !until() {
        assert!(start.elapsed() < Duration::from_secs(5), "no redraw");
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn check_rows(texture: &gdk::Texture, top: [u8; 3], bottom: [u8; 3]) {
    let mut download = gdk::TextureDownloader::new(texture);
    download.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (data, stride) = download.download_bytes();
    for y in 0..texture.height() as usize {
        let expected = if y < texture.height() as usize / 2 {
            top
        } else {
            bottom
        };
        for pixel in data[y * stride..y * stride + texture.width() as usize * 4]
            .as_chunks::<4>()
            .0
        {
            assert!(
                pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2) && pixel[3] == 255,
                "row {y}: {pixel:?} expected {expected:?}"
            );
        }
    }
}

/// Run the test binary under ./test-desktop.sh, never on the login desktop.
#[test]
#[ignore = "private Wayland desktop"]
fn synthetic_desktop() {
    assert!(std::env::var_os("VOXL_TEST_ROOT").is_some());
    gtk::init().unwrap();
    let _ = env_logger::try_init();
    let view = StreamView::new(Arc::default());
    let w = gtk::Window::builder()
        .default_width(640)
        .default_height(480)
        .decorated(false)
        .child(view.widget())
        .build();
    view.set_desktop(8, 8);
    view.set_shown(true);
    view.set_sharpening(true);
    let presented = Rc::new(RefCell::new(Vec::new()));
    let events = presented.clone();
    view.connect_presented(move |id| events.borrow_mut().push(id));
    let frames = view.frames();
    frames.began(stream(1));
    frames.frame(
        1,
        vec![(0, stripe(81, 90, 240, Matrix::Bt601, false, true))],
    );
    w.present();
    pump(|| w.is_mapped() && view.widget().width() > 0);
    assert!(presented.borrow().is_empty());
    assert_eq!(view.desktop_point(320., 240.), Some((4, 4)));
    assert_eq!(view.desktop_point(1., 500.), Some((0, 7)));
    assert!(view.widget().cursor().is_none());
    let mut cursor = CursorImage {
        width: 8,
        height: 4,
        hot_x: 2,
        hot_y: 1,
        rgba: vec![255; 8 * 4 * 4].into(),
    };
    view.set_cursor(&cursor);
    assert!(view.widget().cursor().is_none());
    assert!(!view.widget().contains(1., 240.));
    assert!(view.widget().contains(320., 240.));
    view.set_interactive(true);
    let pointer = view.widget().cursor().unwrap();
    assert_eq!(pointer.texture().unwrap().width(), 128);
    assert_eq!((pointer.hotspot_x(), pointer.hotspot_y()), (32, 16));
    cursor.rgba = bytes::Bytes::new();
    view.set_cursor(&cursor);
    assert_eq!(
        view.widget().cursor().unwrap().name().as_deref(),
        Some("none")
    );
    view.set_interactive(false);
    assert!(view.widget().cursor().is_none());
    frames.frame(
        1,
        vec![(1, stripe(18, 255, 116, Matrix::Bt709, true, false))],
    );
    assert!(presented.borrow().is_empty());
    pump(|| presented.borrow().len() == 1);
    let image = || {
        view.widget
            .imp()
            .image
            .borrow()
            .as_ref()
            .unwrap()
            .texture
            .clone()
    };
    let first = image();
    check_rows(&first, [255, 0, 0], [0, 0, 254]);
    let tile = view.paintable().unwrap();
    let snapshot = gtk::Snapshot::new();
    tile.snapshot(&snapshot, 100., 100.);
    assert_eq!(image(), first);
    // An overlay alone updates the tile and reuses the sharpened video.
    frames.exact(1, Some(patch()));
    let snapshot = gtk::Snapshot::new();
    tile.snapshot(&snapshot, 48., 48.);
    let node = snapshot.to_node().unwrap();
    let painted = w.renderer().unwrap().render_texture(&node, None);
    check_rows(&painted, [15, 125, 240], [15, 125, 240]);
    assert_eq!(image(), first);
    frames.exact(1, None);
    frames.frame(
        1,
        vec![(0, stripe(173, 42, 26, Matrix::Bt709, false, true))],
    );
    pump(|| image() != first);
    check_rows(&image(), [0, 255, 0], [0, 0, 254]);
    assert_eq!(&*presented.borrow(), &[1]);

    let failures = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let count = failures.clone();
    frames.on_dmabuf_failure(Arc::new(move |id| {
        if id == 2 {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }));
    frames.began(stream(2));
    let mut bad = stripe(0, 0, 0, Matrix::Bt601, true, true);
    bad.pixels = Pixels::Dmabuf {
        fourcc: 0,
        modifier: 0,
        planes: Arc::new(vec![]),
        keep: Arc::new(()),
    };
    frames.frame(
        2,
        vec![
            (0, bad),
            (1, stripe(76, 85, 255, Matrix::Bt601, true, false)),
        ],
    );
    pump(|| failures.load(std::sync::atomic::Ordering::Relaxed) >= 2);
    assert_eq!(&*presented.borrow(), &[1]);
    check_rows(&image(), [0, 255, 0], [0, 0, 254]);
    frames.frame(
        2,
        vec![(0, stripe(235, 128, 128, Matrix::Bt709, false, true))],
    );
    pump(|| presented.borrow().len() == 2);
    assert_eq!(&*presented.borrow(), &[1, 2]);
    check_rows(&image(), [255, 255, 255], [255, 0, 0]);
    // No filtering at 1:1, including at a fractional window scale. The two stripes
    // deliberately meet away from the midpoint. This also exercises planar 4:2:0.
    let scale = view.widget.scale();
    let width = (view.widget.width() as f64 * scale).round() as u32;
    let height = (view.widget.height() as f64 * scale).round() as u32;
    let split = height / 2 - 2;
    view.set_desktop(width, height);
    frames.began(VideoStream {
        id: 3,
        width,
        height,
        stripes: vec![(0, split).into(), (split, height - split).into()],
    });
    let checker = |y0: u32, rows: u32| {
        let data = (y0..y0 + rows)
            .flat_map(|y| (0..width).map(move |x| if (x + y) % 2 == 0 { 0 } else { 255 }))
            .collect::<Vec<_>>();
        let luma = Plane {
            data: data.into(),
            stride: width as usize,
        };
        let stride = width.div_ceil(2) as usize;
        let chroma = Plane {
            data: vec![128; stride * rows.div_ceil(2) as usize].into(),
            stride,
        };
        Picture {
            width,
            height: rows,
            colour: Colour {
                matrix: Matrix::Bt601,
                full_range: true,
            },
            pixels: Pixels::Planar {
                chroma_444: false,
                planes: [luma, chroma.clone(), chroma],
            },
        }
    };
    frames.frame(
        3,
        vec![(0, checker(0, split)), (1, checker(split, height - split))],
    );
    pump(|| presented.borrow().len() == 3);
    assert_eq!(view.desktop_per_view(), scale);
    let native = image();
    assert_eq!(
        (native.width(), native.height()),
        (width as i32, height as i32)
    );
    let snap = gtk::Snapshot::new();
    snap.scale(scale as f32, scale as f32);
    let paintable = gtk::WidgetPaintable::new(Some(view.widget()));
    paintable.snapshot(
        &snap,
        view.widget().width() as f64,
        view.widget().height() as f64,
    );
    let node = snap.to_node().unwrap();
    let dst = w.renderer().unwrap().render_texture(&node, None);
    assert_eq!((dst.width(), dst.height()), (width as i32, height as i32));
    let (data, stride) = gdk::TextureDownloader::new(&dst).download_bytes();
    for y in 0..height as usize {
        for x in 0..width as usize {
            assert_eq!(
                data[y * stride + x * 4],
                if (x + y) % 2 == 0 { 0 } else { 255 }
            );
        }
    }
    if std::env::var_os("SHOT").is_some() {
        let start = Instant::now();
        pump(|| start.elapsed() >= Duration::from_secs(3));
    }
    // In the overview the main widget may be completely unmapped. Its tile has its
    // own frame clock and still needs to show the first complete picture.
    w.set_visible(false);
    view.set_shown(false);
    let picture = gtk::Picture::for_paintable(&tile);
    view.set_preview_target(&picture);
    let overview = gtk::Window::builder()
        .default_width(240)
        .default_height(240)
        .child(&picture)
        .build();
    overview.present();
    view.set_desktop(8, 8);
    frames.began(stream(4));
    frames.frame(
        4,
        vec![
            (0, stripe(81, 90, 240, Matrix::Bt601, false, true)),
            (1, stripe(18, 255, 116, Matrix::Bt709, true, false)),
        ],
    );
    pump(|| presented.borrow().len() == 4);
    assert_eq!(&*presented.borrow(), &[1, 2, 3, 4]);
    check_rows(&image(), [255, 0, 0], [0, 0, 254]);
    overview.close();
    w.close();
}
