//! Opt-in bounded busy-waiting for the request loop.
//!
//! A training client sends its next batch shortly after decoding the last
//! reply. Waking a parked thread on a sleeping core costs tens of
//! microseconds and leaves its caches cold. With `--spin-us`, the request
//! reader and the step workers poll for that long before blocking normally.

use std::{
    any::Any,
    io::{self, BufRead, BufReader},
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Read newline-terminated requests, polling briefly before each read.
pub struct Requests {
    // Reads larger than the standard library's own stdin buffer bypass it,
    // so an empty buffer here means no request bytes have been read yet.
    reader: BufReader<io::Stdin>,
    spin: Duration,
}

impl Requests {
    pub fn stdin(spin: Duration) -> Self {
        Self {
            reader: BufReader::with_capacity(1 << 16, io::stdin()),
            spin,
        }
    }

    pub fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
        if self.reader.buffer().is_empty() && !self.spin.is_zero() {
            wait_readable(self.spin);
        }
        self.reader.read_line(line)
    }
}

#[cfg(target_os = "linux")]
fn wait_readable(spin: Duration) {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, count: u64, timeout: i32) -> i32;
    }
    let start = Instant::now();
    loop {
        let mut fd = PollFd {
            fd: 0,
            events: 1,
            revents: 0,
        };
        // A zero timeout never blocks. Any event, including hangup, ends the spin.
        if unsafe { poll(&mut fd, 1, 0) } != 0 || start.elapsed() >= spin {
            return;
        }
        std::hint::spin_loop();
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_readable(_spin: Duration) {}

type ErasedJob = *const (dyn Fn(usize) + Sync + 'static);

struct Batch {
    job: Option<ErasedJob>,
    count: usize,
    joined: usize,
}

// The pointer is only dereferenced while the publishing thread keeps the job
// alive, which `Pool::run` guarantees by waiting for every joined worker.
unsafe impl Send for Batch {}

struct Shared {
    generation: AtomicU64,
    batch: Mutex<Batch>,
    next: AtomicUsize,
    done: AtomicUsize,
    left: AtomicUsize,
    parked: Vec<AtomicBool>,
    panic: Mutex<Option<Box<dyn Any + Send>>>,
    shutdown: AtomicBool,
    spin: Duration,
}

/// A fixed pool whose workers claim job indices one at a time. Idle workers
/// spin for a bounded time and then park until the next batch.
pub struct Pool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Pool {
    /// `threads` counts the calling thread, which also runs jobs.
    pub fn new(threads: usize, spin: Duration) -> io::Result<Self> {
        let helpers = threads.saturating_sub(1);
        let shared = Arc::new(Shared {
            generation: AtomicU64::new(0),
            batch: Mutex::new(Batch {
                job: None,
                count: 0,
                joined: 0,
            }),
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            left: AtomicUsize::new(0),
            parked: (0..helpers).map(|_| AtomicBool::new(false)).collect(),
            panic: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            spin,
        });
        let threads = (0..helpers)
            .map(|index| {
                let shared = shared.clone();
                thread::Builder::new()
                    .name(format!("battle-step-{index}"))
                    .spawn(move || worker(&shared, index))
            })
            .collect::<io::Result<_>>()?;
        Ok(Self { shared, threads })
    }

    pub fn threads(&self) -> usize {
        self.threads.len() + 1
    }

    /// Run `job(i)` once for each `i < count` and return when all have finished.
    pub fn run(&self, count: usize, job: &(dyn Fn(usize) + Sync)) {
        if count == 0 {
            return;
        }
        let shared = &*self.shared;
        // Erase the lifetime. Workers stop using the pointer before `run` returns.
        let erased: ErasedJob =
            unsafe { std::mem::transmute(job as *const (dyn Fn(usize) + Sync)) };
        {
            let mut batch = shared.batch.lock().unwrap();
            batch.job = Some(erased);
            batch.count = count;
            batch.joined = 0;
            shared.next.store(0, Ordering::Relaxed);
            shared.done.store(0, Ordering::Relaxed);
            shared.left.store(0, Ordering::Relaxed);
            shared.generation.fetch_add(1, Ordering::SeqCst);
        }
        for (flag, thread) in shared.parked.iter().zip(&self.threads) {
            if flag.swap(false, Ordering::SeqCst) {
                thread.thread().unpark();
            }
        }
        claim(shared, job, count);
        while shared.done.load(Ordering::Acquire) < count {
            std::hint::spin_loop();
        }
        let joined = {
            let mut batch = shared.batch.lock().unwrap();
            batch.job = None;
            batch.joined
        };
        while shared.left.load(Ordering::Acquire) < joined {
            std::hint::spin_loop();
        }
        if let Some(payload) = shared.panic.lock().unwrap().take() {
            panic::resume_unwind(payload);
        }
    }
}

fn claim(shared: &Shared, job: &(dyn Fn(usize) + Sync), count: usize) {
    loop {
        let index = shared.next.fetch_add(1, Ordering::AcqRel);
        if index >= count {
            return;
        }
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| job(index))) {
            shared.panic.lock().unwrap().get_or_insert(payload);
        }
        shared.done.fetch_add(1, Ordering::Release);
    }
}

fn worker(shared: &Shared, index: usize) {
    let mut seen = 0;
    loop {
        let mut start = Instant::now();
        let mut spins = 0u32;
        loop {
            if shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            if shared.generation.load(Ordering::Acquire) != seen {
                break;
            }
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(64) && start.elapsed() >= shared.spin {
                shared.parked[index].store(true, Ordering::SeqCst);
                if shared.generation.load(Ordering::SeqCst) == seen
                    && !shared.shutdown.load(Ordering::SeqCst)
                {
                    thread::park();
                }
                shared.parked[index].store(false, Ordering::SeqCst);
                start = Instant::now();
            } else {
                std::hint::spin_loop();
            }
        }
        let (job, count) = {
            let mut batch = shared.batch.lock().unwrap();
            seen = shared.generation.load(Ordering::Acquire);
            let Some(job) = batch.job else {
                continue;
            };
            batch.joined += 1;
            (job, batch.count)
        };
        // Safety: the publisher waits for `left` to reach `joined` before
        // the job's borrow ends, so the pointer is valid until we leave.
        claim(shared, unsafe { &*job }, count);
        shared.left.fetch_add(1, Ordering::Release);
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}
