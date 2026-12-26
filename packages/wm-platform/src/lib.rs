#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::missing_errors_doc)]
#![feature(iterator_try_collect)]

#[cfg(any(target_os = "windows", test))]
mod cloak_journal;
mod dispatcher;
mod display;
mod display_listener;
mod error;
mod event_loop;
mod grab_listener;
mod keybinding_listener;
mod models;
mod mouse_listener;
mod native_window;
mod platform_event;
mod platform_impl;
mod single_instance;
mod thread_bound;
mod window_listener;

#[cfg(feature = "test_utils")]
pub mod test_utils;

pub use dispatcher::*;
pub use display::*;
pub use display_listener::*;
pub use error::*;
pub use event_loop::*;
pub use grab_listener::*;
pub use keybinding_listener::*;
pub use models::*;
pub use mouse_listener::*;
pub use native_window::*;
pub use platform_event::*;
#[cfg(target_os = "windows")]
pub use platform_impl::{
  dwm_flush, has_custom_borders, has_tacky_borders,
  is_native_borders_active, restore_pre_hidden,
  restore_pre_hidden_opacity, set_current_thread_high_priority,
  take_pre_hidden, BorderManager, DwmProxyHandle, DwmProxyPool,
};
pub use single_instance::*;
pub use thread_bound::*;
pub use window_listener::*;

/// Starts journaling the windows cloaked by the WM to `path`, so that
/// [`recover_stranded_windows`] can restore them after a crash. No-op on
/// non-Windows platforms.
#[cfg_attr(
  not(target_os = "windows"),
  allow(clippy::needless_pass_by_value)
)]
pub fn enable_cloak_journal(path: std::path::PathBuf) {
  #[cfg(target_os = "windows")]
  platform_impl::cloak_guard::enable(path);
  #[cfg(not(target_os = "windows"))]
  let _ = path;
}

/// Returns `true` once Windows notifies the process that the user session
/// is ending (`WM_ENDSESSION`). Always `false` on non-Windows platforms.
#[must_use]
pub fn is_session_ending() -> bool {
  #[cfg(target_os = "windows")]
  {
    platform_impl::is_session_ending()
  }
  #[cfg(not(target_os = "windows"))]
  {
    false
  }
}

/// Clears the cloak journal (call on clean exit).
pub fn clear_cloak_journal() {
  #[cfg(target_os = "windows")]
  platform_impl::cloak_guard::clear();
}

/// Uncloaks the windows a crashed WM left cloaked (only those recorded in
/// the journal at `path`), then clears the journal. Returns how many
/// windows were restored.
#[must_use]
pub fn recover_stranded_windows(path: &std::path::Path) -> usize {
  #[cfg(target_os = "windows")]
  {
    platform_impl::cloak_guard::recover(path)
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = path;
    0
  }
}

/// Stops Windows from creating "ghost" windows for this process.
///
/// Proxy overlay windows live on a thread that does not continuously pump
/// a Win32 message queue, so Windows can otherwise substitute hit-testable
/// "Not Responding" ghost windows that swallow desktop mouse input.
///
/// Call once before any window is created. No-op on non-Windows platforms.
pub fn disable_window_ghosting() {
  #[cfg(target_os = "windows")]
  unsafe {
    // SAFETY: No preconditions and no failure mode; affects only this
    // process.
    windows::Win32::UI::WindowsAndMessaging::DisableProcessWindowsGhosting(
    );
  }
}

// TODO: Avoid exposing `windows` crate types in the public API.
#[cfg(target_os = "windows")]
pub use windows::Win32::UI::WindowsAndMessaging::{
  SET_WINDOW_POS_FLAGS, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
  SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOOWNERZORDER,
  SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER, WINDOW_EX_STYLE,
  WINDOW_STYLE, WS_CAPTION, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE,
  WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX,
};
