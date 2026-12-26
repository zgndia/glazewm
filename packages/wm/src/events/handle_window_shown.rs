use tracing::info;
use wm_common::{
  DisplayState, FullscreenStateConfig, HideMethod, WindowState,
};
use wm_platform::NativeWindow;

use crate::{
  commands::window::{manage_window, update_window_state},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_shown(
  native_window: NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(&native_window);

  if let Some(window) = found_window {
    info!("Window shown: {window}");

    // Update display state if window is already managed.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Showing
    {
      window.set_display_state(DisplayState::Shown);
    } else {
      let promoted = if !matches!(
        window.state(),
        WindowState::Fullscreen(_) | WindowState::Minimized
      ) && window.active_drag().is_none()
      {
        let frame = window.native().frame().ok();
        if let Some(frame) = frame {
          window.update_native_properties(|properties| {
            properties.frame = frame;
          });
        }
        let is_maximized = window.native().is_maximized().unwrap_or(false);
        let should_fullscreen = window.workspace().is_some_and(|ws| {
          window.should_fullscreen(&ws).unwrap_or(false)
        });
        if is_maximized || should_fullscreen {
          window.update_native_properties(|properties| {
            properties.is_maximized = is_maximized;
          });
          let updated = update_window_state(
            window.clone(),
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized: is_maximized,
              ..config
                .value
                .window_behavior
                .state_defaults
                .fullscreen
                .clone()
            }),
            state,
            config,
          )?;
          if is_maximized {
            state.pending_sync.dequeue_container_from_redraw(updated);
          }
          true
        } else {
          false
        }
      } else {
        false
      };

      if !promoted {
        state.pending_sync.queue_container_to_redraw(window);
      }
    }
  } else if !state.ignored_windows.contains(&native_window) {
    // If the window is not managed and not explicitly ignored, manage it.
    manage_window(native_window, None, state, config)?;
  }

  Ok(())
}
