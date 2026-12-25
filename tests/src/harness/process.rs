//! A child process that cannot outlive the test that started it.

use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

pub struct Process {
    pub child: Child,
    grace: Duration,
}

impl Process {
    #[track_caller]
    pub fn spawn(command: &mut Command) -> Process {
        let child = command.spawn().unwrap_or_else(|error| panic!("{command:?}: {error}"));
        Process { child, grace: Duration::from_secs(20) }
    }

    /// How long a stop may take before it fails the test.
    pub fn grace(mut self, grace: Duration) -> Process {
        self.grace = grace;
        self
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn signal(&self, signal: i32) {
        // SAFETY: kill has no memory effects, and the child is not reaped until wait succeeds.
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }

    pub fn running(&mut self) -> bool {
        self.child.try_wait().expect("the child can be polled").is_none()
    }

    /// Waits for the process to end, or returns None at the deadline.
    pub fn wait(&mut self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().expect("the child can be polled") {
                return Some(status);
            }
            if Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asks the process to end. Fails the test if it does not end in time.
    #[track_caller]
    pub fn stop(&mut self) -> ExitStatus {
        if self.running() {
            self.signal(libc::SIGTERM);
        }
        self.wait(self.grace).unwrap_or_else(|| {
            let _ = self.child.kill();
            let _ = self.child.wait();
            panic!("the process ignored SIGTERM for {:?}", self.grace)
        })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        } else {
            self.stop();
        }
    }
}
