use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::Weak;

use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tower_lsp_server::jsonrpc::Error;
use tower_lsp_server::jsonrpc::Id;
use tower_lsp_server::jsonrpc::Request;
use tower_lsp_server::jsonrpc::Response;

use super::Handler;
use super::Output;
use super::SessionState;

struct Job {
    handler: Handler,
    reply: oneshot::Sender<Output>,
}

/// Decides which jobs a completion may pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum JobKind {
    /// Stores the text of an open document.
    Buffer,
    Completion,
    /// Reads the workspace without changing it. A completion may pass it, because the answer stays the same.
    Query,
    Other,
}

pub(super) struct Slot {
    id: Option<Id>,
    job: Mutex<Option<Job>>,
    kind: JobKind,
}

impl Slot {
    pub(super) fn replace_queued(
        &self,
        request: Request,
        prepare: impl FnOnce(Request) -> io::Result<Handler>,
    ) -> io::Result<Option<Request>> {
        let mut queued = self.job.lock().unwrap();
        let Some(Job { handler, reply }) = queued.take() else {
            return Ok(Some(request));
        };
        // Free the old text before reserving its replacement, keeping the slot and reply.
        drop(handler);
        *queued = Some(Job { handler: prepare(request)?, reply });
        Ok(None)
    }
}

#[derive(Clone, Default)]
struct PendingRequests(Arc<Mutex<HashMap<Id, Weak<Slot>>>>);

impl PendingRequests {
    fn find(&self, id: &Id) -> Option<Arc<Slot>> {
        self.0.lock().unwrap().get(id).and_then(Weak::upgrade)
    }

    fn insert(&self, slot: &Arc<Slot>) {
        if let Some(id) = &slot.id {
            // Tower rejects duplicate IDs; keep the first request as the cancellation target.
            self.0.lock().unwrap().entry(id.clone()).or_insert_with(|| Arc::downgrade(slot));
        }
    }

    fn remove(&self, slot: &Arc<Slot>) {
        if let Some(id) = &slot.id {
            let mut pending = self.0.lock().unwrap();
            if pending.get(id).is_some_and(|entry| entry.ptr_eq(&Arc::downgrade(slot))) {
                pending.remove(id);
            }
        }
    }
}

#[derive(Default)]
struct Waiting {
    jobs: VecDeque<Arc<Slot>>,
    requests: usize,
    pushed: u64,
    closed: bool,
}

impl Waiting {
    fn is_buffer_next(&self) -> bool {
        self.jobs.front().is_some_and(|slot| slot.kind == JobKind::Buffer)
    }

    /// The first completion with nothing but queries ahead of it.
    fn next_completion(&self) -> Option<usize> {
        let index = self.jobs.iter().position(|slot| slot.kind != JobKind::Query)?;
        (self.jobs[index].kind == JobKind::Completion).then_some(index)
    }
}

struct WorkerQueue {
    waiting: Mutex<Waiting>,
    ready: Condvar,
    capacity: usize,
    /// The running job lets waiting completions go first.
    yielded: Notify,
}

impl WorkerQueue {
    fn pop_completion(&self) -> Option<Arc<Slot>> {
        let mut waiting = self.waiting.lock().unwrap();
        let index = waiting.next_completion()?;
        waiting.requests -= 1;
        waiting.jobs.remove(index)
    }

    fn push(&self, slot: Arc<Slot>) -> io::Result<u64> {
        let mut waiting = self.waiting.lock().unwrap();
        if waiting.closed {
            return Err(io::Error::other("language server worker stopped"));
        }
        if slot.id.is_some() {
            if waiting.requests >= self.capacity {
                return Err(io::Error::other("language server request queue is full"));
            }
            waiting.requests += 1;
        }
        waiting.jobs.push_back(slot);
        waiting.pushed += 1;
        let pushed = waiting.pushed;
        drop(waiting);
        self.ready.notify_one();
        Ok(pushed)
    }

    fn pop(&self) -> Option<Arc<Slot>> {
        let mut waiting = self.waiting.lock().unwrap();
        loop {
            if let Some(slot) = waiting.jobs.pop_front() {
                if slot.id.is_some() {
                    waiting.requests -= 1;
                }
                return Some(slot);
            }
            if waiting.closed {
                return None;
            }
            waiting = self.ready.wait(waiting).unwrap();
        }
    }

    fn remove(&self, slot: &Arc<Slot>) {
        let mut waiting = self.waiting.lock().unwrap();
        let queued = waiting.jobs.len();
        waiting.jobs.retain(|queued| !Arc::ptr_eq(queued, slot));
        if waiting.jobs.len() < queued && slot.id.is_some() {
            waiting.requests -= 1;
        }
    }

    fn close(&self) {
        let mut waiting = self.waiting.lock().unwrap();
        waiting.closed = true;
        waiting.requests = 0;
        let jobs = std::mem::take(&mut waiting.jobs);
        drop(waiting);
        self.ready.notify_all();
        drop(jobs);
    }
}

pub(super) struct Queue {
    jobs: Arc<WorkerQueue>,
    pending: PendingRequests,
    session: Weak<Mutex<SessionState>>,
}

/// Queue the server's own work on the worker, behind the messages already waiting.
/// A task runs only while the session is running.
#[derive(Clone, Default)]
pub(in crate::language_server) struct Tasks {
    jobs: Weak<WorkerQueue>,
    session: Weak<Mutex<SessionState>>,
}

impl Tasks {
    /// Whether the next job stores the text of an open document, so analysis can wait for it.
    pub(in crate::language_server) fn buffer_follows(&self) -> bool {
        self.jobs.upgrade().is_some_and(|jobs| jobs.waiting.lock().unwrap().is_buffer_next())
    }

    /// Whether [`Self::run_completions`] has something to run.
    pub(in crate::language_server) fn completion_waits(&self) -> bool {
        self.jobs.upgrade().is_some_and(|jobs| jobs.waiting.lock().unwrap().next_completion().is_some())
    }

    /// Runs the completions that wait behind the running job, except those behind an edit or another change. Only
    /// the running job may call this, and it must not hold the lock of the registry then.
    pub(in crate::language_server) async fn run_completions(&self) {
        if let Some(jobs) = self.jobs.upgrade() {
            jobs.yielded.notify_one();
        }
        tokio::task::yield_now().await;
    }

    pub(in crate::language_server) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let Some(jobs) = self.jobs.upgrade() else { return };
        let session = self.session.clone();
        let (reply, _) = oneshot::channel();
        let handler: Handler = Box::pin(async move {
            if session.upgrade().is_some_and(|session| matches!(*session.lock().unwrap(), SessionState::Running)) {
                task.await;
            }
            Ok(None)
        });
        let _ =
            jobs.push(Arc::new(Slot { id: None, job: Mutex::new(Some(Job { handler, reply })), kind: JobKind::Other }));
    }
}

impl Queue {
    pub(super) fn new(
        capacity: usize,
        stack_size: usize,
        stopped: watch::Sender<bool>,
        session: Arc<Mutex<SessionState>>,
    ) -> io::Result<Self> {
        let jobs = Arc::new(WorkerQueue {
            waiting: Mutex::default(),
            ready: Condvar::new(),
            capacity,
            yielded: Notify::new(),
        });
        let tasks_session = Arc::downgrade(&session);
        let worker_jobs = Arc::clone(&jobs);
        let pending = PendingRequests::default();
        let worker_pending = pending.clone();
        let mut stop = stopped.subscribe();
        let runtime = Handle::current();
        std::thread::Builder::new().name("mago-lsp".into()).stack_size(stack_size).spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while let Some(slot) = worker_jobs.pop() {
                    if *stop.borrow() {
                        break;
                    }
                    let Some(job) = slot.job.lock().unwrap().take() else { continue };
                    let goes_on = runtime.block_on(async {
                        tokio::select! {
                            biased;
                            _ = stop.changed() => None,
                            goes_on = run(&worker_jobs, &worker_pending, &session, &slot, job) => Some(goes_on),
                        }
                    });
                    if goes_on.is_none() {
                        worker_pending.remove(&slot);
                    }
                    if goes_on != Some(true) {
                        break;
                    }
                }
            }));

            if outcome.is_err() {
                *session.lock().unwrap() = SessionState::Failed("language server worker panicked".into());
                tracing::error!("language server worker panicked");
            }

            stopped.send_replace(true);
            worker_jobs.close();
        })?;

        Ok(Self { jobs, pending, session: tasks_session })
    }

    pub(super) fn find(&self, id: &Id) -> Option<Arc<Slot>> {
        self.pending.find(id)
    }

    pub(super) fn tasks(&self) -> Tasks {
        Tasks { jobs: Arc::downgrade(&self.jobs), session: self.session.clone() }
    }

    /// Replace a queued notification only if nothing was queued after the push numbered `pushed`.
    pub(super) fn replace_queued(
        &self,
        slot: &Slot,
        pushed: u64,
        request: Request,
        prepare: impl FnOnce(Request) -> io::Result<Handler>,
    ) -> io::Result<Option<Request>> {
        let waiting = self.jobs.waiting.lock().unwrap();
        if waiting.pushed != pushed {
            return Ok(Some(request));
        }
        let replaced = slot.replace_queued(request, prepare);
        drop(waiting);
        replaced
    }

    pub(super) fn is_full(&self) -> bool {
        self.jobs.waiting.lock().unwrap().requests >= self.jobs.capacity
    }

    pub(super) fn cancel(&self, handler: Handler, cancelled: Option<Arc<Slot>>) -> Handler {
        // Poll cancellation even when Tower's ordinary handler slots are full.
        let pending = self.pending.clone();
        let jobs = Arc::clone(&self.jobs);
        let task = tokio::spawn(async move {
            let result = handler.await;
            if let Some(slot) = cancelled.filter(|_| matches!(&result, Ok(None))) {
                let job = slot.job.lock().unwrap().take();
                if let Some(Job { handler, reply }) = job {
                    // Tower has removed the ID. Drop its old future before the client can reuse it.
                    drop(handler);
                    pending.remove(&slot);
                    // Release capacity before the client sees the reply and reuses the request ID.
                    jobs.remove(&slot);
                    let response = Response::from_error(slot.id.clone().unwrap(), Error::request_cancelled());
                    let _ = reply.send(Ok(Some(response)));
                }
            }
            result
        });
        Box::pin(async move { task.await.map_err(io::Error::other)? })
    }

    pub(super) fn enqueue(
        &self,
        id: Option<Id>,
        handler: Handler,
        kind: JobKind,
        mut stop: watch::Receiver<bool>,
    ) -> io::Result<(Weak<Slot>, Handler, u64)> {
        let (reply, response) = oneshot::channel();
        let notification = id.is_none();
        let slot = Arc::new(Slot { id, job: Mutex::new(Some(Job { handler, reply })), kind });
        self.pending.insert(&slot);
        let pushed = match self.jobs.push(Arc::clone(&slot)) {
            Ok(pushed) => pushed,
            Err(error) => {
                self.pending.remove(&slot);
                return Err(error);
            }
        };

        if notification {
            return Ok((Arc::downgrade(&slot), Box::pin(std::future::ready(Ok(None))), pushed));
        }

        let reply = Box::pin(async move {
            if *stop.borrow() {
                return Ok(None);
            }
            tokio::select! {
                result = response => result.map_err(|_| io::Error::other("language server worker stopped"))?,
                _ = stop.changed() => Ok(None),
            }
        });

        Ok((Arc::downgrade(&slot), reply, pushed))
    }
}

/// Runs a job, and the waiting completions whenever it yields. Returns `false` if one of them failed.
async fn run(
    jobs: &WorkerQueue,
    pending: &PendingRequests,
    session: &Mutex<SessionState>,
    slot: &Arc<Slot>,
    job: Job,
) -> bool {
    let Job { mut handler, reply } = job;
    // Poll admitted handlers even if their replies drop; Tower clears IDs on completion.
    let result = loop {
        tokio::select! {
            biased;
            result = &mut handler => break result,
            () = jobs.yielded.notified() => {}
        }
        while let Some(slot) = jobs.pop_completion() {
            let Some(Job { handler, reply }) = slot.job.lock().unwrap().take() else { continue };
            if !finish(pending, session, &slot, reply, handler.await) {
                return false;
            }
        }
    };
    finish(pending, session, slot, reply, result)
}

/// Returns `false` if the job failed, which ends the session.
fn finish(
    pending: &PendingRequests,
    session: &Mutex<SessionState>,
    slot: &Arc<Slot>,
    reply: oneshot::Sender<Output>,
    result: Output,
) -> bool {
    pending.remove(slot);
    if let Err(error) = &result {
        *session.lock().unwrap() = SessionState::Failed(error.to_string());
    }
    let goes_on = result.is_ok();
    let _ = reply.send(result);
    goes_on
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.jobs.close();
    }
}

#[cfg(test)]
mod tests {
    use crate::consts::DEFAULT_STACK_SIZE;

    use super::*;

    fn slot(id: i64) -> Arc<Slot> {
        Arc::new(Slot { id: Some(id.into()), job: Mutex::new(None), kind: JobKind::Other })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropping_an_empty_queue_stops_its_worker() {
        let (stopped, mut stop) = watch::channel(false);
        let queue = Queue::new(1, DEFAULT_STACK_SIZE, stopped, Arc::new(Mutex::new(SessionState::default()))).unwrap();
        drop(queue);
        tokio::time::timeout(std::time::Duration::from_secs(5), stop.changed()).await.unwrap().unwrap();
        assert!(*stop.borrow());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_job_can_use_the_configured_stack() {
        let queue =
            Queue::new(1, DEFAULT_STACK_SIZE, watch::channel(false).0, Arc::new(Mutex::new(SessionState::default())))
                .unwrap();
        let (reply, done) = oneshot::channel();
        let handler: Handler = Box::pin(async {
            std::hint::black_box(&mut [1u8; DEFAULT_STACK_SIZE / 2]);
            Ok(None)
        });
        let job = Mutex::new(Some(Job { handler, reply }));
        queue.jobs.push(Arc::new(Slot { id: None, job, kind: JobKind::Other })).unwrap();
        assert!(done.await.unwrap().unwrap().is_none());
    }

    #[test]
    fn duplicate_slots_cannot_replace_or_remove_the_first_request() {
        let pending = PendingRequests::default();
        let first = slot(1);
        let duplicate = slot(1);
        pending.insert(&first);
        pending.insert(&duplicate);
        assert!(Arc::ptr_eq(&pending.find(&1.into()).unwrap(), &first));
        pending.remove(&duplicate);
        assert!(Arc::ptr_eq(&pending.find(&1.into()).unwrap(), &first));
        pending.remove(&first);
        assert!(pending.find(&1.into()).is_none());
    }

    #[test]
    fn stale_slot_cleanup_cannot_remove_a_reused_request_id() {
        let pending = PendingRequests::default();
        let old = slot(1);
        pending.insert(&old);
        pending.remove(&old);
        let current = slot(1);
        pending.insert(&current);
        pending.remove(&old);
        assert!(Arc::ptr_eq(&pending.find(&1.into()).unwrap(), &current));
        pending.remove(&current);
        assert!(pending.find(&1.into()).is_none());
    }

    #[test]
    fn a_started_slot_returns_the_request_without_preparing_a_handler() {
        let slot = slot(1);
        let request = Request::build("textDocument/didChange").finish();
        let returned = slot.replace_queued(request.clone(), |_| panic!("handler must not be prepared"));
        assert_eq!(returned.unwrap(), Some(request));
    }
}
