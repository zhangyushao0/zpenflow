//! One Penflow GUI per user session.
//!
//! A second copy used to start a full service of its own: its startup
//! cleanup disabled the virtual display the first copy was streaming to,
//! and its `adb reverse` took the tablet's port forward away from it. The
//! user saw a session drop for no visible reason.
//!
//! [`acquire`] takes a named mutex for the session. A second launch instead
//! sets a named event; the running copy, waiting on it in [`listen`],
//! brings its window to the front, and the second launch exits.
//!
//! Elevation: the admin hand-off starts an elevated copy and then exits, so
//! the new copy waits a few seconds for the mutex instead of giving up at
//! once (an abandoned mutex counts as acquired). Both objects carry a DACL
//! for authenticated users and a medium integrity label, so a normal copy
//! can still find and signal an elevated one.

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_ACCESS_DENIED, HANDLE, HLOCAL, WAIT_ABANDONED, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, ReleaseMutex, SetEvent, WaitForSingleObject,
        EVENT_MODIFY_STATE, INFINITE,
    };

    /// Authenticated users: full access. Integrity: medium, no write-up
    /// for anything lower.
    const SDDL: PCWSTR = w!("D:(A;;GA;;;AU)S:(ML;;NW;;;ME)");

    pub struct Names {
        pub mutex: String,
        pub event: String,
    }

    impl Names {
        pub fn for_app(app: &str) -> Self {
            Names {
                mutex: format!("Local\\{app}.SingleInstance"),
                event: format!("Local\\{app}.Activate"),
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Security attributes built from [`SDDL`]; frees the descriptor on drop.
    struct Sa {
        sd: PSECURITY_DESCRIPTOR,
        attrs: SECURITY_ATTRIBUTES,
    }

    impl Sa {
        fn new() -> Option<Self> {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    SDDL,
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
            }
            .ok()?;
            Some(Sa {
                sd,
                attrs: SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd.0,
                    bInheritHandle: false.into(),
                },
            })
        }
        fn ptr(this: &Option<Self>) -> Option<*const SECURITY_ATTRIBUTES> {
            this.as_ref().map(|s| &s.attrs as *const _)
        }
    }

    impl Drop for Sa {
        fn drop(&mut self) {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.sd.0)));
            }
        }
    }

    /// Held for the life of the process.
    pub struct Guard {
        mutex: HANDLE,
        event: HANDLE,
    }

    // Plain kernel handles, used from the listener thread only for waiting.
    unsafe impl Send for Guard {}
    unsafe impl Sync for Guard {}

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                let _ = ReleaseMutex(self.mutex);
                let _ = CloseHandle(self.mutex);
                let _ = CloseHandle(self.event);
            }
        }
    }

    pub enum Outcome {
        /// We are the only instance.
        First(Guard),
        /// Another instance is running and was asked to show itself.
        AlreadyRunning,
    }

    pub fn acquire(names: &Names, wait: Duration) -> Outcome {
        let sa = Sa::new();
        let mname = wide(&names.mutex);
        let mutex = match unsafe { CreateMutexW(Sa::ptr(&sa), false, PCWSTR(mname.as_ptr())) } {
            Ok(h) => h,
            Err(e) => {
                // An instance with a stricter DACL (an older build, running
                // elevated) exists: it's there, we just can't touch it.
                if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    signal(names);
                    return Outcome::AlreadyRunning;
                }
                // Anything else: don't let a broken guard stop the app.
                eprintln!("[gui] single-instance mutex unavailable ({e}); continuing");
                return Outcome::First(Guard {
                    mutex: HANDLE::default(),
                    event: HANDLE::default(),
                });
            }
        };
        let got = |ms: u32| {
            let r = unsafe { WaitForSingleObject(mutex, ms) };
            r == WAIT_OBJECT_0 || r == WAIT_ABANDONED
        };
        // Taken: show the running copy's window right away, then give it
        // `wait` to exit in case it is handing over to us.
        let ms = wait.as_millis().min(u32::MAX as u128) as u32;
        if !got(0) {
            signal(names);
            if !got(ms) {
                unsafe {
                    let _ = CloseHandle(mutex);
                }
                return Outcome::AlreadyRunning;
            }
        }
        let ename = wide(&names.event);
        let event = unsafe { CreateEventW(Sa::ptr(&sa), false, false, PCWSTR(ename.as_ptr())) }
            .unwrap_or_default();
        Outcome::First(Guard { mutex, event })
    }

    /// Ask the running instance to show its window. Best effort.
    fn signal(names: &Names) {
        let ename = wide(&names.event);
        if let Ok(h) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(ename.as_ptr())) } {
            unsafe {
                let _ = SetEvent(h);
                let _ = CloseHandle(h);
            }
        }
    }

    /// Call `on_activate` every time another launch signals us. Runs on
    /// its own thread for the rest of the process.
    pub fn listen(guard: &'static Guard, on_activate: impl Fn() + Send + 'static) {
        if guard.event.is_invalid() {
            return;
        }
        let event = guard.event.0 as usize;
        std::thread::Builder::new()
            .name("single-instance".into())
            .spawn(move || loop {
                let r = unsafe { WaitForSingleObject(HANDLE(event as *mut _), INFINITE) };
                if r != WAIT_OBJECT_0 {
                    return;
                }
                on_activate();
            })
            .ok();
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::mpsc;

        fn app(tag: &str) -> String {
            format!("PenflowTest-{}-{tag}", std::process::id())
        }

        /// Hold the guard on another thread (mutexes are owned per thread)
        /// until told to let go.
        fn hold(n: Names) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (stop_tx, stop_rx) = mpsc::channel::<()>();
            let h = std::thread::spawn(move || {
                let g = match acquire(&n, Duration::ZERO) {
                    Outcome::First(g) => g,
                    Outcome::AlreadyRunning => panic!("first acquire failed"),
                };
                ready_tx.send(()).unwrap();
                stop_rx.recv().ok();
                drop(g);
            });
            ready_rx.recv().unwrap();
            (stop_tx, h)
        }

        #[test]
        fn second_instance_is_refused_while_first_runs() {
            let n = Names::for_app(&app("refuse"));
            let (stop, h) = hold(Names::for_app(&app("refuse")));
            assert!(matches!(
                acquire(&n, Duration::from_millis(50)),
                Outcome::AlreadyRunning
            ));
            stop.send(()).unwrap();
            h.join().unwrap();
        }

        #[test]
        fn waiting_launch_takes_over_when_first_exits() {
            // The admin hand-off: the old copy exits shortly after the new
            // one starts waiting.
            let n = Names::for_app(&app("handoff"));
            let (stop, h) = hold(Names::for_app(&app("handoff")));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                stop.send(()).unwrap();
            });
            assert!(matches!(
                acquire(&n, Duration::from_secs(5)),
                Outcome::First(_)
            ));
            h.join().unwrap();
        }

        #[test]
        fn second_launch_wakes_the_first() {
            let n = Names::for_app(&app("activate"));
            let guard: &'static Guard = match acquire(&n, Duration::ZERO) {
                Outcome::First(g) => Box::leak(Box::new(g)),
                Outcome::AlreadyRunning => panic!("first acquire failed"),
            };
            let (tx, rx) = mpsc::channel();
            listen(guard, move || {
                let _ = tx.send(());
            });
            // A second launch from another thread.
            let n2 = Names::for_app(&app("activate"));
            std::thread::spawn(move || acquire(&n2, Duration::ZERO))
                .join()
                .unwrap();
            rx.recv_timeout(Duration::from_secs(2))
                .expect("first instance was not woken");
        }
    }
}

#[cfg(windows)]
pub use imp::*;
