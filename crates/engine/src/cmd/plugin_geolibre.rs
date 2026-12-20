//! A plugin command's `gp.run` of a GeoLibre tool in the web app (#3890), whose runner answers on
//! a later turn: the call checks the tool's parameters and stages its input files as the Tools pane
//! does ([`external_start`]), then answers `{"pending": true}` and leaves the run to the app, as a
//! download the command leaves to the app does (#1202). Whatever the command did is undone
//! quietly. The app takes the run ([`Session::next_geolibre_run`]), starts the runner with it as
//! the Tools pane does, showing it with Cancel in the status bar, and hands back the runner's
//! answer ([`Session::geolibre_run_landed`]), which is applied as `gp.finish` applies the pane's:
//! its layers added, with an undo step and a history entry. The command then runs again from the
//! start, and that run's `gp.run`, with the same tool and parameters, answers what applying it
//! answered, or the runner's error.
//!
//! Several in one call run one after another: the call's first run is left to the app, and a
//! later one answers `{"pending": true}` without starting, to be left when the command runs again.
//! The same call made again, in the same run or while its run is under way, is that run, not
//! another. Cancel answers the command's run again with the cancelled error.
//!
//! Loading the runner stays the user's choice (it is code from a CDN): until the GeoLibre tools
//! are loaded in the Tools pane, the call is refused and nothing is left to run. Only a plugin's
//! command the app runs ([`Session::run_leaving_downloads`]) in the web app leaves its run: on the
//! desktop `gp.run` runs the tool while the call waits, as before.

use serde_json::{Value, json};

use crate::cmd::gp::{ExternalOutput, ExternalRun, MAX_ASYNC_RUNS, external_complete, external_start, geolibre_tools};
use crate::{CmdResult, Session};

/// The key a run's request names its tool by (`{"geolibre": "geolibre:slope", "params": …}`),
/// which no download's request has with no address.
const RUN: &str = "geolibre";

/// The prefix of the GeoLibre tools' ids.
const PREFIX: &str = "geolibre:";

/// A GeoLibre run a plugin command left to the app, for it to start on the browser's runner.
#[derive(Clone)]
pub struct LeftRun {
    /// Its request's number.
    pub request: u64,
    /// The run to start, as the Tools pane starts one.
    pub run: ExternalRun,
    /// The tool's name.
    pub name: String,
    /// The plugin command waiting for it.
    pub command: String,
}

/// Whether a request asks for a GeoLibre run, rather than for a download (which has an address).
pub(crate) fn is_run(q: &Value) -> bool {
    q.get("url").is_none() && q.get(RUN).is_some_and(Value::is_string)
}

/// The tool a run's request asks for.
pub(super) fn tool_of(q: &Value) -> Value {
    q.get(RUN).cloned().unwrap_or(Value::Null)
}

/// Whether this session leaves the GeoLibre runs of plugin commands to the app: the web app's,
/// whose runner answers on a later turn (and a test's that says so).
fn leaves_runs(s: &Session) -> bool {
    #[cfg(test)]
    if s.geolibre_runs_left {
        return true;
    }
    let _ = s;
    cfg!(target_arch = "wasm32")
}

/// Whether `gp.run` of `tool` leaves its run to the app: a GeoLibre tool's, in a plugin's call
/// the app runs, where the runner answers on a later turn.
fn leaves(s: &Session, tool: &str) -> bool {
    leaves_runs(s) && s.leave_downloads && s.call_requests.is_some() && tool.starts_with(PREFIX)
}

/// `gp.run` of `tool` with `params` when its run is left to the app: what the run gave, in the
/// command's run again; else `{"pending": true}`. `None` when it runs here.
pub(crate) fn left(s: &mut Session, tool: &str, params: &Value) -> Option<CmdResult> {
    leaves(s, tool).then(|| s.left_geolibre_run(tool, params))
}

/// Command `id` with `p` refused at once when it is a `gp.run` whose run would be left to the app
/// before the user has loaded the GeoLibre tools: no tool is listed then, so it is said so, rather
/// than as a tool no one published. Nothing is left to run, and the runner isn't loaded for it.
pub(crate) fn unloaded(s: &Session, id: &str, p: &Value) -> Option<String> {
    let tool = p.get("tool").and_then(Value::as_str).filter(|_| id == "gp.run")?;
    (leaves(s, tool) && geolibre_tools().is_empty())
        .then(|| format!("{tool}: load the GeoLibre tools in the Tools pane first (about 25 MB), then run the command again"))
}

/// Forgets started run `id`, which no command waits for: it holds its staged input files.
fn drop_started(s: &mut Session, id: u64) {
    #[cfg(feature = "geolibre")]
    s.started.retain(|(n, ..)| *n != id);
    #[cfg(not(feature = "geolibre"))]
    let _ = (s, id);
}

/// How many runs are started and not yet complete, the Tools pane's included.
fn started(s: &Session) -> usize {
    #[cfg(feature = "geolibre")]
    {
        s.started.len()
    }
    #[cfg(not(feature = "geolibre"))]
    {
        let _ = s;
        0
    }
}

impl Session {
    fn left_geolibre_run(&mut self, tool: &str, params: &Value) -> CmdResult {
        let asked = json!({RUN: tool, "params": params});
        if let Some((answer, _)) = self.rerun_answer(&asked) {
            return answer;
        }
        let name = geolibre_tools().iter().find(|t| t.id == tool).map_or_else(|| tool.to_string(), |t| t.name.to_string());
        // Asked for already in this call, or by a run before it for the same caller: that run, not
        // another (as a summary's read is, `left_summary`).
        let caller = self.continuation().ok();
        let owns = |n: u64| {
            caller.as_ref().is_some_and(|c| {
                self.url_waits.owner(n).is_some_and(|owner| self.same_url_caller(owner, c) && self.check_continuation(owner).is_ok())
            })
        };
        let now = self.call_requests.as_deref().unwrap_or_default();
        let known = now
            .iter()
            .find(|(_, q)| super::fetch::same_request(q, &asked))
            .map(|(n, _)| *n)
            .or_else(|| self.url_waits.in_flight(&asked, owns));
        let number = match known {
            Some(n) => n,
            // One run at a time for a call: this one is left when the command runs again.
            None if now.iter().any(|(_, q)| is_run(q)) => return Ok(json!({"pending": true})),
            None => {
                if started(self) >= MAX_ASYNC_RUNS {
                    return Err(format!(
                        "{name}: {MAX_ASYNC_RUNS} GeoLibre runs are waiting already; run the command again once they have finished"
                    ));
                }
                let run = external_start(self, tool, params)?;
                self.next_request += 1;
                let n = self.next_request;
                self.call_geolibre_runs.push((n, run, name));
                n
            }
        };
        if let Some(asked_now) = self.call_requests.as_mut()
            && !asked_now.iter().any(|(n, _)| *n == number)
        {
            asked_now.push((number, asked));
        }
        Ok(json!({"pending": true}))
    }

    /// Queues `runs`, which plugin command `command`'s call left, for the app: those its kept run
    /// waits for. The others (the call failed, or wasn't kept) are forgotten.
    pub(super) fn leave_geolibre_runs(&mut self, runs: Vec<(u64, ExternalRun, String)>, command: &str) {
        for (request, run, name) in runs {
            if self.url_waits.waits_for(request) {
                self.url_waits.runs.push(LeftRun { request, run, name, command: command.to_string() });
            } else {
                drop_started(self, run.id);
            }
        }
    }

    /// Drops the GeoLibre run queued as request `n`, which the app hasn't taken: whether there was one.
    pub(super) fn drop_queued_geolibre_run(&mut self, n: u64) -> bool {
        let Some(i) = self.url_waits.runs.iter().position(|r| r.request == n) else { return false };
        let left = self.url_waits.runs.remove(i);
        drop_started(self, left.run.id);
        true
    }

    /// The next GeoLibre run plugin commands left to the app, for it to start on the browser's
    /// runner as the Tools pane starts one, and hand its answer to
    /// [`Session::geolibre_run_landed`] (or [`Session::geolibre_run_cancelled`]).
    pub fn next_geolibre_run(&mut self) -> Option<LeftRun> {
        while !self.url_waits.runs.is_empty() {
            let left = self.url_waits.runs.remove(0);
            if self.url_waits.waits_for(left.request) {
                return Some(left);
            }
            drop_started(self, left.run.id);
        }
        None
    }

    /// The runner's answer to `left` ([`Session::next_geolibre_run`]): applied as `gp.finish`
    /// applies a Tools pane run (its layers added, with an undo step and a history entry), and what
    /// that answered kept for its command, which then runs again. A run its command no longer
    /// waits for is said and not applied.
    pub fn geolibre_run_landed(&mut self, left: &LeftRun, out: ExternalOutput) {
        if !self.url_waits.waits_for(left.request) {
            drop_started(self, left.run.id);
            self.url_waits.refused(left.request);
            self.notify(format!("{}: it finished after its plugin command stopped waiting, so its result wasn't added", left.name), true);
            return;
        }
        let answer = external_complete(self, left.run.id, out).and_then(|()| self.finish_gp(left.run.id));
        let added = super::fetch::Added::of(self.map(), &answer);
        self.url_waits.land(left.request, answer, added);
    }

    /// Cancels `left` ([`Session::next_geolibre_run`]): its command runs again with the cancelled
    /// error as the answer, and nothing is applied (a runner that started it still finishes it,
    /// and its answer is not taken).
    pub fn geolibre_run_cancelled(&mut self, left: &LeftRun) {
        left.run.cancel();
        drop_started(self, left.run.id);
        if self.url_waits.waits_for(left.request) {
            let error = rustgis_data::error::ErrorCode::OperationCancelled.message(format!("{} was cancelled", left.name));
            self.url_waits.land(left.request, Err(error), super::fetch::Added::default());
        }
    }
}
