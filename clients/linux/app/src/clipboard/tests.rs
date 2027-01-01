use super::*;
use gtk::gdk;
use gtk::gdk_pixbuf::{Colorspace, Pixbuf};

#[test]
fn paste_taps_only_the_requested_chord_and_restores_held_keys() {
    for os in [Some("macos"), Some("linux"), Some("windows"), None] {
        for shift in [false, true] {
            for initial in [
                vec![],
                vec![CONTROL_R],
                vec![CONTROL_L, SHIFT_R],
                vec![ALT_GR, SUPER_R, SHIFT_L],
                vec![CONTROL_L, CONTROL_R, SUPER_L, ALT_R],
            ] {
                let mut held = initial.clone();
                let mut taps = Vec::new();
                paste_keys(&initial, os, shift, |command| {
                    let Command::Key { keysym, down } = command else {
                        panic!()
                    };
                    if keysym == u32::from(if shift { 'V' } else { 'v' }) {
                        taps.push(down);
                        let mac = os == Some("macos");
                        assert_eq!(held.contains(&CONTROL_L) || held.contains(&CONTROL_R), !mac);
                        assert_eq!(held.contains(&SUPER_L) || held.contains(&SUPER_R), mac);
                        assert_eq!(held.contains(&SHIFT_L) || held.contains(&SHIFT_R), shift);
                        assert!(
                            !held
                                .iter()
                                .any(|key| matches!(*key, ALT_L | ALT_R | ALT_GR))
                        );
                    } else if down {
                        assert!(!held.contains(&keysym));
                        held.push(keysym);
                    } else {
                        assert!(held.contains(&keysym));
                        held.retain(|key| *key != keysym);
                    }
                });
                assert_eq!(taps, [true, false]);
                held.sort_unstable();
                let mut expected = initial;
                expected.sort_unstable();
                assert_eq!(held, expected);
            }
        }
    }
}

#[test]
fn fast_second_read_waits_for_first_and_focus_loss_cancels_both() {
    let context = glib::MainContext::new();
    context
        .with_thread_default(|| {
            let pastes = Pastes::default();
            let sent = Rc::new(RefCell::new(Vec::new()));
            for cancel in [true, false] {
                let (tx, rx) = async_channel::bounded(1);
                let first = sent.clone();
                pastes.push(async move { rx.recv().await.ok() }, move |_| {
                    first.borrow_mut().push(1)
                });
                let second = sent.clone();
                pastes.push(async { None }, move |_| second.borrow_mut().push(2));
                while context.iteration(false) {}
                assert!(sent.borrow().is_empty());
                if cancel {
                    pastes.cancel();
                }
                let _ = tx.try_send(Item::Text("one".into()));
                while context.iteration(false) {}
                if cancel {
                    assert!(sent.borrow().is_empty());
                } else {
                    assert_eq!(*sent.borrow(), [1, 2]);
                }
            }
        })
        .unwrap();
}

#[test]
#[ignore = "only under ./test-desktop.sh"]
fn private_desktop_clipboard() {
    let root = std::env::var("VOXL_TEST_ROOT").expect("requires ./test-desktop.sh");
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR").as_deref(),
        Ok(format!("{root}/run").as_str())
    );
    assert_eq!(std::env::var("WAYLAND_DISPLAY").as_deref(), Ok("voxl-test"));
    gtk::init().unwrap();
    let context = glib::MainContext::default();
    let window = gtk::Window::new();
    let widget = gtk::Entry::new();
    window.set_child(Some(&widget));
    window.present();
    context.block_on(async {
        glib::future_with_timeout(Duration::from_secs(5), async {
            while !window.is_active() {
                glib::timeout_future(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let clip = widget.clipboard();
        let selection = Selection::new(clip.clone());
        let mut gate = RemoteClipboardGate::default();
        let pixel = Pixbuf::new(Colorspace::Rgb, false, 8, 1, 1).unwrap();
        pixel.fill(0x2468acff);
        let png = pixel.save_to_bufferv("png", &[]).unwrap();
        let text = Item::Text("a\n🦀".into());
        let image = Item::Png(png.clone().into());
        let provider =
            |mime, data| gdk::ContentProvider::for_bytes(mime, &glib::Bytes::from_owned(data));
        clip.set_content(Some(&gdk::ContentProvider::new_union(&[
            provider("image/png", png.clone()),
            provider("text/plain;charset=utf-8", "a\n🦀".as_bytes().to_vec()),
        ])))
        .unwrap();
        assert!(selection.read().await.as_ref() == Some(&text));
        gate.note_sent(&text, selection.count());
        assert!(!gate.should_apply(&text, true, false, selection.count(), Instant::now()));
        assert!(clip.formats().contain_mime_type("image/png"));

        for item in [&image, &text] {
            let count = selection.count();
            assert!(gate.should_apply(item, true, false, count, Instant::now()));
            selection.write(item, &mut gate);
            assert!(selection.count() > count);
            assert!(selection.read().await.as_ref() == Some(item));
            assert!(!gate.should_apply(item, true, false, selection.count(), Instant::now()));
        }

        // A copy's formatting replaces its plain text, and every app takes what it knows.
        let rich = |text: &str, png: &[u8]| voxl_client_core::protocol::RichText {
            text: text.into(),
            html: "<b>a</b>".into(),
            png: bytes::Bytes::copy_from_slice(png),
        };
        selection.write_rich(rich("a\n🦀", &png), &mut gate);
        for mime in ["text/html", "image/png"] {
            assert!(clip.formats().contain_mime_type(mime));
        }
        assert!(selection.read().await.as_ref() == Some(&text));
        assert!(!gate.should_apply(&text, true, false, selection.count(), Instant::now()));
        selection.write_rich(rich("", b"not a picture"), &mut gate);
        assert!(!clip.formats().contain_mime_type("image/png"));
        assert!(selection.read().await.is_none());

        clip.set_content(Some(&provider(
            "image/jpeg",
            pixel.save_to_bufferv("jpeg", &[]).unwrap(),
        )))
        .unwrap();
        assert!(matches!(selection.read().await, Some(item @ Item::Png(_)) if item.is_valid()));
        clip.set_content(Some(&gdk::ContentProvider::new_union(&[
            provider("text/uri-list", b"file:///tmp/example".to_vec()),
            provider("image/png", png),
        ])))
        .unwrap();
        assert!(selection.read().await.is_none());
        clip.set_content(Some(&provider("application/octet-stream", vec![1])))
            .unwrap();
        assert!(selection.read().await.is_none());
        clip.set_content(Some(&provider(
            "text/plain",
            vec![b'x'; Item::MAX_BYTES + 1],
        )))
        .unwrap();
        assert!(selection.read().await.is_none());
    });
    window.close();
}
