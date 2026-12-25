//! Which Windows desktop a thread works on.
//!
//! The sign-in screen, the lock screen and administrator prompts are each on
//! a desktop of their own. Input, capture and the cursor all use the desktop
//! of the calling thread, so in the sign-in service's host those threads have
//! to move whenever Windows shows another one. An ordinary host stays on the
//! user's desktop and never needs any of this.

use crate::inject::InputInjector;
use protocol::input::InputEvent;

/// The desktop that has the input, as seen from one thread.
pub trait Desktop {
    /// Whether another desktop has the input now. `None` if it can't be told
    /// or this thread may not go there.
    fn changed(&mut self) -> Option<bool>;
    /// Move this thread to the one [`Desktop::changed`] found.
    fn switch(&mut self) -> bool;
}

/// Where a thread is after following the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    Same,
    Moved,
    /// Not on the desktop with the input.
    Lost,
}

/// Move this thread to the desktop with the input. `leave` runs before it
/// goes: a thread with windows can't move.
pub fn follow(desktop: &mut impl Desktop, leave: impl FnOnce()) -> Follow {
    match desktop.changed() {
        Some(false) => Follow::Same,
        Some(true) => {
            leave();
            if desktop.switch() { Follow::Moved } else { Follow::Lost }
        }
        None => Follow::Lost,
    }
}

/// An injector that follows the input desktop. What was held down on the
/// desktop it leaves is released on the next one, since the viewer's release
/// may never arrive or arrive while neither can be reached.
pub struct FollowingInjector<I, D> {
    // Dropped first, still on the desktop it worked on.
    injector: I,
    desktop: D,
    missed: bool,
}

impl<I: InputInjector, D: Desktop> FollowingInjector<I, D> {
    pub fn new(injector: I, desktop: D) -> Self { Self { injector, desktop, missed: false } }
}

impl<I: InputInjector, D: Desktop> InputInjector for FollowingInjector<I, D> {
    fn inject(&mut self, ev: &InputEvent, screen_w: u32, screen_h: u32) {
        let place = follow(&mut self.desktop, || self.injector.leave_desktop());
        if place == Follow::Lost {
            self.missed = true;
            return;
        }
        if place == Follow::Moved || self.missed { self.injector.release_all(); }
        self.missed = false;
        self.injector.inject(ev, screen_w, screen_h);
    }

    fn select_display(&mut self, display: Option<u32>) { self.injector.select_display(display); }
    fn release_all(&mut self) { self.injector.release_all(); }
}

#[cfg(windows)]
pub use platform::{follow_here, on_input_desktop, InputDesktop};

#[cfg(windows)]
mod platform {
    use super::{follow, Desktop, Follow};
    use std::cell::RefCell;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, HDESK, UOI_NAME,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;

    /// Every right to use a desktop but the one to switch to another.
    /// Injecting input needs journal playback and writing.
    const RIGHTS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0xff);

    /// The calling thread's place. Not for sending to other threads.
    pub struct InputDesktop {
        original: Option<HDESK>,
        /// The desktop this thread is on, which has to stay open meanwhile.
        current: Option<(HDESK, Vec<u16>)>,
        next: Option<(HDESK, Vec<u16>)>,
        warned: bool,
    }

    fn close(desktop: Option<(HDESK, Vec<u16>)>) {
        // SAFETY: the handle came from OpenInputDesktop, and no thread is on
        // it any more.
        if let Some((desktop, _)) = desktop { unsafe { let _ = CloseDesktop(desktop); } }
    }

    fn name(desktop: HDESK) -> Vec<u16> {
        let mut name = [0u16; 256];
        let mut bytes = 0;
        // SAFETY: the buffer and its size in bytes belong together.
        let read = unsafe { GetUserObjectInformationW(HANDLE(desktop.0), UOI_NAME, Some(name.as_mut_ptr().cast()), size_of_val(&name) as u32, Some(&mut bytes)) };
        if read.is_err() { return Vec::new(); }
        name.into_iter().take_while(|unit| *unit != 0).collect()
    }

    impl InputDesktop {
        pub fn new() -> Self {
            // SAFETY: no preconditions; this handle is not to be closed.
            let original = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok();
            Self { original, current: None, next: None, warned: false }
        }

        fn warn(&mut self, what: &str, error: &windows::core::Error) {
            if !std::mem::replace(&mut self.warned, true) { log::warn!("{what}: {error}"); }
        }
    }

    impl Default for InputDesktop {
        fn default() -> Self { Self::new() }
    }

    impl Desktop for InputDesktop {
        fn changed(&mut self) -> Option<bool> {
            // SAFETY: the handle is kept in `next` or closed.
            let desktop = match unsafe { OpenInputDesktop(Default::default(), false, RIGHTS) } {
                Ok(desktop) => desktop,
                Err(error) => {
                    self.warn("could not open the desktop Windows shows", &error);
                    return None;
                }
            };
            let next = Some((desktop, name(desktop)));
            if self.current.as_ref().map(|(_, name)| name) == next.as_ref().map(|(_, name)| name) {
                close(next);
                return Some(false);
            }
            close(std::mem::replace(&mut self.next, next));
            Some(true)
        }

        fn switch(&mut self) -> bool {
            let Some(next) = self.next.take() else { return false };
            // SAFETY: an open desktop of this process's window station.
            if let Err(error) = unsafe { SetThreadDesktop(next.0) } {
                close(Some(next));
                self.warn("could not move to the desktop Windows shows", &error);
                return false;
            }
            self.warned = false;
            close(self.current.replace(next));
            true
        }
    }

    impl Drop for InputDesktop {
        fn drop(&mut self) {
            close(self.next.take());
            if self.current.is_some() {
                // A desktop can't be closed while a thread is on it.
                // SAFETY: the thread's first desktop is still open.
                if let Some(original) = self.original { unsafe { let _ = SetThreadDesktop(original); } }
                close(self.current.take());
            }
        }
    }

    thread_local! {
        static HERE: RefCell<Option<InputDesktop>> = const { RefCell::new(None) };
    }

    /// Move the calling thread to the desktop with the input, in the sign-in
    /// service's host only. The thread must not own windows or hooks.
    pub fn follow_here() -> Follow {
        if !crate::windows_service::helper_active() { return Follow::Same; }
        HERE.with_borrow_mut(|desktop| follow(desktop.get_or_insert_with(InputDesktop::new), || {}))
    }

    /// Run `work` on a thread that is on the desktop with the input.
    pub fn on_input_desktop<T: Send>(work: impl FnOnce() -> T + Send) -> Option<T> {
        if !crate::windows_service::helper_active() { return Some(work()); }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                follow_here();
                work()
            }).join().ok()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    type Log = Rc<RefCell<Vec<&'static str>>>;

    struct Screen { answers: Vec<(Option<bool>, bool)>, now: (Option<bool>, bool) }
    impl Desktop for Screen {
        fn changed(&mut self) -> Option<bool> {
            self.now = self.answers.remove(0);
            self.now.0
        }
        fn switch(&mut self) -> bool { self.now.1 }
    }

    struct Injector(Log);
    impl InputInjector for Injector {
        fn inject(&mut self, _ev: &InputEvent, _w: u32, _h: u32) { self.0.borrow_mut().push("inject"); }
        fn leave_desktop(&mut self) { self.0.borrow_mut().push("leave"); }
        fn release_all(&mut self) { self.0.borrow_mut().push("release"); }
    }

    fn run(answers: &[(Option<bool>, bool)]) -> Vec<&'static str> {
        let log = Log::default();
        let screen = Screen { answers: answers.to_vec(), now: (None, false) };
        let mut injector = FollowingInjector::new(Injector(log.clone()), screen);
        for _ in answers { injector.inject(&InputEvent::MouseMove { x: 0, y: 0 }, 1, 1); }
        let events = log.borrow().clone();
        events
    }

    #[test]
    fn input_goes_to_the_desktop_windows_shows() {
        assert_eq!(run(&[(Some(false), true), (Some(false), true)]), ["inject", "inject"]);
        // What was held is let go before anything reaches the next desktop.
        assert_eq!(run(&[(Some(false), true), (Some(true), true), (Some(false), true)]), ["inject", "leave", "release", "inject", "inject"]);
    }

    #[test]
    fn input_for_a_desktop_out_of_reach_is_dropped_and_nothing_stays_held() {
        assert_eq!(run(&[(None, false), (None, false), (Some(false), true)]), ["release", "inject"]);
        assert_eq!(run(&[(Some(true), false), (Some(true), true)]), ["leave", "leave", "release", "inject"]);
    }
}
