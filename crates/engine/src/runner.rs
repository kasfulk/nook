//! Background jobs: a statement that takes seconds must not take the frame with it.
//!
//! The shape is the one `ai.rs` already uses for its `curl` round-trip, generalised: the caller
//! spawns an OS thread, the thread hands results back over an `mpsc` channel, and the frame polls.
//! What is new here is that a job can be **cancelled**, which needs a second connection — you cannot
//! ask a server to cancel the statement the only connection is busy executing.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

use nook_core::{ConnectionConfig, Error, Result};
use nook_model::ResultSet;

/// What a job is doing right now.
#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Running,
    Done,
    Failed(String),
    Cancelled,
}

impl JobState {
    pub fn label(&self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed(_) => "failed",
            JobState::Cancelled => "cancelled",
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, JobState::Running)
    }
}

/// One background run. `rows` and `elapsed_ms` are live while it runs — that is what the spinner
/// paints — and final once it stops.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: u64,
    /// The statement as the user wrote it, for the status line.
    pub sql: String,
    /// The connection the job runs on, so `sql.cancel` can dial a sibling.
    pub conn: String,
    pub state: JobState,
    pub rows: usize,
    pub pages: usize,
    pub elapsed_ms: f64,
    pub started: Instant,
    /// The tab the pages land in. A job whose tab was closed still finishes; its pages are dropped.
    pub tab: Option<u64>,
    /// The statement being read right now, zero-based.
    pub statement_index: usize,
    /// How many statements the script holds.
    pub statement_count: usize,
    /// Whether the pages land in the tab's right pane (`pane: "right"`).
    pub right: bool,
}

impl Job {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "job": self.id,
            "sql": self.sql,
            "conn": self.conn,
            "state": self.state.label(),
            "error": match &self.state { JobState::Failed(e) => Some(e.clone()), _ => None },
            "rows": self.rows,
            "pages": self.pages,
            "statement_index": self.statement_index,
            "statement_count": self.statement_count,
            "elapsed_ms": (self.elapsed_ms * 100.0).round() / 100.0,
        })
    }
}

/// What the worker sends back. Pages arrive as they are read, which is what makes "rows appear
/// immediately" true without a second result type. The statement events say which run slot a page
/// belongs to, so a script streams one entry per statement exactly as `sql.run` records one.
#[derive(Debug)]
pub enum Message {
    StatementStarted {
        index: usize,
        statement: String,
    },
    Page {
        index: usize,
        page: ResultSet,
    },
    /// The statement's terminal facts — columns, affected count, timing — with no rows: those
    /// arrived as pages. Sending it even for an empty result keeps a zero-row `SELECT`'s column
    /// headers and a DDL statement's affected count.
    StatementDone {
        index: usize,
        result: ResultSet,
    },
    Done {
        elapsed_ms: f64,
        affected: u64,
    },
    Failed {
        index: usize,
        error: String,
        elapsed_ms: f64,
    },
    Cancelled {
        index: usize,
        elapsed_ms: f64,
    },
}

struct Slot {
    job: Job,
    cancel: Arc<AtomicBool>,
    /// The backend pid of the worker's own connection, once it has one. `sql.cancel` needs it, and
    /// it cannot be asked for after the fact: the connection is gone with the worker.
    pid: Arc<AtomicUsize>,
}

/// Owns every background job. Lives on `Session`.
pub struct Runner {
    next: u64,
    slots: BTreeMap<u64, Slot>,
    tx: Sender<(u64, Message)>,
    rx: Receiver<(u64, Message)>,
}

impl Default for Runner {
    fn default() -> Self {
        Runner::new()
    }
}

impl Runner {
    pub fn new() -> Runner {
        let (tx, rx) = channel();
        Runner {
            next: 1,
            slots: BTreeMap::new(),
            tx,
            rx,
        }
    }

    /// Start a job on its own connection. `cfg` must already carry its password: the keychain is
    /// read on the calling thread, never on a worker that cannot report what went wrong.
    /// `statements` is the script already split, so the worker runs the same list the caller
    /// validated, and the connection is dialled once for all of them — `sql.run`'s own rule.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        cfg: ConnectionConfig,
        sql: String,
        statements: Vec<String>,
        limit: usize,
        page_rows: usize,
        tab: Option<u64>,
        right: bool,
    ) -> u64 {
        let id = self.next;
        self.next += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let pid = Arc::new(AtomicUsize::new(0));
        let job = Job {
            id,
            sql,
            conn: cfg.id.clone(),
            state: JobState::Running,
            rows: 0,
            pages: 0,
            elapsed_ms: 0.0,
            started: Instant::now(),
            tab,
            statement_index: 0,
            statement_count: statements.len(),
            right,
        };
        self.slots.insert(
            id,
            Slot {
                job,
                cancel: Arc::clone(&cancel),
                pid: Arc::clone(&pid),
            },
        );
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let report = Report {
                tx: &tx,
                id,
                cancel: &cancel,
                pid: &pid,
            };
            let terminal = match work(&cfg, &statements, limit, page_rows, &report) {
                Ok((elapsed_ms, affected)) => Message::Done {
                    elapsed_ms,
                    affected,
                },
                Err(WorkError {
                    index,
                    elapsed_ms,
                    error: Error::Canceled,
                }) => Message::Cancelled { index, elapsed_ms },
                // A server-side cancel arrives as an error, not as our flag: Postgres says
                // "canceling statement due to user request", MySQL says the query was interrupted.
                // The flag is the only thing that knows the user asked, so `work` maps both cases
                // to `Canceled` itself — otherwise a Stop would be reported as a failure, which is
                // the opposite of what the user did.
                Err(WorkError {
                    index,
                    elapsed_ms,
                    error,
                }) => Message::Failed {
                    index,
                    error: error.to_string(),
                    elapsed_ms,
                },
            };
            let _ = tx.send((id, terminal));
        });
        id
    }

    /// Ask a job to stop. Returns the granularity the driver can actually deliver.
    pub fn cancel(&mut self, cfg: &ConnectionConfig, id: u64) -> Result<String> {
        let slot = self
            .slots
            .get(&id)
            .ok_or_else(|| Error::not_found(format!("no job {id}")))?;
        if !slot.job.state.is_running() {
            return Err(Error::config(format!(
                "job {id} is already {}",
                slot.job.state.label()
            )));
        }
        slot.cancel.store(true, Ordering::SeqCst);
        let pid = slot.pid.load(Ordering::SeqCst);
        if pid == 0 {
            // The worker has not connected yet, so the flag alone will stop it before it reads
            // anything. Nothing to tell the server.
            return Ok("before the first page".into());
        }
        // A sibling connection: the worker's own is busy executing the statement being cancelled.
        let mut driver = nook_drivers::open(cfg)?;
        driver.cancel(pid as u64)?;
        Ok(driver.cancel_granularity().to_string())
    }

    /// Take every message that has arrived. Called once per frame; the caller applies the pages.
    pub fn drain(&mut self) -> Vec<(u64, Message)> {
        let mut out = Vec::new();
        while let Ok((id, msg)) = self.rx.try_recv() {
            if let Some(slot) = self.slots.get_mut(&id) {
                match &msg {
                    Message::StatementStarted { index, .. } => {
                        slot.job.statement_index = *index;
                    }
                    Message::Page { page, .. } => {
                        slot.job.rows += page.row_count();
                        slot.job.pages += 1;
                    }
                    Message::StatementDone { .. } => {}
                    Message::Done { elapsed_ms, .. } => {
                        slot.job.state = JobState::Done;
                        slot.job.elapsed_ms = *elapsed_ms;
                    }
                    Message::Failed { error, .. } => {
                        slot.job.state = JobState::Failed(error.clone());
                    }
                    Message::Cancelled { .. } => slot.job.state = JobState::Cancelled,
                }
                if !slot.job.state.is_running() {
                    slot.job.elapsed_ms = slot.job.started.elapsed().as_secs_f64() * 1000.0;
                }
            }
            out.push((id, msg));
        }
        out
    }

    pub fn job(&self, id: u64) -> Option<&Job> {
        self.slots.get(&id).map(|s| &s.job)
    }

    pub fn jobs(&self) -> impl Iterator<Item = &Job> {
        self.slots.values().map(|s| &s.job)
    }

    /// The job a tab is waiting on, if any.
    pub fn running_for_tab(&self, tab: u64) -> Option<&Job> {
        self.slots
            .values()
            .map(|s| &s.job)
            .find(|j| j.tab == Some(tab) && j.state.is_running())
    }

    /// Forget a finished job. A running one is refused: dropping it would leave a thread writing to
    /// a tab nobody is watching.
    pub fn forget(&mut self, id: u64) -> Result<()> {
        match self.slots.get(&id) {
            None => return Err(Error::not_found(format!("no job {id}"))),
            Some(slot) if slot.job.state.is_running() => {
                return Err(Error::config(format!(
                    "job {id} is still running; cancel it first"
                )))
            }
            Some(_) => {}
        }
        self.slots.remove(&id);
        Ok(())
    }
}

/// Everything one worker needs to report back: the channel, its own id, and the two flags the
/// caller watches. Grouped so the worker's signature says what it does, not how many pieces it has.
struct Report<'a> {
    tx: &'a Sender<(u64, Message)>,
    id: u64,
    cancel: &'a Arc<AtomicBool>,
    pid: &'a Arc<AtomicUsize>,
}

/// The statement that ended a worker, and why. `elapsed_ms` is wall time, so a failure the driver
/// never timed still lands on the register with a real duration.
struct WorkError {
    index: usize,
    elapsed_ms: f64,
    error: Error,
}

/// The worker's whole job: dial once, then run each statement in order, sending pages until the
/// read ends or the flag is set. One connection for the whole script, the rule `sql.run` follows.
fn work(
    cfg: &ConnectionConfig,
    statements: &[String],
    limit: usize,
    page_rows: usize,
    report: &Report<'_>,
) -> std::result::Result<(f64, u64), WorkError> {
    let Report {
        tx,
        id,
        cancel,
        pid,
    } = report;
    let id = *id;
    let started = Instant::now();
    let mut driver = nook_drivers::open(cfg).map_err(|error| WorkError {
        index: 0,
        elapsed_ms: 0.0,
        error,
    })?;
    if let Some(p) = driver.backend_pid() {
        pid.store(p as usize, Ordering::SeqCst);
    }
    let mut affected = 0u64;
    for (index, statement) in statements.iter().enumerate() {
        // The flag is checked before the statement, not only inside the sink: a Stop clicked
        // between two statements has to stop the script, not just the statement being read.
        if cancel.load(Ordering::SeqCst) {
            return Err(WorkError {
                index,
                elapsed_ms: 0.0,
                error: Error::Canceled,
            });
        }
        let _ = tx.send((
            id,
            Message::StatementStarted {
                index,
                statement: statement.clone(),
            },
        ));
        let statement_started = Instant::now();
        let mut sent = 0usize;
        let mut cancelled = false;
        let outcome = {
            let mut sink = |rs: ResultSet| -> bool {
                if cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                    return false;
                }
                sent += rs.row_count();
                let _ = tx.send((id, Message::Page { index, page: rs }));
                sent < limit
            };
            driver.run_stream(statement, limit, page_rows, &mut sink)
        };
        let elapsed_ms = statement_started.elapsed().as_secs_f64() * 1000.0;
        let mut result = match outcome {
            Ok(result) => result,
            Err(e) => {
                let error = if cancelled || cancel.load(Ordering::SeqCst) {
                    Error::Canceled
                } else {
                    e
                };
                return Err(WorkError {
                    index,
                    elapsed_ms,
                    error,
                });
            }
        };
        if cancelled || cancel.load(Ordering::SeqCst) {
            return Err(WorkError {
                index,
                elapsed_ms,
                error: Error::Canceled,
            });
        }
        affected += result.affected;
        // A driver with no paging sends its rows back in the result; hand them over now, once, and
        // clear them so the statement's terminal message cannot land a second copy.
        if sent == 0 && !result.rows.is_empty() {
            let page = result.clone();
            let _ = tx.send((id, Message::Page { index, page }));
        }
        result.rows.clear();
        if result.elapsed_ms <= 0.0 {
            result.elapsed_ms = elapsed_ms;
        }
        let _ = tx.send((id, Message::StatementDone { index, result }));
    }
    Ok((started.elapsed().as_secs_f64() * 1000.0, affected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_job_is_not_reported_as_a_failure() {
        // The distinction is the whole point: `Cancelled` is what the user asked for, `Failed` is
        // what the server did to them.
        assert_eq!(JobState::Cancelled.label(), "cancelled");
        assert_ne!(
            JobState::Cancelled.label(),
            JobState::Failed(String::new()).label()
        );
    }

    #[test]
    fn a_job_that_has_not_connected_yet_cancels_without_a_pid() {
        let mut runner = Runner::new();
        let cfg = ConnectionConfig::parse("sqlite:/tmp/nook-runner-test.db").expect("parses");
        let id = runner.start(
            cfg.clone(),
            "select 1".into(),
            vec!["select 1".into()],
            10,
            10,
            None,
            false,
        );
        // The worker may or may not have connected by now; either way the flag is set and the
        // answer names the granularity rather than lying about a backend cancel.
        let note = runner
            .cancel(&cfg, id)
            .or_else(|e| {
                // A job that finished in microseconds is already done; that is a correct refusal.
                if e.to_string().contains("already") {
                    Ok("finished".to_string())
                } else {
                    Err(e)
                }
            })
            .expect("cancel answers");
        assert!(!note.is_empty());
    }

    /// The flag is checked before a statement, not only inside the sink: a Stop clicked between two
    /// statements must leave the later ones unrun. The flag is pre-set so the test cannot race the
    /// worker — no statement should execute at all.
    #[test]
    fn a_cancelled_script_stops_before_its_first_statement() {
        let path =
            std::env::temp_dir().join(format!("nook-runner-cancel-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let cfg = ConnectionConfig::parse(&format!("sqlite:{}", path.display())).expect("parses");
        let (tx, _rx) = channel();
        let cancel = Arc::new(AtomicBool::new(true));
        let pid = Arc::new(AtomicUsize::new(0));
        let report = Report {
            tx: &tx,
            id: 1,
            cancel: &cancel,
            pid: &pid,
        };
        let statements = vec![
            "CREATE TABLE a (id INTEGER)".to_string(),
            "CREATE TABLE b (id INTEGER)".to_string(),
        ];
        let err = work(&cfg, &statements, 100, 10, &report).expect_err("the run must stop");
        assert_eq!(err.index, 0);
        assert!(matches!(err.error, Error::Canceled));
        // Nothing ran: the database holds no table.
        let mut driver = nook_drivers::open(&cfg).expect("opens");
        let rs = driver
            .run("SELECT name FROM sqlite_master WHERE type = 'table'", 10)
            .expect("reads the schema");
        assert_eq!(rs.row_count(), 0, "a cancelled script executed a statement");
    }
}
