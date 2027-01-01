//! Add or edit a machine, as in VoxlKit/MachineForm.swift.
//!
//! Keep MachineForm::new(existing: Option<Machine>) on the main thread. For edits,
//! read the password off-thread and fill the field with form.load_password(result).
//! Split pasted links with ServerAddress::parse first. Call edited() on field changes.
//! Spawn the future (if any) from form.submit(&address, &name, &password, async |a| {
//!     probe::find(a).await.map(|f| (f.url, f.certificate))
//! }) on the runtime. Pass its output to form.finish(result) on the main thread.
//! Show busy(), problem() and question(). For Question::Certificate(change) or
//! Question::Unencrypted { host }, offer confirm() and back().
//! Both finish() and confirm() can return Some((machine, password)). Pass these to
//! model.save, then call form.saved(result) and close on Some(id). Call cancel()
//! on dismissal. Both cancel() and edited() stop the probe.
