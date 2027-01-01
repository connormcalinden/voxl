//! Dolphin may first request the URLs on drop. Every request, including a portal
//! request, waits for the same batch and only ever sees the finished paths.

use super::{Conflict, Destination, RemoteFile, Session, saved_name};
use gtk::{gdk, gio, glib, prelude::*};
use std::cell::{OnceCell, RefCell};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

type Batch = Option<Result<gdk::FileList, String>>;

mod imp {
    use super::*;
    use gdk::subclass::prelude::*;

    #[derive(Default)]
    pub struct Promise {
        pub batch: OnceCell<watch::Receiver<Batch>>,
        pub start: RefCell<Option<Box<dyn FnOnce()>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Promise {
        const NAME: &'static str = "VoxlPromisedFiles";
        type Type = super::Promise;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for Promise {}

    impl ContentProviderImpl for Promise {
        fn formats(&self) -> gdk::ContentFormats {
            // Offer the MIME types directly: the ordinary synchronous get_value
            // route can't wait for a remote machine. GDK knows which portal is up.
            let formats = gdk::ContentFormats::for_type(gdk::FileList::static_type())
                .union_serialize_mime_types();
            let mut types = vec!["text/uri-list"];
            for mime in [
                "application/vnd.portal.filetransfer",
                "application/vnd.portal.files",
            ] {
                if formats.contain_mime_type(mime) {
                    types.push(mime);
                }
            }
            gdk::ContentFormats::new(&types)
        }

        fn write_mime_type_future(
            &self,
            mime: &str,
            stream: &gio::OutputStream,
            priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>>>> {
            if let Some(start) = self.start.take() {
                start();
            }
            let mut batch = self.batch.get().expect("drag provider").clone();
            let (mime, stream) = (mime.to_owned(), stream.clone());
            Box::pin(async move {
                let files = {
                    let ready = batch.wait_for(Option::is_some).await.map_err(|_| {
                        glib::Error::new(gio::IOErrorEnum::Cancelled, "Download cancelled.")
                    })?;
                    ready
                        .as_ref()
                        .expect("ready batch")
                        .as_ref()
                        .map_err(|why| glib::Error::new(gio::IOErrorEnum::Failed, why))?
                        .to_value()
                };
                gdk::content_serialize_future(&stream, &mime, &files, priority).await
            })
        }
    }
}

glib::wrapper! {
    pub struct Promise(ObjectSubclass<imp::Promise>) @extends gdk::ContentProvider;
}

fn provider(start: impl FnOnce(watch::Sender<Batch>) + 'static) -> gdk::ContentProvider {
    use glib::subclass::prelude::*;
    let promise: Promise = glib::Object::new();
    let (send, receive) = watch::channel(None);
    promise.imp().batch.set(receive).expect("new drag provider");
    promise
        .imp()
        .start
        .replace(Some(Box::new(move || start(send))));
    promise.upcast()
}

pub(super) fn promise(
    session: Rc<Session>,
    folder: String,
    files: Vec<RemoteFile>,
) -> gdk::ContentProvider {
    // Wait for the destination's first data request. Preparing the drag alone
    // must not download anything (including a rejected drop back on voxl).
    let current = session.transfers.still_connected();
    let session = Rc::downgrade(&session);
    provider(move |send| {
        glib::spawn_future_local(async move {
            let result = match (session.upgrade(), current) {
                (Some(session), Some(current)) if current() => {
                    fetch(session, folder, files, &send, current).await
                }
                _ => Err("The machine is no longer connected.".into()),
            };
            let _ = send.send(Some(result));
        });
    })
}

async fn fetch(
    session: Rc<Session>,
    folder: String,
    files: Vec<RemoteFile>,
    send: &watch::Sender<Batch>,
    current: impl Fn() -> bool,
) -> Result<gdk::FileList, String> {
    let dir = gio::spawn_blocking(|| create_folder(&base()))
        .await
        .map_err(|_| "Couldn’t prepare the download.")?
        .map_err(|e| e.to_string())?;
    let mut finished = Vec::new();
    for file in files {
        if send.is_closed() || !current() || !session.file_access().is_some_and(|a| a.download) {
            remove(dir);
            return Err("Download cancelled.".into());
        }
        let to = Destination::new(&dir, saved_name(&file), Conflict::KeepBoth);
        match session.transfers.stage(file, folder.clone(), to).await {
            Ok(path) => finished.push(gio::File::for_path(path)),
            Err(why) => {
                remove(dir);
                return Err(why);
            }
        }
    }
    if send.is_closed() || finished.is_empty() {
        remove(dir);
        return Err("The machine is no longer connected.".into());
    }
    // The drop finishes before the other app has necessarily copied the files.
    glib::timeout_add_local_once(Duration::from_secs(3600), move || remove(dir));
    Ok(gdk::FileList::from_array(&finished))
}

fn base() -> PathBuf {
    glib::user_cache_dir().join("voxl-client/drags")
}

fn create_folder(base: &Path) -> std::io::Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(base)?;
    let folder = base.join(Uuid::new_v4().to_string());
    fs::DirBuilder::new().mode(0o700).create(&folder)?;
    Ok(folder)
}

fn remove(dir: PathBuf) {
    gio::spawn_blocking(move || {
        let _ = fs::remove_dir_all(dir);
    });
}

/// Catches drags where voxl quit before the timer ran.
pub(super) fn clean_old_folders() {
    gio::spawn_blocking(|| clean(&base(), Duration::from_secs(86400)));
}

fn clean(base: &Path, age: Duration) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        if Uuid::try_parse(&entry.file_name().to_string_lossy()).is_err() {
            continue;
        }
        let Ok(info) = entry.metadata() else { continue };
        if info.is_dir()
            && info
                .modified()
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|elapsed| elapsed >= age)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_expired_drag_directories_are_collected() -> std::io::Result<()> {
        let base = std::env::temp_dir().join(format!("voxl-test-{}", Uuid::new_v4()));
        let folder = create_folder(&base)?;
        assert_eq!(fs::metadata(&folder)?.permissions().mode() & 0o077, 0);
        fs::write(folder.join("example"), [])?;
        let other = base.join("unrelated");
        fs::create_dir(&other)?;
        let link = base.join(Uuid::new_v4().to_string());
        symlink(&other, &link)?;
        clean(&base, Duration::from_secs(86400));
        assert!(folder.exists());
        clean(&base, Duration::ZERO);
        assert!(!folder.exists());
        assert!(other.is_dir() && link.is_symlink());
        fs::remove_dir_all(base)
    }

    #[test]
    #[ignore = "run only under test-desktop.sh"]
    fn delayed_drag_data() {
        assert!(std::env::var_os("VOXL_TEST_ROOT").is_some());
        gtk::test_synced(|| {
            glib::MainContext::default().block_on(async {
                let (begin, requested) = async_channel::unbounded();
                let promise = provider(move |send| begin.try_send(send).expect("first request"));
                let _ = promise.formats();
                assert!(requested.is_empty());
                let read = |output: &gio::MemoryOutputStream| {
                    glib::spawn_future_local(promise.write_mime_type_future(
                        "text/uri-list",
                        output,
                        glib::Priority::DEFAULT,
                    ))
                };
                let first = gio::MemoryOutputStream::new_resizable();
                let second = gio::MemoryOutputStream::new_resizable();
                let (a, b) = (read(&first), read(&second));
                glib::timeout_future(Duration::from_millis(10)).await;
                assert_eq!(first.data_size() + second.data_size(), 0);
                let send = requested.try_recv().expect("data requested");
                assert!(requested.is_closed());
                send.send(Some(Ok(gdk::FileList::from_array(&[
                    gio::File::for_path("/tmp/a b"),
                    gio::File::for_path("/tmp/c.zip"),
                ]))))
                .expect("one batch");
                drop(send);
                a.await.expect("task").expect("first request");
                b.await.expect("task").expect("second request");
                let late = gio::MemoryOutputStream::new_resizable();
                read(&late).await.expect("task").expect("late request");
                for stream in [first, second, late] {
                    stream.close(gio::Cancellable::NONE).expect("close");
                    assert_eq!(
                        &*stream.steal_as_bytes(),
                        b"file:///tmp/a%20b\r\nfile:///tmp/c.zip\r\n"
                    );
                }
                let failed = provider(|send| {
                    send.send(Some(Err("interrupted".into())))
                        .expect("interrupted batch");
                });
                let output = gio::MemoryOutputStream::new_resizable();
                assert!(
                    failed
                        .write_mime_type_future("text/uri-list", &output, glib::Priority::DEFAULT)
                        .await
                        .is_err()
                );
                assert_eq!(output.data_size(), 0);
            })
        });
    }
}
