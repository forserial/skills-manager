//! Git reads that must not reach a remote (sm-2eo.7). Fork-only.
//!
//! A partial clone fetches a missing object from its promisor remote when a
//! command needs it, so even `git status` can contact a remote. While a
//! [`LocalOnly`] guard is alive, every git child this thread starts is told
//! not to (`GIT_NO_LAZY_FETCH`): a missing object then fails the command,
//! and its caller reads that as not known.

use std::cell::Cell;
use std::marker::PhantomData;
use std::process::Command;

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Git children started on this thread while it lives read local objects
/// only. Guards nest.
pub struct LocalOnly {
    // The setting belongs to this thread.
    _not_send: PhantomData<*const ()>,
}

impl LocalOnly {
    pub fn begin() -> Self {
        DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self {
            _not_send: PhantomData,
        }
    }
}

impl Drop for LocalOnly {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

/// Tell `command` not to fetch missing objects, inside a [`LocalOnly`].
pub(crate) fn apply(command: &mut Command) {
    if DEPTH.with(Cell::get) > 0 {
        command.env("GIT_NO_LAZY_FETCH", "1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lazy_fetch_setting(command: &Command) -> Option<String> {
        command
            .get_envs()
            .find(|(key, _)| *key == "GIT_NO_LAZY_FETCH")
            .and_then(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
    }

    #[test]
    fn only_commands_started_inside_a_guard_are_kept_local() {
        let outside = || {
            let mut command = Command::new("git");
            apply(&mut command);
            lazy_fetch_setting(&command)
        };
        assert_eq!(outside(), None);
        {
            let _outer = LocalOnly::begin();
            {
                let _inner = LocalOnly::begin();
                assert_eq!(outside().as_deref(), Some("1"));
            }
            assert_eq!(outside().as_deref(), Some("1"), "the outer guard holds");
            let other_thread = std::thread::spawn(outside).join().unwrap();
            assert_eq!(other_thread, None, "another thread is not kept local");
        }
        assert_eq!(outside(), None);
    }
}
