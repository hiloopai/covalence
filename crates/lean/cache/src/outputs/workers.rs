//! Reuse idle threads for socket requests, their helpers and small uploads.
//! A fixed queue could strand a request waiting for work behind itself.
//! Never wait for a thread: reuse one or start one, as before. ReaderSlot
//! limits outstanding reads, including completed but untaken files. Each
//! publisher limits its own outstanding transfers.

use std::sync::{Mutex, mpsc};

type Job = Box<dyn FnOnce() + Send>;
type Idle = Mutex<Vec<mpsc::Sender<Job>>>;

pub(super) fn dispatch(job: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    static IDLE: Idle = Mutex::new(Vec::new());
    submit(&IDLE, Box::new(job))
}

fn submit(idle: &'static Idle, mut job: Job) -> std::io::Result<()> {
    let spare = || idle.lock().unwrap_or_else(|e| e.into_inner());
    let worker = spare().pop();
    if let Some(worker) = worker {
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
            {
                let mut available = spare();
                if available.len() >= super::MAX_HELPERS {
                    return;
                }
                available.push(send.clone());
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
    static IDLE: Idle = Mutex::new(Vec::new());
    // Stand in for the only idle worker so we can run the request here.
    let (worker, next) = mpsc::channel();
    IDLE.lock().unwrap().push(worker);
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
    static IDLE: Idle = Mutex::new(Vec::new());
    let (worker, gone) = mpsc::channel();
    drop(gone);
    IDLE.lock().unwrap().push(worker);
    let (done, result) = mpsc::channel();
    submit(&IDLE, Box::new(move || done.send(()).unwrap())).unwrap();
    result.recv_timeout(Duration::from_secs(5)).unwrap();
}
