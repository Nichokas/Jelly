//! Child processes that are reaped even when the request owning them is abandoned.

use std::ops::{Deref, DerefMut};
use tokio::process::Child;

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
