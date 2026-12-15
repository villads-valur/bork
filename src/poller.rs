//! The loop every background poller runs: idle while polling is suspended,
//! poll, send the result, wait, repeat until told to stop.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

const SUSPENDED_CHECK: Duration = Duration::from_millis(200);
const STOP_FLAG_CHECK: Duration = Duration::from_secs(1);

/// How a poller waits between polls and learns that it should stop.
pub enum Stop<W = ()> {
    /// A message on the channel cuts the wait short. Dropping the sender
    /// stops the poller.
    Wake(mpsc::Receiver<W>),
    /// Like [`Stop::Wake`], but pauses this long after a wake before
    /// polling, so a burst of wakes that arrive one by one gives one poll.
    WakeSettled(mpsc::Receiver<W>, Duration),
    /// Waits the whole interval. Setting the flag stops the poller.
    Flag(Arc<AtomicBool>),
}

pub enum Trigger<W = ()> {
    Start,
    Timeout,
    /// Something asked for a poll now. Wakes queued during one wait arrive
    /// together, so mashing a refresh key gives one poll, not one each.
    Woken(Vec<W>),
}

/// Where a poll sends its results. A poll that sends more than one can ask
/// whether the receiver is still there before doing more work.
pub struct Outbox<T> {
    tx: mpsc::Sender<T>,
    closed: Cell<bool>,
}

impl<T> Outbox<T> {
    pub fn send(&self, value: T) {
        if self.tx.send(value).is_err() {
            self.closed.set(true);
        }
    }

    /// The receiver is gone, so the poller stops after this poll.
    pub fn closed(&self) -> bool {
        self.closed.get()
    }
}

/// Starts a poller thread. `poll` sends its results through the outbox and
/// returns how long to wait before the next poll. The poller ends when
/// `stop` says so or the returned receiver is dropped.
pub fn spawn<T, W>(
    suspended: Arc<AtomicBool>,
    stop: Stop<W>,
    mut poll: impl FnMut(Trigger<W>, &Outbox<T>) -> Duration + Send + 'static,
) -> mpsc::Receiver<T>
where
    T: Send + 'static,
    W: Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let outbox = Outbox {
            tx,
            closed: Cell::new(false),
        };
        let mut trigger = Trigger::Start;
        loop {
            if stop.requested() {
                break;
            }
            wait_while_suspended(&suspended);
            let wait = poll(trigger, &outbox);
            if outbox.closed() {
                break;
            }
            match stop.wait(wait) {
                Some(next) => trigger = next,
                None => break,
            }
        }
    });
    rx
}

/// A poller with a fixed interval and at most one result per poll.
pub fn spawn_every<T, W>(
    interval: Duration,
    suspended: Arc<AtomicBool>,
    stop: Stop<W>,
    mut poll: impl FnMut(&Trigger<W>) -> Option<T> + Send + 'static,
) -> mpsc::Receiver<T>
where
    T: Send + 'static,
    W: Send + 'static,
{
    spawn(suspended, stop, move |trigger, outbox| {
        if let Some(result) = poll(&trigger) {
            outbox.send(result);
        }
        interval
    })
}

impl Stop<()> {
    pub fn flag(flag: Arc<AtomicBool>) -> Self {
        Stop::Flag(flag)
    }
}

impl<W> Stop<W> {
    fn requested(&self) -> bool {
        match self {
            Stop::Wake(_) | Stop::WakeSettled(..) => false,
            Stop::Flag(flag) => flag.load(Ordering::Relaxed),
        }
    }

    /// `None` when the poller should stop.
    fn wait(&self, interval: Duration) -> Option<Trigger<W>> {
        match self {
            Stop::Wake(wake_rx) => wait_for_wake(wake_rx, interval, Duration::ZERO),
            Stop::WakeSettled(wake_rx, settle) => wait_for_wake(wake_rx, interval, *settle),
            Stop::Flag(flag) => {
                // In slices, so a long interval doesn't outlive the flag.
                let mut left = interval;
                while !left.is_zero() {
                    if flag.load(Ordering::Relaxed) {
                        return None;
                    }
                    let slice = left.min(STOP_FLAG_CHECK);
                    thread::sleep(slice);
                    left -= slice;
                }
                Some(Trigger::Timeout)
            }
        }
    }
}

/// `None` when the sender is gone.
fn wait_for_wake<W>(
    wake_rx: &mpsc::Receiver<W>,
    interval: Duration,
    settle: Duration,
) -> Option<Trigger<W>> {
    match wake_rx.recv_timeout(interval) {
        Ok(wake) => {
            thread::sleep(settle);
            let mut wakes = vec![wake];
            wakes.extend(wake_rx.try_iter());
            Some(Trigger::Woken(wakes))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => Some(Trigger::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
    }
}

/// Pollers idle while a tmux popup or an external editor owns the terminal,
/// so they don't start subprocesses nobody will read.
fn wait_while_suspended(suspended: &AtomicBool) {
    while suspended.load(Ordering::Relaxed) {
        thread::sleep(SUSPENDED_CHECK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(60);
    const PATIENCE: Duration = Duration::from_secs(5);

    fn running() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn label(trigger: &Trigger) -> String {
        match trigger {
            Trigger::Start => "start".to_string(),
            Trigger::Timeout => "timeout".to_string(),
            Trigger::Woken(wakes) => format!("woken by {}", wakes.len()),
        }
    }

    #[test]
    fn polls_at_start_and_again_when_the_wait_runs_out() {
        let (_wake_tx, wake_rx) = mpsc::channel::<()>();
        let rx = spawn_every(
            Duration::from_millis(10),
            running(),
            Stop::Wake(wake_rx),
            |trigger| Some(label(trigger)),
        );

        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), "start");
        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), "timeout");
    }

    #[test]
    fn a_wake_cuts_the_wait_short_and_queued_wakes_give_one_poll() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        for _ in 0..5 {
            wake_tx.send(()).unwrap();
        }
        let rx = spawn_every(LONG, running(), Stop::Wake(wake_rx), |trigger| {
            Some(label(trigger))
        });

        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), "start");
        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), "woken by 5");
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn wakes_sent_during_the_settle_pause_join_the_same_poll() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let settle = Duration::from_millis(500);
        let rx = spawn_every(LONG, running(), Stop::WakeSettled(wake_rx, settle), |t| {
            Some(label(t))
        });
        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), "start");

        wake_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(50));
        wake_tx.send(()).unwrap();

        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), "woken by 2");
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn dropping_the_wake_sender_stops_the_poller() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let rx = spawn_every(LONG, running(), Stop::Wake(wake_rx), |_| Some(()));
        rx.recv_timeout(PATIENCE).unwrap();

        drop(wake_tx);

        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn a_stop_flag_set_before_the_start_means_no_poll() {
        let stop = Arc::new(AtomicBool::new(true));
        let rx = spawn_every(LONG, running(), Stop::flag(stop), |_| Some(()));

        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn a_stop_flag_ends_a_long_wait() {
        let stop = Arc::new(AtomicBool::new(false));
        let rx = spawn_every(LONG, running(), Stop::flag(stop.clone()), |_| Some(()));
        rx.recv_timeout(PATIENCE).unwrap();

        stop.store(true, Ordering::Relaxed);

        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn dropping_the_receiver_stops_the_poller() {
        let (_wake_tx, wake_rx) = mpsc::channel::<()>();
        let (ended_tx, ended_rx) = mpsc::channel::<()>();
        let rx = spawn_every(
            Duration::from_millis(10),
            running(),
            Stop::Wake(wake_rx),
            move |_| {
                // Dropped with the closure, when the poller thread ends.
                let _held = &ended_tx;
                Some(())
            },
        );
        rx.recv_timeout(PATIENCE).unwrap();

        drop(rx);

        assert_eq!(
            ended_rx.recv_timeout(PATIENCE),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn nothing_is_polled_while_suspended() {
        let suspended = Arc::new(AtomicBool::new(true));
        let (_wake_tx, wake_rx) = mpsc::channel::<()>();
        let rx = spawn_every(LONG, suspended.clone(), Stop::Wake(wake_rx), |_| Some(()));

        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        suspended.store(false, Ordering::Relaxed);

        rx.recv_timeout(PATIENCE).unwrap();
    }

    #[test]
    fn a_poll_without_a_result_sends_nothing() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let rx = spawn_every(LONG, running(), Stop::Wake(wake_rx), |trigger| {
            matches!(trigger, Trigger::Woken(_)).then_some("woken")
        });

        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        wake_tx.send(()).unwrap();

        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), "woken");
    }

    #[test]
    fn a_poll_can_send_several_results_and_set_its_own_wait() {
        let (_wake_tx, wake_rx) = mpsc::channel::<()>();
        let rx = spawn(running(), Stop::Wake(wake_rx), |trigger, outbox| {
            if matches!(trigger, Trigger::Start) {
                outbox.send(1);
                outbox.send(2);
                return Duration::from_millis(10);
            }
            outbox.send(3);
            LONG
        });

        let received: Vec<i32> = (0..3).map(|_| rx.recv_timeout(PATIENCE).unwrap()).collect();
        assert_eq!(received, [1, 2, 3]);
    }
}
