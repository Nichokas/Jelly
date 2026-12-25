//! Child processes that are reaped even when the request owning them is abandoned, and those that
//! give way to the rest of the machine.

use std::ops::{Deref, DerefMut};
use tokio::process::{Child, Command};

/// Lowers the processor priority of a command. For work that nobody is waiting for, so playback
/// and pages stay fast on a small processor. It still gets about a tenth of a busy processor,
/// because with less it could run into its time limit.
pub fn background(command: &mut Command) {
    #[cfg(unix)]
    // SAFETY: `nice` is one system call and touches no memory, so it may run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::nice(10);
            Ok(())
        });
    }
}

/// Kills and waits for the child on drop. `kill_on_drop` alone sends the signal, but tokio
/// collects the exit status only when it next spawns or waits on a process, so a quiet
/// server keeps the zombie.
pub struct Reaped(Option<Child>);

impl Reaped {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }
}

impl Deref for Reaped {
    type Target = Child;

    fn deref(&self) -> &Child {
        self.0.as_ref().expect("child present until drop")
    }
}

impl DerefMut for Reaped {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child present until drop")
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = child.kill().await;
            });
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_work_has_a_lower_priority() {
        // Without arguments, `nice` prints its own priority.
        async fn priority(mut command: Command) -> i32 {
            let output = command.output().await.unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            text.trim().parse().unwrap()
        }
        let mut lowered = Command::new("nice");
        background(&mut lowered);
        // The tests themselves may run at a low priority, and 19 is the lowest.
        let own = priority(Command::new("nice")).await;
        assert_eq!(priority(lowered).await, (own + 10).min(19));
    }
}
