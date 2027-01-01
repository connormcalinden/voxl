//! The files of one drop. A file that can't be sent doesn't hold up the others.

use super::Phase;
use std::path::PathBuf;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use voxl_client_core::files::{
    FileClient, RemotePath, Saved, TransferMeter, TransferProblem, UploadPlan,
};
use voxl_client_core::names::LocalName;

pub(super) async fn send(
    client: FileClient,
    paths: Vec<PathBuf>,
    os: Option<String>,
    place: String,
    mut batch: JoinSet<Option<String>>,
    running: oneshot::Sender<TransferMeter>,
) -> Phase {
    let plan = match UploadPlan::new(&paths, os.as_deref()).await {
        Ok(plan) => plan,
        Err(e) => return Phase::Failed(e.to_string()),
    };
    let meter = TransferMeter::new(Some(plan.total()));
    let _ = running.send(meter.clone());
    let offered =
        !batch.is_empty() && !plan.has_folders && plan.items.len() <= FileClient::DROP_LIMIT;
    let id = if offered {
        batch.join_next().await.and_then(Result::ok).flatten()
    } else {
        None
    };
    drop(batch);
    let result = run(&client, &plan, id.as_deref(), &meter).await;
    let took = if let Some(id) = id
        && !result.saved.is_empty()
    {
        client.finish_drop(&id, &result.saved).await
    } else {
        false
    };
    summary(&plan, result, &place, took, offered)
}

#[derive(Default)]
struct Outcome {
    saved: Vec<Saved>,
    problem: Option<TransferProblem>,
}

async fn run(
    client: &FileClient,
    plan: &UploadPlan,
    batch: Option<&str>,
    meter: &TransferMeter,
) -> Outcome {
    // Small files spend more time on their connections than on their contents.
    const SMALL: u64 = 1 << 20;
    let mut order: Vec<_> = plan.items.iter().enumerate().collect();
    order.sort_by_key(|(_, item)| item.size >= SMALL);
    let mut next = order.into_iter().peekable();
    let mut sending = JoinSet::new();
    let mut saved = Vec::new();
    let mut problem: Option<TransferProblem> = None;
    loop {
        while let Some(&(index, item)) = next.peek() {
            let limit = if item.size < SMALL { 4 } else { 1 };
            if sending.len() >= limit || problem.as_ref().is_some_and(TransferProblem::ends_batch) {
                break;
            }
            next.next();
            let (client, item, batch, meter) = (
                client.clone(),
                item.clone(),
                batch.map(str::to_owned),
                meter.clone(),
            );
            sending.spawn(async move {
                client
                    .upload(&item, batch.as_deref(), &meter)
                    .await
                    .map(|file| (index, file))
            });
        }
        let Some(result) = sending.join_next().await else {
            break;
        };
        match result.unwrap_or(Err(TransferProblem::LostConnection)) {
            Ok(file) => saved.push(file),
            Err(e) => {
                // The reason that ended it all says more than one file's.
                if problem.is_none()
                    || e.ends_batch() && !problem.as_ref().is_some_and(TransferProblem::ends_batch)
                {
                    problem = Some(e);
                }
            }
        }
    }
    // Hand files to the app in the order they were dropped.
    saved.sort_unstable_by_key(|(index, _)| *index);
    Outcome {
        saved: saved.into_iter().map(|(_, file)| file).collect(),
        problem,
    }
}

fn summary(plan: &UploadPlan, result: Outcome, place: &str, took: bool, offered: bool) -> Phase {
    fn files(n: usize) -> String {
        if n == 1 {
            "1 file".into()
        } else {
            format!("{n} files")
        }
    }
    let n = result.saved.len();
    let total = plan.items.len();
    if let Some(problem) = result.problem {
        if n == 0 && total == 1 {
            return Phase::Failed(format!(
                "“{}” wasn’t sent. {problem}",
                LocalName::clean(&plan.items[0].name)
            ));
        }
        let some = if n == 0 {
            String::new()
        } else {
            format!(" The others are in “{place}”.")
        };
        return Phase::Failed(format!(
            "{} of {total} not sent. {problem}{some}",
            files(total - n)
        ));
    }
    let mut extra = match plan.skipped {
        0 => String::new(),
        1 => " A link was left out.".into(),
        n => format!(" {n} links were left out."),
    };
    if plan.empty_folders > 0 {
        extra.push_str(" Empty folders were left out.");
    }
    let what = match result.saved.as_slice() {
        [] => return Phase::Failed(format!("There was nothing to send.{extra}")),
        [file] => format!("“{}”", RemotePath::title(&file.path)),
        _ => files(n),
    };
    if took {
        return Phase::Done(
            format!("Dropped {what} into the app. Also saved in “{place}”.{extra}"),
            None,
        );
    }
    let declined = if offered {
        format!(
            " The app there didn’t take {}.",
            if n == 1 { "it" } else { "them" }
        )
    } else {
        String::new()
    };
    Phase::Done(format!("Saved {what} in “{place}”.{declined}{extra}"), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voxl_client_core::files::UploadItem;

    #[test]
    fn losing_a_file_after_planning_does_not_stop_its_neighbors() {
        use super::super::tests::{runtime, server};
        let rt = runtime();
        let (machine, requests) = server(&rt);
        let client = FileClient::new(machine, String::new());
        let folder = std::env::temp_dir().join(format!("voxl-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&folder).expect("temporary folder");
        let gone = folder.join("gone");
        let good = folder.join("good");
        std::fs::write(&gone, b"file").expect("first");
        std::fs::write(&good, b"file").expect("second");
        let plan = rt
            .block_on(UploadPlan::new(&[gone.clone(), good], None))
            .expect("plan");
        std::fs::remove_file(&gone).expect("remove");
        let result = rt.block_on(run(&client, &plan, None, &TransferMeter::default()));
        std::fs::remove_dir_all(folder).expect("cleanup");
        assert_eq!(result.saved.len(), 1);
        assert_eq!(result.problem, Some(TransferProblem::Vanished));
        assert_eq!(
            requests.try_recv().expect("sent"),
            "/files/upload?name=good"
        );
    }

    #[test]
    fn empty_and_partial_drops_explain_what_was_left_out() {
        let mut plan = UploadPlan {
            skipped: 1,
            empty_folders: 2,
            ..Default::default()
        };
        let Phase::Failed(message) = summary(&plan, Outcome::default(), "Inbox", false, false)
        else {
            panic!()
        };
        assert_eq!(
            message,
            "There was nothing to send. A link was left out. Empty folders were left out."
        );
        plan.items = vec![
            UploadItem {
                path: "a".into(),
                name: "a".into(),
                folder: String::new(),
                size: 5
            };
            3
        ];
        let result = Outcome {
            saved: vec![Saved {
                path: "Inbox/a".into(),
                receipt: None,
            }],
            problem: Some(TransferProblem::MachineIsFull),
        };
        let Phase::Failed(message) = summary(&plan, result, "Inbox", false, true) else {
            panic!()
        };
        assert_eq!(
            message,
            "2 files of 3 not sent. The machine’s disk is full. The others are in “Inbox”."
        );
    }
}
