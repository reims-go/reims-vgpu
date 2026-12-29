//! Per-display state outliving a hot-unplug. Only SDL's thread touches the SDL window.
//! The per-display lock orders hook replacement and close with delivery. A callback must
//! return promptly and must not call the device.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use reims_vgpu_vulkan::core::sync::Mutex;

use super::{input::ReleaseShortcut, sdl, ui};
use crate::sdl::shell;
use crate::{NativeEvent, NativeHook, Window};

/// A validated exit chord, shared by the device's current and future windows.
#[derive(Clone)]
pub struct ExitShortcut(pub(crate) Arc<ReleaseShortcut>);

impl ExitShortcut {
    /// The same spelling as the launcher's release shortcut.
    pub fn parse(text: &str) -> Option<Self> {
        ReleaseShortcut::parse(text).map(|shortcut| Self(Arc::new(shortcut)))
    }
}

#[derive(Default)]
struct State {
    id: Option<u64>,
    handle: Option<(u32, usize)>,
    /// The first frame, only while no hook has consumed it.
    pending_frame: Option<(u32, u32)>,
    hook: Option<NativeHook>,
    shortcut: Option<ExitShortcut>,
}

/// One display's native window, if open, and persistent controls.
#[derive(Default)]
pub struct NativeDisplay {
    state: Mutex<State>,
    // Even while awaiting the first frame. A reset advances to a new even value,
    // so a presentation crossing the reset cannot consume the new first frame.
    epoch: AtomicU64,
}

impl std::fmt::Debug for NativeDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeDisplay")
            .field("handle", &self.handle())
            .finish()
    }
}

impl NativeDisplay {
    /// Bind a newly constructed window before attach. A late close cannot clear its successor.
    pub fn bind(self: &Arc<Self>, window: &Window) {
        if window.native.set(Arc::clone(self)).is_ok() {
            let mut state = self.state.lock();
            state.id = Some(window.id());
            state.handle = None;
        }
    }

    /// Install or clear the observer. Report what already happened before registration.
    pub fn observe(&self, display: u32, hook: Option<NativeHook>) {
        let mut state = self.state.lock();
        state.hook = hook;
        if let Some(hook) = state.hook.clone() {
            if let Some((kind, handle)) = state.handle {
                hook(display, NativeEvent::Created(kind, handle));
            }
            if let Some((width, height)) = state.pending_frame.take() {
                hook(display, NativeEvent::FirstFrame(width, height));
            }
        }
    }

    /// Borrow the native handle until unplug or close.
    pub fn handle(&self) -> Option<(u32, usize)> {
        self.state.lock().handle
    }

    /// Queue desktop fullscreen on the SDL thread for this window only.
    pub fn fullscreen(&self, enabled: bool) -> bool {
        let Some(id) = self.state.lock().id else {
            return false;
        };
        ui::post(move || {
            shell::with_shell(id, |shell| {
                if !shell.closed {
                    sdl::set_full_screen(shell, enabled);
                }
            });
        });
        true
    }

    /// Set the shortcut for this display, including any window opened later.
    pub fn set_shortcut(&self, shortcut: ExitShortcut) {
        let id = {
            let mut state = self.state.lock();
            state.shortcut = Some(shortcut.clone());
            state.id
        };
        if let Some(id) = id {
            ui::post(move || {
                shell::with_shell(id, |shell| shell.input.set_exit_shortcut(shortcut.0));
            });
        }
    }

    pub(crate) fn opened(
        &self,
        window: &Window,
        handle: Option<(u32, usize)>,
    ) -> Option<ExitShortcut> {
        let mut state = self.state.lock();
        if state.id != Some(window.id()) {
            return None;
        }
        state.handle = handle;
        if let (Some(hook), Some((kind, handle))) = (&state.hook, handle) {
            hook(window.port() as u32, NativeEvent::Created(kind, handle));
        }
        state.shortcut.clone()
    }

    pub(crate) fn closed(&self, id: u64) {
        let mut state = self.state.lock();
        if state.id == Some(id) {
            state.handle = None;
            state.id = None;
        }
    }

    pub(crate) fn notify(&self, window: &Window, event: NativeEvent) {
        let state = self.state.lock();
        if state.id == Some(window.id())
            && let Some(hook) = &state.hook
        {
            hook(window.port() as u32, event);
        }
    }

    /// Rearm just this display for the next successful presentation.
    pub fn reset(&self) {
        let mut state = self.state.lock();
        state.pending_frame = None;
        self.epoch.store(
            (self.epoch.load(Ordering::Relaxed) | 1).wrapping_add(1),
            Ordering::Release,
        );
    }

    pub(super) fn pending(&self) -> Option<u64> {
        let epoch = self.epoch.load(Ordering::Acquire);
        (epoch & 1 == 0).then_some(epoch)
    }

    pub(super) fn presented(&self, window: &Window, epoch: u64, size: (u64, u64)) {
        let mut state = self.state.lock();
        if state.id != Some(window.id()) || self.pending() != Some(epoch) {
            return;
        }
        let (Ok(w), Ok(h)) = (u32::try_from(size.0), u32::try_from(size.1)) else {
            return;
        };
        self.epoch.store(epoch | 1, Ordering::Release);
        if let Some(hook) = &state.hook {
            hook(window.port() as u32, NativeEvent::FirstFrame(w, h));
        } else {
            state.pending_frame = Some((w, h));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_hooks_replay_open_and_rearm_only_after_reset() {
        let native = Arc::new(NativeDisplay::default());
        let window = Window::new(Default::default(), 2, "test".into());
        native.bind(&window);
        native.opened(&window, Some((1, 123)));
        let events = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&events);
        native.observe(
            2,
            Some(Arc::new(move |id, event| record.lock().push((id, event)))),
        );
        let first = native.pending().unwrap();
        native.presented(&window, first, (800, 600));
        native.presented(&window, first, (800, 600));
        native.notify(&window, NativeEvent::Fullscreen(true));
        native.notify(&window, NativeEvent::ExitHotkey);
        native.reset();
        native.presented(&window, first, (800, 600));
        native.presented(&window, native.pending().unwrap(), (900, 700));
        native.observe(2, None);
        let record = Arc::clone(&events);
        native.observe(
            2,
            Some(Arc::new(move |id, event| record.lock().push((id, event)))),
        );
        window.close();
        native.notify(&window, NativeEvent::ExitHotkey);
        assert_eq!(native.handle(), None);
        assert_eq!(
            *events.lock(),
            vec![
                (2, NativeEvent::Created(1, 123)),
                (2, NativeEvent::FirstFrame(800, 600)),
                (2, NativeEvent::Fullscreen(true)),
                (2, NativeEvent::ExitHotkey),
                (2, NativeEvent::FirstFrame(900, 700)),
                (2, NativeEvent::Created(1, 123)),
            ]
        );
    }
}
