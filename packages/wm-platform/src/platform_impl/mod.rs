#[cfg(target_os = "windows")]
#[path = "windows/mod.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos/mod.rs"]
mod platform;

pub(crate) use platform::*;
#[cfg(target_os = "windows")]
pub use platform::{
  dwm_flush, has_custom_borders, has_tacky_borders,
  is_native_borders_active, is_session_ending, restore_pre_hidden,
  restore_pre_hidden_opacity, set_current_thread_high_priority,
  take_pre_hidden, BorderManager, DwmProxyHandle, DwmProxyPool,
};

#[cfg(all(not(target_os = "windows"), not(target_os = "macos"),))]
compile_error!("The platform you're compiling for is not supported.");
