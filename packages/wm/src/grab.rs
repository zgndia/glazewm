//! Move-only window grab gestures (`general.grab_and_move`).
//!
//! Holding the configured modifier (default `lwin`) and left-dragging
//! anywhere on a managed window enters the standard interactive drag path
//! and re-tiles the window on drop. Pressing Escape restores the window to
//! where it started and drops it back into its original slot.

use std::collections::{HashMap, HashSet};

use wm_common::{
  ActiveDrag, ActiveDragOperation, DisplayState, WindowState,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{
  GrabEnd, GrabEvent, GrabListener, GrabSettings, NativeWindow, Rect,
  WindowId,
};

use crate::{
  animations::AnimationKind,
  commands::container::set_focused_descendant,
  events::{
    handle_window_moved_or_resized, handle_window_moved_or_resized_end_at,
  },
  models::WindowContainer,
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Returns the [`GrabSettings`] active under `config`, if enabled.
pub fn settings(config: &UserConfig) -> Option<GrabSettings> {
  let grab = &config.value.general.grab_and_move;

  grab.enabled.then_some(GrabSettings {
    modifier: grab.modifier,
  })
}

#[derive(Debug, Default)]
pub struct GrabState {
  grab: Option<Grab>,

  /// Whether each managed window belongs to a higher-privilege process
  /// that the WM cannot move, cached once per window.
  out_of_reach: HashMap<WindowId, bool>,

  /// Whether another window took the foreground during the active grab.
  is_focus_lost: bool,
}

#[derive(Debug)]
struct Grab {
  native: NativeWindow,

  /// The window's rect when the grab began (used on Escape cancel).
  start: Rect,
}

/// Handles `event` emitted by `listener`.
pub fn handle_grab_event(
  event: GrabEvent,
  listener: &GrabListener,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  match event {
    GrabEvent::Started { window } => {
      start(window, listener, state, config)
    }
    GrabEvent::Ended { window, end } => {
      let is_current = state
        .grab
        .grab
        .as_ref()
        .is_some_and(|grab| grab.native.id() == window.id());

      if !is_current {
        return Ok(());
      }

      finish(end, state, config)
    }
  }
}

/// Records that `native` took foreground focus, ending a grab of any other
/// window on the next [`sync_listener`].
pub fn note_focused(state: &mut WmState, native: &NativeWindow) {
  let is_other = state.grab.grab.as_ref().is_some_and(|grab| {
    grab.native.id() != native.id()
      && state
        .dispatcher
        .focused_window()
        .is_ok_and(|focused| focused.id() == native.id())
  });

  if is_other {
    state.grab.is_focus_lost = true;
  }
}

/// Updates the set of grabbable windows on `listener` and ends any active
/// gesture whose window can no longer be moved.
pub fn sync_listener(
  listener: &GrabListener,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if !listener.is_hooked() {
    if state.grab.grab.is_some() {
      return end_early(listener, state, config);
    }
    return Ok(());
  }

  if let Some(grab) = &state.grab.grab {
    let is_lost = state.is_paused
      || state.grab.is_focus_lost
      || state.window_from_native(&grab.native).is_none_or(|window| {
        matches!(
          window.state(),
          WindowState::Fullscreen(_) | WindowState::Minimized
        ) || window
          .workspace()
          .is_none_or(|workspace| !workspace.is_displayed())
      });

    if is_lost {
      end_early(listener, state, config)?;
    }

    return Ok(());
  }

  let windows = if state.is_paused {
    Vec::new()
  } else {
    state.windows()
  };

  let ids = windows
    .iter()
    .map(|window| window.native().id())
    .collect::<HashSet<_>>();
  state.grab.out_of_reach.retain(|id, _| ids.contains(id));

  let grabbable = windows
    .iter()
    .filter(|window| is_grabbable(window, state))
    .map(|window| window.native().id())
    .collect::<Vec<_>>();

  #[cfg(target_os = "windows")]
  {
    let out_of_reach = &mut state.grab.out_of_reach;
    listener.set_windows(grabbable.into_iter().filter(|id| {
      !*out_of_reach.entry(*id).or_insert_with(|| {
        NativeWindow::from_handle(id.0).is_out_of_reach()
      })
    }));
  }
  #[cfg(not(target_os = "windows"))]
  {
    listener.set_windows(grabbable);
  }

  Ok(())
}

/// Whether a left-drag with modifier held may grab `window`.
fn is_grabbable(window: &WindowContainer, _state: &WmState) -> bool {
  matches!(
    window.state(),
    WindowState::Tiling | WindowState::Floating(_)
  ) && window.display_state() == DisplayState::Shown
    && window
      .workspace()
      .is_some_and(|workspace| workspace.is_displayed())
}

fn start(
  native: NativeWindow,
  listener: &GrabListener,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let window = state
    .window_from_native(&native)
    .filter(|window| !state.is_paused && is_grabbable(window, state));

  let (Some(window), None) = (window, &state.grab.grab) else {
    listener.end_gesture();
    return Ok(());
  };

  tracing::info!("Window grabbed: {window}");

  let start = window.to_rect()?;

  state.animations.cancel(native.id(), AnimationKind::Move);

  if let Ok(frame) = native.frame() {
    window.update_native_properties(|properties| {
      properties.frame = frame;
    });
  }

  set_focused_descendant(&window.as_container(), None);
  state
    .pending_sync
    .queue_focus_change()
    .queue_suppress_animations();

  handle_window_moved_or_resized(&native, true, false, state, config)?;

  // Force the drag operation to Move and measure from the current frame so
  // a stale cached frame cannot mistake the grab for a resize.
  if let Some(window) = state.window_from_native(&native) {
    if let Some(drag) = window.active_drag() {
      window.set_active_drag(Some(ActiveDrag {
        operation: Some(ActiveDragOperation::Move),
        initial_position: window.native_properties().frame,
        ..drag
      }));
    }
  }

  state.grab.grab = Some(Grab { native, start });
  state.grab.is_focus_lost = false;

  Ok(())
}

fn finish(
  end: GrabEnd,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(grab) = state.grab.grab.take() else {
    return Ok(());
  };

  tracing::info!("Window grab ended: {end:?}");

  let Some(window) = state.window_from_native(&grab.native) else {
    return Ok(());
  };

  if end != GrabEnd::Cancelled && window.active_drag().is_some() {
    // Fast drags can end before `EVENT_OBJECT_LOCATIONCHANGE` arrives;
    // refresh the frame and cross the 10px float threshold before drop.
    handle_window_moved_or_resized(
      &grab.native,
      false,
      false,
      state,
      config,
    )?;
  } else {
    let frame = window.native().frame().ok();
    if let Some(frame) = frame {
      window.update_native_properties(|properties| {
        properties.frame = frame;
      });
    }
  }

  let Some(window) = state.window_from_native(&grab.native) else {
    return Ok(());
  };

  let drop_point =
    (end == GrabEnd::Cancelled).then(|| grab.start.center_point());

  handle_window_moved_or_resized_end_at(
    &window,
    drop_point.as_ref(),
    state,
    config,
  )
}

fn end_early(
  listener: &GrabListener,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  listener.end_gesture();
  finish(GrabEnd::Released, state, config)
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::{
    DisplayState, FullscreenStateConfig, ParsedConfig, WindowState,
  };
  use wm_platform::{Dispatcher, GrabModifier};

  use super::{is_grabbable, settings};
  use crate::{
    models::{Monitor, NonTilingWindow, TilingWindow, Workspace},
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  fn make_state() -> WmState {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    WmState::new(Dispatcher::mock(), event_tx, exit_tx)
  }

  #[test]
  fn settings_respects_enabled_and_modifier() {
    let mut parsed = ParsedConfig::default();
    let disabled = UserConfig::from_parsed_for_test(parsed.clone());
    assert_eq!(settings(&disabled), None);

    parsed.general.grab_and_move.enabled = true;
    parsed.general.grab_and_move.modifier = GrabModifier::Lwin;
    let enabled = UserConfig::from_parsed_for_test(parsed);
    assert_eq!(
      settings(&enabled).map(|s| s.modifier),
      Some(GrabModifier::Lwin)
    );
  }

  #[test]
  fn is_grabbable_rejects_invalid_states_and_hidden_windows() {
    let state = make_state();
    let tiling = TilingWindow::mock().call();
    let floating = NonTilingWindow::mock().call();
    let fullscreen = NonTilingWindow::mock()
      .state(WindowState::Fullscreen(FullscreenStateConfig::default()))
      .call();
    let minimized =
      NonTilingWindow::mock().state(WindowState::Minimized).call();

    let shown_ws = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![tiling.clone().into()])
      .non_tiling_windows(vec![
        floating.clone(),
        fullscreen.clone(),
        minimized.clone(),
      ])
      .call();
    let hidden_tiling = TilingWindow::mock().call();
    let hidden_ws = Workspace::mock()
      .name("2".to_string())
      .tiling_containers(vec![hidden_tiling.clone().into()])
      .call();

    let monitor = Monitor::mock()
      .workspaces(vec![shown_ws.clone(), hidden_ws.clone()])
      .call();
    monitor
      .borrow_child_focus_order_mut()
      .push_front(shown_ws.id());
    state
      .root_container
      .borrow_children_mut()
      .push_back(monitor.clone().into());
    *monitor.borrow_parent_mut() =
      Some(state.root_container.clone().into());

    assert!(shown_ws.is_displayed());
    assert!(!hidden_ws.is_displayed());

    let tiling_c = tiling.into();
    assert!(is_grabbable(&tiling_c, &state));
    tiling_c.set_display_state(DisplayState::Hidden);
    assert!(!is_grabbable(&tiling_c, &state));
    tiling_c.set_display_state(DisplayState::Shown);
    assert!(is_grabbable(&tiling_c, &state));

    assert!(is_grabbable(&floating.into(), &state));
    assert!(!is_grabbable(&fullscreen.into(), &state));
    assert!(!is_grabbable(&minimized.into(), &state));
    assert!(!is_grabbable(&hidden_tiling.into(), &state));
  }
}
