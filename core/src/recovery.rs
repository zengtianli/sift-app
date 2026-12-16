//! Bounded background repair and one writer per support directory.
use anyhow::{Context, Result, bail};
use std::{fs::{File, OpenOptions}, os::unix::{fs::OpenOptionsExt, net::UnixStream},
    sync::OnceLock, time::{Duration, Instant}};
use crate::config::Config;

/// The walker fans out with rayon `par_bridge`, which runs on whichever pool it is
/// installed in. The global pool has one default-QoS thread per core, so lowering only
/// the calling thread left repairs on every core: on 2026-09-29 a repair of ~9.4M
/// entries ran at 308–446% CPU and 1.5 GB RSS, pushed the Mac past 95% CPU, and the
/// owner quit Sift from the load prompt (twice). Repairs use this small pool instead.
pub const REPAIR_THREADS: usize = 2;
/// Background QoS (pthread/qos.h): efficiency cores, throttled I/O, yields to the user.
const QOS_CLASS_BACKGROUND: u32 = 0x09;

pub fn repair_pool() -> Option<rayon::ThreadPool> {
    background_pool("sift-repair", REPAIR_THREADS)
}

fn background_pool(name: &'static str, threads: usize) -> Option<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(move |i| format!("{name}-{i}"))
        .start_handler(|_| unsafe { let _ = pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0); })
        .build()
        .ok()
}

/// The incremental walker is serial. Run it on the index thread at background
/// QoS, without a Rayon install/unpark/spin/park cycle for each small batch.
/// Queries restore their prior QoS; full walks and two-thread repairs stay parallel.
pub fn incremental<T>(work: impl FnOnce() -> T) -> T {
    let _priority = BackgroundPriority::enter();
    work()
}

/// A repair waits while the whole Mac is at least this busy…
pub const HOST_BUSY: f64 = 0.5;
/// …but not longer than this after the loss was first seen.
const MAX_DEFER: Duration = Duration::from_secs(30 * 60);

unsafe extern "C" {
    fn mach_host_self() -> u32;
    fn host_statistics(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
}
const HOST_CPU_LOAD_INFO: i32 = 3;
const CPU_STATE_IDLE: usize = 2;

/// Cumulative user/system/idle/nice ticks of all cores.
fn host_cpu_ticks() -> Option<[u32; 4]> {
    static HOST: OnceLock<u32> = OnceLock::new();
    let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
    let (mut ticks, mut count) = ([0u32; 4], 4u32);
    let ok = unsafe { host_statistics(host, HOST_CPU_LOAD_INFO, ticks.as_mut_ptr().cast(), &mut count) } == 0;
    (ok && count == 4).then_some(ticks)
}

/// Busy share of the whole machine between two tick readings (counters may wrap).
pub fn busy_fraction(before: [u32; 4], after: [u32; 4]) -> Option<f64> {
    let delta: Vec<u64> = before.iter().zip(after).map(|(b, a)| a.wrapping_sub(*b) as u64).collect();
    let total: u64 = delta.iter().sum();
    (total > 0).then(|| 1.0 - delta[CPU_STATE_IDLE] as f64 / total as f64)
}

/// Whole-machine CPU use over the last housekeeping tick (one Mach call per tick).
#[derive(Default)]
pub struct HostLoad { last: Option<[u32; 4]> }

impl HostLoad {
    pub fn sample(&mut self) -> Option<f64> {
        let now = host_cpu_ticks()?;
        busy_fraction(self.last.replace(now)?, now)
    }
}

pub fn writer_lock(config: &Config) -> Result<Option<File>> {
    if std::env::var_os("SIFT_READONLY").is_some() { return Ok(None); }
    // Also reject older running builds that predate the file lock.
    if UnixStream::connect(config.socket_path()).is_ok() {
        bail!("another Sift instance already owns this index");
    }
    std::fs::create_dir_all(&config.support_dir)?;
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .mode(0o600).open(config.support_dir.join("writer.lock"))?;
    lock.try_lock().context("another Sift instance owns the index writer lock")?;
    Ok(Some(lock))
}

/// A full walk this old is repeated in the background even when nothing reported a
/// loss: the one guard against changes that never reached the index by any route.
pub const AUDIT_INTERVAL_SECS: u64 = 24 * 60 * 60;

#[derive(Default)]
pub struct RecoverySchedule {
    first_pending: Option<Instant>,
    last_attempt: Option<Instant>,
    attempts: u32,
    /// The pending repair does not wait for a quiet Mac (see `hurry`).
    urgent: bool,
    /// Unix second of the last completed full walk of this index; `Some(0)` when it
    /// was never recorded, `None` when audits are off (the engine sets it at start).
    last_walk: Option<u64>,
}

impl RecoverySchedule {
    /// `host_busy` is the machine's CPU share over the last tick (`None` = unknown).
    /// A repair walks on two background-QoS threads while the loop keeps answering
    /// from the old snapshot, so it does not wait for the user to stop searching:
    /// it starts on the first tick after the loss unless the Mac is busy or a
    /// previous attempt is still backing off.
    pub fn due(&mut self, now: Instant, pending: bool, host_busy: Option<f64>) -> bool {
        if !pending {
            self.first_pending = None;
            // A sustained healthy period resets the retry sequence.
            if self.last_attempt.is_some_and(|t| now.duration_since(t) >= Duration::from_secs(3600)) {
                self.attempts = 0;
            }
            return false;
        }
        let waited = now.duration_since(*self.first_pending.get_or_insert(now));
        (self.urgent || host_busy.is_none_or(|busy| busy < HOST_BUSY) || waited >= MAX_DEFER)
            && self.last_attempt.is_none_or(|t| now.duration_since(t) >= Self::delay(self.attempts))
    }

    pub fn attempted(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        self.first_pending = None;
        self.urgent = false;
        self.attempts = self.attempts.saturating_add(1);
    }

    /// The next repair starts on the next tick however busy the Mac is. For the gap
    /// found at launch after a power cut: the files made just before it are the ones
    /// searched for first, and logging in keeps the Mac busy for the whole deferral.
    pub fn hurry(&mut self) { self.urgent = true; }

    pub fn walked(&mut self, unix: u64) {
        if self.last_walk.is_some() { self.last_walk = Some(unix); }
    }

    pub fn audit_from(&mut self, last_walk: u64) { self.last_walk = Some(last_walk); }

    /// Whether to walk the disk again with no loss reported. Waits for a quiet Mac
    /// without a deadline, and never runs back to back with a repair attempt.
    pub fn audit_due(&self, now: Instant, unix: u64, host_busy: Option<f64>) -> bool {
        self.last_walk.is_some_and(|at| unix.saturating_sub(at) >= AUDIT_INTERVAL_SECS)
            && host_busy.is_some_and(|busy| busy < HOST_BUSY)
            && self.last_attempt.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(3600))
    }

    fn delay(attempts: u32) -> Duration {
        Duration::from_secs(match attempts { 0 => 0, 1 => 300, 2 => 600, 3 => 1200, _ => 3600 })
    }
}

/// Temporarily lower the indexing thread; unspecified QoS restores to default.
pub struct BackgroundPriority { prior: u32, relative: i32, changed: bool }
unsafe extern "C" {
    fn pthread_self() -> usize;
    fn pthread_get_qos_class_np(thread: usize, class: *mut u32, relative: *mut i32) -> i32;
    fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
}
impl BackgroundPriority {
    pub fn enter() -> Self {
        let mut value = Self { prior: 0, relative: 0, changed: false };
        // QOS_CLASS_BACKGROUND from the macOS SDK's pthread/qos.h.
        unsafe {
            if pthread_get_qos_class_np(pthread_self(), &mut value.prior, &mut value.relative) == 0 {
                if value.prior == 0 { value.prior = 0x15; value.relative = 0; }
                value.changed = pthread_set_qos_class_self_np(0x09, 0) == 0;
            }
        }
        value
    }
}
impl Drop for BackgroundPriority {
    fn drop(&mut self) {
        if self.changed { unsafe { pthread_set_qos_class_self_np(self.prior, self.relative); } }
    }
}

/// Held by a caller that is waiting for the index thread to answer.
///
/// Event batches are applied at background QoS (`incremental`), and a request
/// queues behind the batch in progress. With every core busy that batch barely
/// runs: on 2026-12-09, with 16 busy processes and 60,000 files being created, a
/// search the index answers in 4 ms came back after 10.8 s. The override lifts the
/// index thread out of the background band for as long as someone waits and leaves
/// it at background otherwise.
pub struct Waiting(*mut std::ffi::c_void);
unsafe extern "C" {
    fn pthread_override_qos_class_start_np(thread: usize, class: u32, relative: i32) -> *mut std::ffi::c_void;
    fn pthread_override_qos_class_end_np(token: *mut std::ffi::c_void) -> i32;
}
/// QOS_CLASS_USER_INITIATED (pthread/qos.h).
const QOS_CLASS_USER_INITIATED: u32 = 0x19;
impl Waiting {
    /// `thread` is the live index thread's `pthread_t`.
    pub fn on(thread: usize) -> Self {
        Self(unsafe { pthread_override_qos_class_start_np(thread, QOS_CLASS_USER_INITIATED, 0) })
    }
    pub fn nobody() -> Self { Self(std::ptr::null_mut()) }
}
impl Drop for Waiting {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { pthread_override_qos_class_end_np(self.0); } }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_starts_at_once_and_backs_off_without_losing_pending_work() {
        let t = Instant::now();
        let mut schedule = RecoverySchedule::default();
        assert!(!schedule.due(t, false, None));
        assert!(schedule.due(t, true, None));
        schedule.attempted(t);
        assert!(!schedule.due(t + Duration::from_secs(60), true, None));
        assert!(!schedule.due(t + Duration::from_secs(299), true, None));
        assert!(schedule.due(t + Duration::from_secs(300), true, None));
        schedule.attempted(t + Duration::from_secs(300));
        assert!(!schedule.due(t + Duration::from_secs(899), true, None));
        assert!(schedule.due(t + Duration::from_secs(900), true, None));
        assert!(!schedule.due(t + Duration::from_secs(901), false, None));
    }

    #[test]
    fn recovery_waits_while_the_mac_is_busy_but_not_forever() {
        let t = Instant::now();
        let mut schedule = RecoverySchedule::default();
        assert!(schedule.due(t, true, Some(0.1)));
        let mut schedule = RecoverySchedule::default();
        assert!(!schedule.due(t, true, Some(0.6)));
        // The 2026-09-29 incidents started with the host at 70-99% CPU.
        assert!(!schedule.due(t + Duration::from_secs(60), true, Some(0.77)));
        assert!(!schedule.due(t + Duration::from_secs(90), true, Some(HOST_BUSY)));
        assert!(schedule.due(t + Duration::from_secs(120), true, Some(0.3)));
        assert!(!schedule.due(t + Duration::from_secs(29 * 60), true, Some(0.99)));
        assert!(schedule.due(t + Duration::from_secs(30 * 60), true, Some(0.99)));
    }

    #[test]
    fn a_gap_found_at_launch_does_not_wait_for_a_quiet_mac() {
        let t = Instant::now();
        let mut schedule = RecoverySchedule::default();
        assert!(!schedule.due(t, true, Some(0.99)));
        schedule.hurry();
        assert!(schedule.due(t, true, Some(0.99)));
        // One attempt only: a retry backs off and waits for a quiet Mac like any other.
        schedule.attempted(t);
        assert!(!schedule.due(t + Duration::from_secs(300), true, Some(0.99)));
        assert!(schedule.due(t + Duration::from_secs(300), true, Some(0.1)));
    }

    #[test]
    fn audit_walks_once_a_day_on_a_quiet_mac() {
        let t = Instant::now();
        let day = AUDIT_INTERVAL_SECS;
        // Off until the engine says when the index was last walked (unit tests, noop).
        let mut schedule = RecoverySchedule::default();
        assert!(!schedule.audit_due(t, 10 * day, Some(0.0)));
        schedule.walked(5);
        assert!(!schedule.audit_due(t, 10 * day, Some(0.0)));
        // Never recorded (an index from before audits): due at once, on a quiet Mac.
        schedule.audit_from(0);
        assert!(schedule.audit_due(t, 10 * day, Some(0.1)));
        assert!(!schedule.audit_due(t, 10 * day, Some(0.6)));
        assert!(!schedule.audit_due(t, 10 * day, None));
        schedule.walked(10 * day);
        assert!(!schedule.audit_due(t, 11 * day - 1, Some(0.1)));
        assert!(schedule.audit_due(t, 11 * day, Some(0.1)));
        // A repair attempt in the last hour (failed or just finished) holds it back.
        schedule.attempted(t);
        assert!(!schedule.audit_due(t + Duration::from_secs(3599), 11 * day, Some(0.1)));
        assert!(schedule.audit_due(t + Duration::from_secs(3600), 11 * day, Some(0.1)));
    }

    #[test]
    fn a_waiting_caller_lifts_a_background_thread_and_lets_it_drop_back() {
        use std::os::unix::thread::JoinHandleExt;
        use std::sync::mpsc::channel;
        // The priority the scheduler runs the calling thread at, overrides included
        // (mach/thread_info.h: THREAD_EXTENDED_INFO, pth_curpri). The pthread QoS
        // getters report only what the thread asked for itself.
        #[repr(C)]
        struct Extended { user: u64, system: u64, cpu: i32, policy: i32, run: i32, flags: i32, sleep: i32,
            curpri: i32, priority: i32, maxpriority: i32, name: [u8; 64] }
        unsafe extern "C" {
            fn mach_thread_self() -> u32;
            fn thread_info(thread: u32, flavor: u32, info: *mut Extended, count: *mut u32) -> i32;
        }
        fn priority() -> i32 {
            let mut info: Extended = unsafe { std::mem::zeroed() };
            let mut count = (std::mem::size_of::<Extended>() / 4) as u32;
            assert_eq!(unsafe { thread_info(mach_thread_self(), 5, &mut info, &mut count) }, 0);
            info.curpri
        }
        // A whole process can sit in the background band, and then every thread reads 4 whatever it asked for
        // and nothing below can tell working code from broken. Chapter's test pool is such a process: a launchd
        // job with ProcessType=Background (measured 4/4/4/4 with the override on and with it off;
        // setpriority(PRIO_DARWIN_PROCESS, 0, 0) changes nothing there), and so is anything under
        // `taskpolicy -b`. So the measurement moves to a child that is out of the band: `taskpolicy -a` starts it
        // with an application's policies, which sheds the launchd clamp, and the child clears PRIO_DARWIN_BG on
        // itself, which sheds taskpolicy -b. The child is this same test, so it fails for the same reasons.
        const BACKGROUND_BAND: i32 = 4;
        const OUTSIDE: &str = "SIFT_TEST_OUTSIDE_BACKGROUND_BAND";
        const TEST: &str = "recovery::tests::a_waiting_caller_lifts_a_background_thread_and_lets_it_drop_back";
        const COMPARED: &str = "compared outside the background band";
        const NOT_COMPARED: &str = "NOT COMPARED";
        if std::env::var_os(OUTSIDE).is_some() {
            unsafe extern "C" { fn setpriority(which: i32, who: u32, priority: i32) -> i32; }
            // PRIO_DARWIN_PROCESS (sys/resource.h). This process exists only for this test: nothing to restore.
            unsafe { setpriority(4, 0, 0); }
        }
        let own = priority();
        if own <= BACKGROUND_BAND {
            if std::env::var_os(OUTSIDE).is_some() {
                eprintln!("{NOT_COMPARED}: still in the background priority band ({own}) as an application");
                return;
            }
            let child = std::process::Command::new("/usr/sbin/taskpolicy").arg("-a")
                .arg(std::env::current_exe().unwrap()).args(["--exact", TEST, "--nocapture"]).env(OUTSIDE, "1").output();
            let Ok(child) = child else {
                eprintln!("{NOT_COMPARED}: in the background priority band ({own}) and taskpolicy did not start");
                return;
            };
            let said = format!("{}{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
            if child.status.success() && said.contains(NOT_COMPARED) {
                eprintln!("{NOT_COMPARED}: no way out of the background priority band ({own}); run this from a terminal");
                return;
            }
            // `COMPARED` is printed after the last assertion: a child that ran no test at all does not pass.
            assert!(child.status.success() && said.contains(COMPARED), "outside the background band:\n{said}");
            eprintln!("in the background priority band ({own}); {}", said.lines().find(|line| line.contains(COMPARED)).unwrap());
            return;
        }
        let (ask, asked) = channel::<()>();
        let (tell, told) = channel::<i32>();
        let worker = std::thread::spawn(move || {
            let _background = BackgroundPriority::enter();
            while asked.recv().is_ok() { tell.send(priority()).unwrap(); }
        });
        let thread = worker.as_pthread_t() as usize;
        let level = || { ask.send(()).unwrap(); told.recv().unwrap() };
        let background = level();
        assert!(background < own, "background {background}, default {own}");
        let waiting = Waiting::on(thread);
        let lifted = level();
        // Out of the background band, at least level with an ordinary thread (measured
        // 4 -> 31; a process without a window tops out at 31 itself, user-initiated or not;
        // the child started as an application reaches 37 against its own 31).
        assert!(lifted >= own, "lifted {lifted}, default {own}, background {background}");
        drop(waiting);
        assert_eq!(level(), background);
        drop(Waiting::nobody());
        drop(ask);
        worker.join().unwrap();
        eprintln!("{COMPARED}: default {own}, background {background}, lifted {lifted}");
    }

    #[test]
    fn host_busy_share_comes_from_idle_ticks() {
        assert_eq!(busy_fraction([100, 50, 850, 0], [200, 100, 900, 0]), Some(0.75));
        assert_eq!(busy_fraction([u32::MAX, 0, u32::MAX - 9, 0], [9, 0, 0, 0]), Some(0.5));
        assert_eq!(busy_fraction([1, 2, 3, 4], [1, 2, 3, 4]), None);
        let mut host = HostLoad::default();
        assert_eq!(host.sample(), None);
        std::thread::sleep(Duration::from_millis(50));
        assert!(host.sample().is_none_or(|busy| (0.0..=1.0).contains(&busy)));
    }

    #[test]
    fn repair_work_stays_on_two_background_threads() {
        use rayon::iter::{ParallelBridge, ParallelIterator};
        let pool = repair_pool().unwrap();
        // The walker's own fan-out pattern (`par_bridge`), installed in the repair pool.
        let seen: Vec<(Option<usize>, u32)> = pool.install(|| (0..256).par_bridge().map(|_| {
            let (mut class, mut relative) = (0u32, 0i32);
            unsafe { pthread_get_qos_class_np(pthread_self(), &mut class, &mut relative) };
            (rayon::current_thread_index(), class)
        }).collect());
        assert_eq!(pool.current_num_threads(), REPAIR_THREADS);
        assert!(seen.iter().all(|(index, class)|
            index.is_some_and(|i| i < REPAIR_THREADS) && *class == QOS_CLASS_BACKGROUND), "{seen:?}");
    }

    #[test]
    fn incremental_walk_keeps_results_and_does_not_wake_search_workers() {
        let global_threads = rayon::current_num_threads();
        let caller = std::thread::current().id();
        let mut seen = incremental(|| (0..256).map(|value| {
            let (mut class, mut relative) = (0u32, 0i32);
            unsafe { pthread_get_qos_class_np(pthread_self(), &mut class, &mut relative) };
            (value, std::thread::current().id(), class)
        }).collect::<Vec<_>>());
        seen.sort_by_key(|row| row.0);
        assert_eq!(seen.iter().map(|row| row.0).collect::<Vec<_>>(), (0..256).collect::<Vec<_>>());
        assert!(seen.iter().all(|row| row.1 == caller && row.2 == QOS_CLASS_BACKGROUND));
        assert_eq!(rayon::current_num_threads(), global_threads);
    }
    #[test]
    fn only_one_writer_can_hold_a_support_directory() {
        let dir = std::env::temp_dir().join(format!("sift-lock-{}", std::process::id()));
        let config = Config::default_in(&dir);
        let lock = writer_lock(&config).unwrap();
        assert!(writer_lock(&config).is_err());
        drop(lock);
        assert!(writer_lock(&config).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
