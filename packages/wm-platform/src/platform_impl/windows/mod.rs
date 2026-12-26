pub mod borders;
pub(crate) mod cloak_guard;
pub(crate) mod com;
mod display;
mod display_listener;
mod dwm_proxy;
mod event_loop;
mod grab_hook;
mod keyboard_hook;
mod mouse_listener;
mod native_window;
mod single_instance;
mod window_listener;

pub use borders::{is_native_borders_active, BorderManager};
pub(crate) use display::*;
pub(crate) use display_listener::*;
pub use dwm_proxy::*;
pub use event_loop::is_session_ending;
pub(crate) use event_loop::*;
pub(crate) use grab_hook::*;
pub(crate) use keyboard_hook::*;
pub(crate) use mouse_listener::*;
pub(crate) use native_window::*;
pub(crate) use single_instance::*;
pub(crate) use window_listener::*;
pub use window_listener::{
  restore_pre_hidden, restore_pre_hidden_opacity, take_pre_hidden,
};
