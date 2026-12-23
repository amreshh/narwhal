//! Copies, moves, deletions and restores, which run on the server as jobs. One that
//! isn't over with the first answer is asked for until it ends, and shown
//! above the status bar meanwhile. It goes on without this page: after a
//! reload, the tab picks its jobs up again.

use crate::{
    api::{self, ApiResult},
    state::*,
    ui::use_st,
    upload::sleep,
    util,
};
use leptos::{prelude::*, task::spawn_local};
use narwhal_shared::{shown, vname, vparent, Job, OpReport};
use serde::{Deserialize, Serialize};
use std::future::Future;

/// Time between two questions about a job.
const ASK_MS: i32 = 1000;
/// Questions in a row that may go unanswered (the network can be gone for a
/// while) before giving up on a job.
const UNANSWERED_MAX: u32 = 300;

const JOBS_KEY: &str = "narwhal.jobs";

/// A job that is running.
#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    pub what: What,
    pub job: Job,
    pub cancelling: bool,
}

/// What a job does, in words.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct What {
    id: String,
    /// "Copying 3 items to “Photos”"
    doing: String,
    /// "Copied 3 items to “Photos”"
    done: String,
    then: Then,
}

/// What to add to the message at the end.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Then {
    Nothing,
    /// Offer to put back what is in the Trash now.
    Undo,
    /// Say what was restored, and where to, if it was one item.
    Restored,
}

/// Start a job with the request `start`, and see it through.
pub fn run(
    st: AppState,
    doing: String,
    done: String,
    then: Then,
    start: impl Future<Output = ApiResult<Job>> + 'static,
) {
    spawn_local(async move {
        match start.await {
            Ok(job) => follow(st, What { id: job.id.clone(), doing, done, then }, Some(job)).await,
            Err(e) => st.error(e),
        }
        st.refresh_all();
    });
}

/// Pick up the jobs this tab started before it was reloaded.
pub fn resume(st: AppState) {
    for what in kept() {
        spawn_local(async move {
            follow(st, what, None).await;
            st.refresh_all();
        });
    }
}

/// Show a job until it ends, then say what came of it. `job` is the state it
/// was in last, if known.
async fn follow(st: AppState, what: What, mut job: Option<Job>) {
    let mut unanswered = 0;
    loop {
        if let Some(job) = &job {
            if let Some(report) = &job.report {
                forget(st, &what);
                return conclude(st, &what, job, report);
            }
            show(st, &what, job);
            sleep(ASK_MS).await;
        }
        match api::job(&what.id).await {
            Ok(Some(j)) => {
                job = Some(j);
                unanswered = 0;
            }
            Err(_) if unanswered < UNANSWERED_MAX => {
                unanswered += 1;
                sleep(ASK_MS).await;
            }
            // The server doesn't know it (any more), or can't be reached.
            Ok(None) | Err(_) => {
                forget(st, &what);
                return st.error(format!("{}: could not find out how it ended. Did the server restart?", what.doing));
            }
        }
    }
}

fn conclude(st: AppState, what: &What, job: &Job, report: &OpReport) {
    let text = match (report.cancelled, job.items) {
        (false, _) => match (what.then, report.ids.as_slice()) {
            (Then::Restored, [one]) => {
                format!("Restored “{}” to {}", shown(vname(one)), place_name(&vparent(one)))
            }
            _ => what.done.clone(),
        },
        (true, 0 | 1) => format!("{}: cancelled", what.doing),
        (true, n) => format!("{}: cancelled after {} of {n}", what.doing, report.done),
    };
    st.report(report, Some(text));
    if what.then == Then::Undo && report.errors.is_empty() && !report.ids.is_empty() {
        st.undo.set(Some(report.ids.clone()));
    }
}

fn show(st: AppState, what: &What, job: &Job) {
    let known = st.jobs.with_untracked(|v| v.iter().any(|r| r.what.id == what.id));
    st.jobs.update(|v| match v.iter_mut().find(|r| r.what.id == what.id) {
        Some(r) => r.job = job.clone(),
        None => v.push(Running { what: what.clone(), job: job.clone(), cancelling: false }),
    });
    if !known {
        keep(st);
    }
}

fn forget(st: AppState, what: &What) {
    if st.jobs.with_untracked(|v| v.iter().any(|r| r.what.id == what.id)) {
        st.jobs.update(|v| v.retain(|r| r.what.id != what.id));
    }
    keep(st);
}

fn session() -> Option<web_sys::Storage> {
    window().session_storage().ok().flatten()
}

fn kept() -> Vec<What> {
    session()
        .and_then(|s| s.get_item(JOBS_KEY).ok().flatten())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn keep(st: AppState) {
    let running: Vec<What> = st.jobs.with_untracked(|v| v.iter().map(|r| r.what.clone()).collect());
    if let (Some(s), Ok(raw)) = (session(), serde_json::to_string(&running)) {
        let _ = s.set_item(JOBS_KEY, &raw);
    }
}

fn cancel(st: AppState, id: String) {
    let set = move |id: &str, on: bool| {
        st.jobs.update(|v| {
            if let Some(r) = v.iter_mut().find(|r| r.what.id == id) {
                r.cancelling = on;
            }
        })
    };
    set(&id, true);
    spawn_local(async move {
        // How it ended is for `follow` to find out.
        if let Err(e) = api::cancel_job(&id).await {
            set(&id, false);
            st.error(e);
        }
    });
}

/// How far a job is: "1.2 GiB · 340 done".
fn progress(job: &Job) -> String {
    let mut parts = Vec::new();
    if job.bytes > 0 {
        parts.push(util::format_size(job.bytes));
    }
    if job.entries == 0 && job.bytes == 0 && job.items > 1 {
        // Moves, which have nothing else to count.
        parts.push(format!("{} of {} done", job.items_done, job.items));
    }
    if job.entries > 0 {
        parts.push(format!("{} done", util::plural(job.entries as usize, "file", "files")));
    }
    parts.join(" · ")
}

/// The running jobs, one per row.
#[component]
pub fn JobRows() -> impl IntoView {
    let st = use_st();
    let ids = Memo::new(move |_| st.jobs.with(|v| v.iter().map(|r| r.what.id.clone()).collect::<Vec<_>>()));
    let row = move |id: String| {
        let running = {
            let id = id.clone();
            Memo::new(move |_| st.jobs.with(|v| v.iter().find(|r| r.what.id == id).cloned()))
        };
        let get = move |f: fn(&Running) -> String| running.with(|r| r.as_ref().map(f).unwrap_or_default());
        let cancelling = move || running.with(|r| r.as_ref().is_some_and(|r| r.cancelling));
        let items = running.with_untracked(|r| r.as_ref().map(|r| r.job.items).unwrap_or(0));
        // With one item there's no telling how much is left.
        let bar = if items > 1 {
            view! { <progress max=items.to_string() value=move || get(|r| r.job.items_done.to_string())></progress> }
                .into_any()
        } else {
            view! { <progress></progress> }.into_any()
        };
        view! {
            <div class="job" role="status">
                <span class="jlabel">{move || get(|r| r.what.doing.clone())} "…"</span>
                {bar}
                <span class="jnum">{move || get(|r| progress(&r.job))}</span>
                <button class="btn" disabled=cancelling on:click=move |_| cancel(st, id.clone())>
                    {move || if cancelling() { "Cancelling…" } else { "Cancel" }}
                </button>
            </div>
        }
    };
    view! { <For each=move || ids.get() key=|id| id.clone() children=row /> }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_shows_what_there_is() {
        let job = |entries, bytes| Job { id: "1".into(), items: 1, items_done: 0, entries, bytes, report: None };
        assert_eq!(progress(&Job { items: 9, items_done: 4, ..job(0, 0) }), "4 of 9 done");
        assert_eq!(progress(&job(0, 0)), "");
        assert_eq!(progress(&job(0, 2048)), "2.0 KiB");
        assert_eq!(progress(&job(1, 0)), "1 file done");
        assert_eq!(progress(&job(2, 2048)), "2.0 KiB · 2 files done");
    }
}
