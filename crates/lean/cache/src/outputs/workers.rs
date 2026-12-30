//! Reuse idle threads for socket requests and their helpers.
//! A fixed queue could strand a request waiting for work behind itself.
//! Never wait for a thread: reuse one or start one, as before. The shared semaphore
//! limits outstanding reads, including completed but untaken files.

use covalence_lib_data::Idle;
use std::sync::mpsc;

type Job = Box<dyn FnOnce() + Send>;
type Workers = Idle<mpsc::Sender<Job>>;

pub(super) fn dispatch(job: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    static IDLE: Workers = Idle::new(super::MAX_HELPERS);
    submit(&IDLE, Box::new(job))
}

fn submit(idle: &'static Workers, mut job: Job) -> std::io::Result<()> {
    if let Some(worker) = idle.take() {
        match worker.send(job) {
            Ok(()) => return Ok(()),
            Err(e) => job = e.0,
        }
    }
    std::thread::Builder::new().spawn(move || {
        let (send, recv) = mpsc::channel();
        loop {
            job();
            // Only advertise the thread once the job returned. A panic
            // drops the result sender and retires this worker instead.
            if !idle.offer(send.clone()) {
                return;
            }
            let Ok(next) = recv.recv() else { return };
            job = next;
        }
    })?;
    Ok(())
}

#[test]
fn a_busy_request_does_not_queue_its_helper_behind_itself() {
    use std::time::Duration;
    static IDLE: Workers = Idle::new(super::MAX_HELPERS);
    // Stand in for the only idle worker so we can run the request here.
    let (worker, next) = mpsc::channel();
    assert!(IDLE.offer(worker));
    submit(
        &IDLE,
        Box::new(|| {
            let (done, result) = mpsc::channel();
            submit(
                &IDLE,
                Box::new(move || done.send(std::thread::current().id()).unwrap()),
            )
            .unwrap();
            assert_ne!(
                std::thread::current().id(),
                result.recv_timeout(Duration::from_secs(5)).unwrap()
            );
        }),
    )
    .unwrap();
    next.recv_timeout(Duration::from_secs(5)).unwrap()();
    assert!(next.try_recv().is_err());
}

#[test]
fn a_disconnected_idle_worker_does_not_lose_the_request() {
    use std::time::Duration;
    static IDLE: Workers = Idle::new(super::MAX_HELPERS);
    let (worker, gone) = mpsc::channel();
    drop(gone);
    assert!(IDLE.offer(worker));
    let (done, result) = mpsc::channel();
    submit(&IDLE, Box::new(move || done.send(()).unwrap())).unwrap();
    result.recv_timeout(Duration::from_secs(5)).unwrap();
}
