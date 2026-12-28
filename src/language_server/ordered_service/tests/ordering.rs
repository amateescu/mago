use super::*;

#[tokio::test(flavor = "current_thread")]
async fn handlers_run_in_arrival_order_off_the_runtime_thread() {
    let (mut service, ready, release) = blocked_service(8);
    let first = service.call(Request::build("block").id(1).finish());
    timeout(DEADLINE, ready).await.unwrap().unwrap();
    let second = service.call(Request::build("second").id(2).finish());
    let third = service.call(Request::build("third").id(3).finish());
    assert!(service.inner.calls.methods.lock().unwrap().is_empty());
    release.send(()).unwrap();
    // Poll replies in reverse order; their handlers must still run in wire order.
    assert!(timeout(DEADLINE, third).await.unwrap().unwrap().is_some());
    assert!(second.await.unwrap().is_some());
    assert!(first.await.unwrap().is_some());
    assert_eq!(*service.inner.calls.methods.lock().unwrap(), ["block", "second", "third"]);
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_runs_without_polling_ordinary_replies() {
    let (mut service, ready, release) = blocked_service(8);
    let mut waiting = vec![service.call(Request::build("block").id(1).finish())];
    timeout(DEADLINE, ready).await.unwrap().unwrap();
    for id in 2..=4 {
        waiting.push(service.call(Request::build("queued").id(id).finish()));
    }
    let cancel = service.call(cancel(1));
    timeout(DEADLINE, service.inner.calls.control.notified()).await.unwrap();
    assert_eq!(*service.inner.calls.methods.lock().unwrap(), ["$/cancelRequest"]);
    release.send(()).unwrap();
    cancel.await.unwrap();
    for response in waiting {
        timeout(DEADLINE, response).await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn exit_releases_replies_while_a_handler_is_blocked() {
    let (mut service, ready, release) = blocked_service(8);
    let first = service.call(Request::build("block").id(1).finish());
    timeout(DEADLINE, ready).await.unwrap().unwrap();
    let queued = service.call(Request::build("queued").id(2).finish());
    service.call(Request::build("exit").finish()).await.unwrap();
    assert!(*service.stopped.borrow());
    assert!(timeout(DEADLINE, first).await.unwrap().unwrap().is_none());
    assert!(timeout(DEADLINE, queued).await.unwrap().unwrap().is_none());
    release.send(()).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn notification_bursts_pass_the_request_capacity_without_stopping() {
    let (mut service, ready, release) = blocked_service(1);
    service.call(Request::build("initialize").id(1).finish()).await.unwrap();
    let first = service.call(Request::build("block").id(2).finish());
    timeout(DEADLINE, ready).await.unwrap().unwrap();
    for index in 0..4 {
        let change = Request::build(format!("change-{index}")).finish();
        assert!(timeout(DEADLINE, service.call(change)).await.unwrap().unwrap().is_none());
    }
    let queued = service.call(Request::build("queued").id(3).finish());
    let busy = service.call(Request::build("busy").id(4).finish()).await.unwrap().unwrap();
    assert_eq!(busy.error().unwrap().code, ErrorCode::ServerError(-32000));
    assert!(!*service.stopped.borrow());
    assert!(matches!(*service.session.lock().unwrap(), SessionState::Running));
    release.send(()).unwrap();
    assert!(timeout(DEADLINE, queued).await.unwrap().unwrap().unwrap().is_ok());
    assert!(first.await.unwrap().unwrap().is_ok());
    assert_eq!(
        *service.inner.calls.methods.lock().unwrap(),
        ["initialize", "block", "change-0", "change-1", "change-2", "change-3", "queued"]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_the_service_releases_waiting_replies() {
    let (mut service, ready, release) = blocked_service(1);
    let response = service.call(Request::build("block").id(1).finish());
    timeout(DEADLINE, ready).await.unwrap().unwrap();
    drop(service);
    assert!(timeout(DEADLINE, response).await.unwrap().unwrap().is_none());
    release.send(()).unwrap();
}

/// Lets waiting completions run at the end of `block`.
struct YieldingService {
    inner: MockService,
    tasks: Tasks,
}

impl Service<Request> for YieldingService {
    type Response = Option<Response>;
    type Error = io::Error;
    type Future = Handler;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: Request) -> Handler {
        let yields = request.method() == "block";
        let handler = self.inner.call(request);
        let tasks = self.tasks.clone();
        Box::pin(async move {
            let result = handler.await;
            if yields {
                assert!(tasks.completion_waits());
                tasks.run_completions().await;
                assert!(!tasks.completion_waits());
                tasks.run_completions().await;
            }
            result
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_yielding_job_lets_completions_pass_queries_but_not_edits() {
    let (started, ready) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    let worker = Worker::with_capacity(8, DEFAULT_STACK_SIZE).unwrap();
    let inner = MockService { calls: Arc::new(Calls::default()), gate: Some((started, wait)) };
    let calls = Arc::clone(&inner.calls);
    let mut service = OrderedService::new(YieldingService { inner, tasks: worker.tasks() }, worker);
    let completion = |id: i64| Request::build("textDocument/completion").id(id).finish();

    let mut replies = vec![service.call(Request::build("block").id(1).finish())];
    timeout(DEADLINE, ready).await.unwrap().unwrap();
    replies.push(service.call(hover(2)));
    replies.push(service.call(completion(3)));
    replies.push(service.call(completion(4)));
    replies.push(service.call(Request::build("textDocument/inlayHint").id(5).finish()));
    replies.push(service.call(completion(6)));
    let cancelled = service.call(completion(7));
    service.call(cancel(7)).await.unwrap();
    assert!(cancelled.await.unwrap().unwrap().is_error());
    service.call(change("file:///a.php", 2, "")).await.unwrap();
    replies.push(service.call(completion(8)));
    release.send(()).unwrap();
    for (index, reply) in replies.into_iter().enumerate() {
        let response = timeout(DEADLINE, reply).await.unwrap().unwrap().unwrap();
        assert!(response.is_ok(), "{index}");
    }

    let expected = [
        "$/cancelRequest",
        "block",
        "textDocument/completion",
        "textDocument/completion",
        "textDocument/completion",
        "textDocument/hover",
        "textDocument/inlayHint",
        "textDocument/didChange",
        "textDocument/completion",
    ];
    assert_eq!(*calls.methods.lock().unwrap(), expected);
}

#[tokio::test(flavor = "current_thread")]
async fn completions_never_pass_jobs_that_may_change_the_workspace() {
    for (method, id, passes) in [
        ("textDocument/hover", Some(2_i64), true),
        ("workspace/symbol", Some(2), true),
        ("codeLens/resolve", Some(2), true),
        ("workspace/executeCommand", Some(2), false),
        ("textDocument/didSave", None, false),
        ("workspace/didChangeWatchedFiles", None, false),
    ] {
        let (mut service, ready, release) = blocked_service(8);
        let first = service.call(Request::build("block").id(1).finish());
        timeout(DEADLINE, ready).await.unwrap().unwrap();
        let tasks = service.queue.tasks();
        let request = Request::build(method);
        let request = if let Some(id) = id { request.id(id) } else { request };
        let _reply = service.call(request.finish());
        let _completion = service.call(Request::build("textDocument/completion").id(3).finish());
        assert_eq!(tasks.completion_waits(), passes, "{method}");
        release.send(()).unwrap();
        first.await.unwrap();
    }
}
