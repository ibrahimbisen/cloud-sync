//! Pause and speed limits, for all transfers together.
//!
//! A limit is one line that every transfer of a direction stands in: each sends (or reads) a small piece and then waits
//! for its turn. The pieces are an eighth of a second of the limit, so with ten transfers at once each still moves about
//! every second. That matters: a server, the network library and Windows give up on a transfer on which nothing moves
//! for a minute.
//!
//! No Windows call in here, so it is tested on every OS.

use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

/// The most one step of a transfer moves.
const PIECE: u64 = 256 * 1024;
/// A lower limit than this is raised to it: with less, no file would arrive before somebody gives up on it.
pub const LOWEST_LIMIT: u64 = 16 * 1024;
/// What a line may catch up on after a wait that took longer than asked for.
const CATCH_UP: Duration = Duration::from_millis(50);
/// The speed shown is that of the last seconds.
const WINDOW: Duration = Duration::from_secs(5);
/// After "Pause", what is on its way has this long to finish. Then it is broken off.
const GRACE: Duration = if cfg!(test) { Duration::from_millis(1500) } else { Duration::from_secs(5) };

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Line {
    /// Bytes per second; 0: no limit.
    rate: u64,
    /// When the next piece may begin.
    next: Instant,
    /// (from when, bytes): what moved in the last seconds.
    moved: VecDeque<(Instant, u64)>,
}

/// The transfers of one direction.
pub struct Limiter(Mutex<Line>);

impl Default for Limiter {
    fn default() -> Self {
        Limiter(Mutex::new(Line { rate: 0, next: Instant::now(), moved: VecDeque::new() }))
    }
}

impl Limiter {
    /// `rate`: bytes per second, 0 for no limit. Also for the transfers that run.
    pub fn set(&self, rate: u64) {
        let mut l = locked(&self.0);
        l.rate = if rate == 0 { 0 } else { rate.max(LOWEST_LIMIT) };
        l.next = Instant::now();
    }

    /// How many of `want` bytes one step may move.
    pub fn piece(&self, want: usize) -> usize {
        let rate = locked(&self.0).rate;
        let most = if rate == 0 { PIECE } else { (rate / 8).clamp(1024, PIECE) };
        want.min(most as usize)
    }

    /// `n` bytes were moved: waits until the next piece may. (No lock is held while it waits.)
    pub fn pay(&self, n: usize) {
        let wait = {
            let mut l = locked(&self.0);
            let now = Instant::now();
            if l.rate == 0 {
                Duration::ZERO
            } else {
                let from = l.next.max(now.checked_sub(CATCH_UP).unwrap_or(now));
                l.next = from + Duration::from_secs_f64(n as f64 / l.rate as f64);
                l.next.saturating_duration_since(now)
            }
        };
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        // (Counted when their turn is over: the speed shown is then never above the limit.)
        let mut l = locked(&self.0);
        let now = Instant::now();
        match l.moved.back_mut() {
            Some((from, sum)) if now - *from < Duration::from_millis(250) => *sum += n as u64,
            _ => l.moved.push_back((now, n as u64)),
        }
        while l.moved.front().is_some_and(|(from, _)| now - *from > WINDOW) {
            l.moved.pop_front();
        }
    }

    /// Bytes per second in the last seconds.
    pub fn speed(&self) -> u64 {
        let l = locked(&self.0);
        let now = Instant::now();
        let recent = || l.moved.iter().filter(|(from, _)| now - *from <= WINDOW);
        let Some((first, _)) = recent().next() else { return 0 };
        let time = (now - *first).max(Duration::from_secs(1));
        (recent().map(|(_, n)| n).sum::<u64>() as f64 / time.as_secs_f64()) as u64
    }
}

#[derive(Debug, Clone, Copy)]
struct Pause {
    /// Unix seconds; None: until it is ended.
    until: Option<i64>,
    /// The same, for a clock that nobody can set.
    end: Option<Instant>,
    since: Instant,
}

#[derive(Default)]
pub struct Control {
    pub up: Limiter,
    pub down: Limiter,
    pause: Mutex<Option<Pause>>,
    /// A pause has ended by itself (its `until`): to be written down.
    ended: Mutex<Option<i64>>,
}

impl Control {
    /// Changes wait from now on. What is on its way may finish within some seconds.
    pub fn pause(&self, until: Option<i64>) {
        let mut p = locked(&self.pause);
        let since = p.map_or_else(Instant::now, |p| p.since);
        let left = until.map(|u| Duration::from_secs((u - chrono::Utc::now().timestamp()).max(0) as u64));
        *p = Some(Pause { until, end: left.and_then(|l| Instant::now().checked_add(l)), since });
    }

    pub fn resume(&self) {
        *locked(&self.pause) = None;
    }

    fn now(&self) -> Option<Pause> {
        let mut p = locked(&self.pause);
        // Its time is over, by the clock, or because it has passed (the clock can be set back meanwhile).
        if let Some(until) = p.and_then(|p| p.until.filter(|u| *u <= chrono::Utc::now().timestamp() || p.end.is_some_and(|e| e <= Instant::now()))) {
            *p = None;
            *locked(&self.ended) = Some(until);
        }
        *p
    }

    /// The end of a pause that has ended by itself since the last call.
    pub fn take_ended(&self) -> Option<i64> {
        self.now();
        locked(&self.ended).take()
    }

    pub fn is_paused(&self) -> bool {
        self.now().is_some()
    }

    /// Until when it is paused. Some(None): until it is ended.
    pub fn paused_until(&self) -> Option<Option<i64>> {
        self.now().map(|p| p.until)
    }

    /// Paused, and what was on its way has had its time to finish.
    pub fn is_cut(&self) -> bool {
        self.now().is_some_and(|p| p.since.elapsed() >= GRACE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_limit_holds_for_all_transfers_together_and_each_gets_its_share() {
        let l = Arc::new(Limiter::default());
        l.set(400_000);
        let began = Instant::now();
        let each: Vec<u64> = (0..8)
            .map(|_| {
                let l = l.clone();
                std::thread::spawn(move || {
                    let mut n = 0;
                    while began.elapsed() < Duration::from_secs(3) {
                        let p = l.piece(1_000_000);
                        l.pay(p);
                        n += p as u64;
                    }
                    n
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        let rate = each.iter().sum::<u64>() as f64 / began.elapsed().as_secs_f64();
        assert!((300_000.0..460_000.0).contains(&rate), "{rate} bytes/s");
        assert!(each.iter().max().unwrap() <= &(each.iter().min().unwrap() * 2), "{each:?}");
        let shown = l.speed();
        assert!((250_000..520_000).contains(&shown), "{shown}");
        // Taken away: nobody waits any more.
        l.set(0);
        let began = Instant::now();
        (0..1000).for_each(|_| l.pay(l.piece(1_000_000)));
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_lowest_limit_still_moves_every_transfer_often() {
        let l = Limiter::default();
        l.set(1);
        assert_eq!(l.piece(1_000_000), 2048);
        // Ten transfers: ten pieces in a second and a quarter.
        let began = Instant::now();
        (0..10).for_each(|_| l.pay(2048));
        assert!((1.0..2.5).contains(&began.elapsed().as_secs_f64()), "{:?}", began.elapsed());
    }

    #[test]
    fn a_pause_ends_by_itself_and_cuts_off_after_a_while() {
        let c = Control::default();
        assert!(!c.is_paused() && !c.is_cut());
        c.pause(None);
        assert!(c.is_paused() && !c.is_cut() && c.paused_until() == Some(None));
        std::thread::sleep(GRACE + Duration::from_millis(50));
        assert!(c.is_cut());
        let soon = chrono::Utc::now().timestamp() + 2;
        c.pause(Some(soon)); // another time, the same pause
        assert!(c.is_cut() && c.paused_until() == Some(Some(soon)));
        std::thread::sleep(Duration::from_millis(2100));
        assert!(!c.is_paused() && !c.is_cut() && c.paused_until().is_none());
        assert_eq!((c.take_ended(), c.take_ended()), (Some(soon), None));
        // The clock is set back by an hour in the middle of it: as long as it was to be, and no longer.
        c.pause(Some(chrono::Utc::now().timestamp() + 1));
        locked(&c.pause).as_mut().unwrap().until = Some(chrono::Utc::now().timestamp() + 3600);
        assert!(c.is_paused());
        std::thread::sleep(Duration::from_millis(1100));
        assert!(!c.is_paused() && c.take_ended().is_some());
        c.pause(None);
        c.resume();
        assert!(!c.is_paused());
    }
}
