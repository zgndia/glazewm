#[cfg(target_os = "windows")]
use std::time::Duration;

use anyhow::Context;
use wm_common::{
  try_warn, ActiveDrag, ActiveDragOperation, DisplayState,
  FloatingStateConfig, FullscreenStateConfig, HideMethod, WindowState,
};
#[cfg(target_os = "macos")]
use wm_platform::{LengthValue, MouseButton};
use wm_platform::{NativeWindow, Rect, RectDelta};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindowWindowsExt, WS_CAPTION};

use crate::{
  animations::AnimationKind,
  commands::{
    container::{
      enforce_size_limits, flatten_split_container,
      move_container_within_tree,
    },
    window::update_window_state,
  },
  events::handle_window_moved_or_resized_end,
  models::{Monitor, NonTilingWindow, WindowContainer},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

#[allow(clippy::too_many_lines)]
pub fn handle_window_moved_or_resized(
  native_window: &NativeWindow,
  // LINT: `is_interactive_start` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  is_interactive_start: bool,
  // LINT: `is_interactive_end` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  is_interactive_end: bool,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    // Ignore events caused by the window's own move animation before
    // querying DWM frame bounds or cloning `NativeWindowProperties`. Its
    // in-between frames would otherwise be mistaken for the window being
    // moved by the user or the app (e.g. a fullscreen window that's still
    // growing would be restored from fullscreen). A window that got
    // maximized or restored meanwhile wasn't moved by the animation, so
    // the animation is stopped and the event handled.
    let mut anim_checked_is_maximized = None;
    if !is_interactive_start
      && window.active_drag().is_none()
      && state
        .animations
        .is_animating(window.native().id(), AnimationKind::Move)
    {
      let old_is_maximized = window.native_properties().is_maximized;
      let is_maximized = try_warn!(window.native().is_maximized());
      let is_already_fullscreen =
        matches!(window.state(), WindowState::Fullscreen(_));
      let nearest_monitor = state.nearest_monitor(&window.native());
      #[cfg(target_os = "windows")]
      let became_borderless_fs = !is_already_fullscreen
        && nearest_monitor
          .as_ref()
          .and_then(|m| m.to_rect().ok())
          .is_some_and(|mr| {
            crate::commands::general::is_native_borderless_fullscreen(
              &window.native(),
              &mr,
            )
          });
      #[cfg(not(target_os = "windows"))]
      let became_borderless_fs = false;
      let became_fs = old_is_maximized == is_maximized && {
        if is_already_fullscreen {
          false
        } else if became_borderless_fs {
          true
        } else {
          let frame = window.native().frame().ok();
          let workspace_rect = nearest_monitor
            .as_ref()
            .and_then(Monitor::displayed_workspace)
            .and_then(|ws| ws.max_workspace_rect().ok());
          should_cancel_move_for_fullscreen(
            is_already_fullscreen,
            became_borderless_fs,
            frame.as_ref(),
            &window.border_delta(),
            workspace_rect.as_ref(),
          )
        }
      };
      if old_is_maximized == is_maximized && !became_fs {
        return Ok(());
      }

      state
        .animations
        .cancel(window.native().id(), AnimationKind::Move);
      anim_checked_is_maximized = Some((old_is_maximized, is_maximized));
    }

    let old_frame_position = window.native_properties().frame;
    let frame_position = try_warn!(window.native().frame());

    window.update_native_properties(|properties| {
      properties.frame = frame_position.clone();
    });

    // Handle windows that are actively being dragged.
    if !state.is_paused && window.active_drag().is_some() {
      let is_drag_end = {
        // On Windows, the drag operation has ended when
        // `is_interactive_end` is `true`. This corresponds to a
        // `EVENT_SYSTEM_MOVESIZEEND` event, which is unavailable on macOS.
        #[cfg(target_os = "windows")]
        {
          is_interactive_end
        }
        // On macOS, the drag operation has ended when the mouse button is
        // no longer down. This is a fallback mechanism since for macOS,
        // `is_interactive_end` is always `false`. The `MouseEvent` handler
        // also catches `MouseButtonUp` events, but this provides
        // additional safety.
        // TODO: Can probably remove this check and rely 100% on the mouse
        // event handler.
        #[cfg(target_os = "macos")]
        {
          !state.dispatcher.is_mouse_down(&MouseButton::Left)
        }
      };

      if is_drag_end {
        return handle_window_moved_or_resized_end(&window, state, config);
      }

      return update_drag_state(&window, &frame_position, state, config);
    }

    let (old_is_maximized, is_maximized) =
      if let Some(pair) = anim_checked_is_maximized {
        pair
      } else {
        (
          window.native_properties().is_maximized,
          try_warn!(window.native().is_maximized()),
        )
      };

    // Ignore duplicate move/resize events. Window position changes can
    // trigger multiple events. For example, restoring from maximized can
    // trigger as many as 4 identical events on Windows.
    if old_frame_position == frame_position
      && old_is_maximized == is_maximized
      && !is_interactive_start
    {
      return Ok(());
    }

    window.update_native_properties(|properties| {
      properties.is_maximized = is_maximized;
    });

    // If the window is not maximized, update its cached shadow borders.
    // Maximized windows temporarily have 0 shadow borders, in which case
    // we should use its previous value for redraws.
    #[cfg(target_os = "windows")]
    let shadow_borders_changed = {
      let old_shadow_borders = window.native_properties().shadow_borders;
      let shadow_borders = try_warn!(window.native().shadow_borders());
      if !is_maximized {
        window.update_native_properties(|properties| {
          properties.shadow_borders = shadow_borders.clone();
        });
      }
      !is_maximized
        && !shadow_borders_equal(&shadow_borders, &old_shadow_borders)
    };
    #[cfg(not(target_os = "windows"))]
    let shadow_borders_changed = false;

    let is_minimized = try_warn!(window.native().is_minimized());

    // Ignore events for minimized windows. Let them be handled by the
    // `PlatformEvent::WindowMinimized` event handler instead.
    if is_minimized {
      return Ok(());
    }

    // Detect whether the window is starting to be interactively moved or
    // resized by the user (e.g. via the window's drag handles).
    let is_drag_start = !state.is_paused && {
      #[cfg(target_os = "windows")]
      {
        // Drag events can be valid for all window states apart from
        // minimized.
        is_interactive_start
          && !matches!(window.state(), WindowState::Minimized)
      }
      #[cfg(target_os = "macos")]
      {
        // Drag events are never valid for minimized or maximized windows.
        let is_valid_state = !matches!(
          window.state(),
          WindowState::Fullscreen(FullscreenStateConfig {
            maximized: true,
            ..
          }) | WindowState::Minimized
        );

        let is_dragging_other_window =
          state.windows().iter().any(|w| w.active_drag().is_some());

        let is_left_click =
          state.dispatcher.is_mouse_down(&MouseButton::Left);

        // Only consider the window to be dragging if:
        //  1. The window is not minimized or maximized.
        //  2. No other window is being dragged.
        //  3. Left-click is down.
        //  4. The cursor is within 40px margin around the window's frame.
        if is_valid_state && !is_dragging_other_window && is_left_click {
          // The window frame can lag behind the cursor when moving or
          // resizing quickly, so allow for a bit of leeway.
          let frame_to_check = frame_position.apply_delta(
            &RectDelta::new(
              LengthValue::from_px(40),
              LengthValue::from_px(40),
              LengthValue::from_px(40),
              LengthValue::from_px(40),
            ),
            None,
          );

          // TODO: Might be more robust to also check if the window under
          // the cursor (i.e. via `dispatcher.window_from_point`) is not a
          // different window.
          let cursor_position = state.dispatcher.cursor_position()?;
          frame_to_check.contains_point(&cursor_position)
        } else {
          false
        }
      }
    };

    if is_drag_start {
      tracing::info!("Window started dragging: {window}");

      // Stop sliding the window so that it follows the user's drag.
      state
        .animations
        .cancel(window.native().id(), AnimationKind::Move);

      window.set_active_drag(Some(ActiveDrag {
        operation: None,
        is_from_floating: matches!(
          window.state(),
          WindowState::Floating(_)
        ),
        #[cfg(target_os = "windows")]
        initial_position: old_frame_position.clone(),
        // The updated frame position is used here instead of the initial
        // frame position due to a quirk on macOS. When we resize an
        // AXUIElement to a value outside the allowed min/max width &
        // height, macOS doesn't actually apply that size. However, it
        // still reports the value we attempted to set until a subsequent
        // `WindowEvent::MovedOrResized` event.
        #[cfg(target_os = "macos")]
        initial_position: frame_position.clone(),
      }));

      #[cfg(target_os = "windows")]
      update_drag_state(&window, &frame_position, state, config)?;

      return Ok(());
    }

    let nearest_monitor = state
      .nearest_monitor(&window.native())
      .context("No nearest monitor.")?;

    // For `HideMethod::PlaceInCorner`, hiding/showing is implemented by
    // repositioning the window. Since the OS won't emit real
    // shown/hidden events in this mode, update `DisplayState` based on
    // whether the window has been moved to the monitor's bottom corner.
    if config.value.general.hide_method == HideMethod::PlaceInCorner {
      let is_in_corner = is_in_corner(
        &frame_position,
        &nearest_monitor.native_properties().working_area,
      );

      // TODO: Consider redrawing if hidden and should be shown, or if
      // shown and should be hidden.
      // TODO: It can be valid for a floating window to be in the corner,
      // in which case, it currently doesn't get updated to
      // `DisplayState::Shown`.
      let display_state = match (window.display_state(), is_in_corner) {
        (DisplayState::Hiding, true) => DisplayState::Hidden,
        (DisplayState::Showing, false) => DisplayState::Shown,
        _ => window.display_state(),
      };

      if display_state != window.display_state() {
        window.set_display_state(display_state);
        return Ok(());
      }
    }

    let should_fullscreen = {
      let workspace = nearest_monitor
        .displayed_workspace()
        .context("No workspace.")?;

      let should_fullscreen = window.should_fullscreen(&workspace)?;

      match window.state() {
        // Override the fullscreen check for when an app self-exits
        // fullscreen (e.g. Chrome via F11) and restores its window to
        // a position that exactly covers the workspace rect.
        WindowState::Fullscreen(fullscreen)
          if !fullscreen.maximized && should_fullscreen =>
        {
          let workspace_rect = workspace.max_workspace_rect()?;

          let old_frame = old_frame_position
            .apply_delta(&window.border_delta().inverse(), None);
          let new_frame = frame_position
            .apply_delta(&window.border_delta().inverse(), None);

          let old_exceeded =
            old_frame.inset(1).contains_rect(&workspace_rect);
          let new_exceeds =
            new_frame.inset(1).contains_rect(&workspace_rect);

          // The window should no longer be fullscreen if the old frame
          // exceeded the workspace bounds (app was in OS fullscreen), but
          // the new frame no longer does. Configs with 0px outer gaps
          // always use the `should_fullscreen` check, since the old frame
          // will never exceed the workspace bounds.
          if old_exceeded && !new_exceeds {
            false
          } else {
            should_fullscreen
          }
        }
        _ => should_fullscreen,
      }
    };

    // Handle a window being maximized or entering fullscreen.
    if is_maximized || should_fullscreen {
      let is_same_state = is_maximized
        && matches!(
          window.state(),
          WindowState::Fullscreen(FullscreenStateConfig {
            maximized: true,
            ..
          })
        )
        || should_fullscreen
          && matches!(
            window.state(),
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized: false,
              ..
            })
          );

      // Ignore if there's no state change.
      if is_same_state {
        return Ok(());
      }

      let fullscreen_state = if let WindowState::Fullscreen(
        fullscreen_state,
      ) = window.state()
      {
        fullscreen_state
      } else {
        config
          .value
          .window_behavior
          .state_defaults
          .fullscreen
          .clone()
      };

      let window = update_window_state(
        window.clone(),
        WindowState::Fullscreen(FullscreenStateConfig {
          maximized: is_maximized,
          ..fullscreen_state
        }),
        state,
        config,
      )?;

      if is_maximized {
        // Dequeue the window from redraw if it's maximized, since the
        // window is already in the correct state.
        state
          .pending_sync
          .dequeue_container_from_redraw(window.clone());
      }

      // TODO: Handle a fullscreen window being moved from one monitor to
      // another.

      return Ok(());
    }

    match window.state() {
      WindowState::Fullscreen(_) => {
        // Window is no longer maximized/fullscreen and should be restored.
        tracing::info!("Restoring window from fullscreen: {window}");

        update_window_state(
          window.clone(),
          window.toggled_state(window.state(), config),
          state,
          config,
        )?;
      }
      WindowState::Floating(_) => {
        if let WindowContainer::NonTilingWindow(window) = window {
          update_floating_window_position(
            &window,
            frame_position,
            &nearest_monitor,
            state,
          )?;
        }
      }
      WindowState::Tiling
        if window.display_state() == DisplayState::Shown =>
      {
        #[cfg(target_os = "windows")]
        let should_observe = {
          let is_valid = window.native().is_valid();
          let is_borderless_fs = is_valid
            && nearest_monitor.to_rect().is_ok_and(|mr| {
              crate::commands::general::is_native_borderless_fullscreen(
                &window.native(),
                &mr,
              )
            });
          can_observe_tiling_size_limits(
            is_valid,
            !is_valid || window.native().has_window_style(WS_CAPTION),
            !is_valid || window.native().is_resizable().unwrap_or(true),
            shadow_borders_changed,
            is_borderless_fs,
          )
        };
        #[cfg(not(target_os = "windows"))]
        let should_observe = can_observe_tiling_size_limits(
          false,
          true,
          true,
          shadow_borders_changed,
          false,
        );
        if should_observe {
          #[cfg(target_os = "windows")]
          reconcile_tiling_window(&window, &frame_position, state);
          #[cfg(not(target_os = "windows"))]
          observe_tiling_size_limits(&window, &frame_position, state);
        }
      }
      WindowState::Tiling | WindowState::Minimized => {}
    }
  }

  Ok(())
}

#[cfg(target_os = "windows")]
fn shadow_borders_equal(a: &RectDelta, b: &RectDelta) -> bool {
  a.left.to_px(0, None) == b.left.to_px(0, None)
    && a.top.to_px(0, None) == b.top.to_px(0, None)
    && a.right.to_px(0, None) == b.right.to_px(0, None)
    && a.bottom.to_px(0, None) == b.bottom.to_px(0, None)
}

fn should_cancel_move_for_fullscreen(
  is_already_fullscreen: bool,
  became_borderless_fs: bool,
  frame: Option<&Rect>,
  border_delta: &RectDelta,
  workspace_rect: Option<&Rect>,
) -> bool {
  if is_already_fullscreen {
    return false;
  }

  if became_borderless_fs {
    return true;
  }

  frame.zip(workspace_rect).is_some_and(|(frame, ws_rect)| {
    frame
      .apply_delta(&border_delta.inverse(), None)
      .inset(1)
      .contains_rect(ws_rect)
  })
}

#[allow(clippy::fn_params_excessive_bools)]
fn can_observe_tiling_size_limits(
  is_valid_native: bool,
  has_caption: bool,
  is_resizable: bool,
  shadow_borders_changed: bool,
  is_borderless_fs: bool,
) -> bool {
  if shadow_borders_changed || is_borderless_fs {
    return false;
  }

  if is_valid_native && (!has_caption || !is_resizable) {
    return false;
  }

  true
}

#[cfg(target_os = "windows")]
fn is_native_window_observable(window: &WindowContainer) -> bool {
  if !window.native().is_valid() {
    return true;
  }

  let is_borderless_fs = window
    .monitor()
    .and_then(|m| m.to_rect().ok())
    .is_some_and(|mr| {
      crate::commands::general::is_native_borderless_fullscreen(
        &window.native(),
        &mr,
      )
    });
  can_observe_tiling_size_limits(
    true,
    window.native().has_window_style(WS_CAPTION),
    window.native().is_resizable().unwrap_or(true),
    false,
    is_borderless_fs,
  )
}

#[cfg(target_os = "windows")]
pub(crate) const MAX_RECONCILE_RETRIES: u8 = 2;
#[cfg(target_os = "windows")]
pub(crate) const RECONCILE_WINDOW: Duration = Duration::from_secs(2);
#[cfg(target_os = "windows")]
pub(crate) const RECONCILE_VERIFY_DELAY: Duration =
  Duration::from_millis(150);

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReconcileAction {
  Matched,
  SnapBack,
  ObserveLimits,
  GiveUp,
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn frame_matches_rect(actual: &Rect, expected: &Rect) -> bool {
  const TOLERANCE_PX: i32 = 4;
  (actual.left - expected.left).abs() <= TOLERANCE_PX
    && (actual.top - expected.top).abs() <= TOLERANCE_PX
    && (actual.right - expected.right).abs() <= TOLERANCE_PX
    && (actual.bottom - expected.bottom).abs() <= TOLERANCE_PX
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn decide_tiling_reconcile(
  actual: &Rect,
  expected: &Rect,
  attempts: u8,
) -> ReconcileAction {
  const MAX_RETRIES: u8 = 2;
  const TOLERANCE_PX: i32 = 4;

  if frame_matches_rect(actual, expected) {
    return ReconcileAction::Matched;
  }

  let pos_drifted = (actual.x() - expected.x()).abs() > TOLERANCE_PX
    || (actual.y() - expected.y()).abs() > TOLERANCE_PX;

  if attempts < MAX_RETRIES && (pos_drifted || attempts == 0) {
    return ReconcileAction::SnapBack;
  }

  if pos_drifted {
    ReconcileAction::GiveUp
  } else {
    ReconcileAction::ObserveLimits
  }
}

/// Verifies a tiled window's OS frame against its expected layout rect:
/// snaps drifted windows back before blaming min/max size limits.
#[cfg(target_os = "windows")]
pub(crate) fn reconcile_tiling_window(
  window: &WindowContainer,
  frame_position: &Rect,
  state: &mut WmState,
) -> bool {
  if !window.native().is_valid()
    || !window.native().has_window_style(WS_CAPTION)
    || !window.native().is_resizable().unwrap_or(true)
    || window
      .monitor()
      .and_then(|m| m.to_rect().ok())
      .is_some_and(|mr| {
        crate::commands::general::is_native_borderless_fullscreen(
          &window.native(),
          &mr,
        )
      })
  {
    return false;
  }

  let Ok(expected) = window.to_rect() else {
    return false;
  };
  let now = std::time::Instant::now();
  let window_id = window.native().id();
  let attempts = state
    .reconcile_attempts
    .get(&window_id)
    .filter(|(_, ts)| {
      now.saturating_duration_since(*ts) <= RECONCILE_WINDOW
    })
    .map_or(0, |(count, _)| *count);

  match decide_tiling_reconcile(frame_position, &expected, attempts) {
    ReconcileAction::Matched => {
      state.reconcile_attempts.remove(&window_id);
      false
    }
    ReconcileAction::SnapBack => {
      debug_assert!(attempts < MAX_RECONCILE_RETRIES);
      state
        .reconcile_attempts
        .insert(window_id, (attempts + 1, now));
      state
        .pending_sync
        .queue_container_to_redraw(window.clone())
        .queue_suppress_animations();
      state
        .animations
        .schedule_move_finished(window_id, RECONCILE_VERIFY_DELAY);
      true
    }
    ReconcileAction::ObserveLimits => {
      observe_tiling_size_limits(window, frame_position, state)
    }
    ReconcileAction::GiveUp => false,
  }
}

/// Compares `frame_position` against `window`'s expected tiled rect,
/// updating observed min/max size constraints, running
/// `enforce_size_limits`, and queueing redraws when a constraint changes.
///
/// Returns `true` if any observed constraint changed.
pub fn observe_tiling_size_limits(
  window: &WindowContainer,
  frame_position: &Rect,
  state: &mut WmState,
) -> bool {
  if window.state() != WindowState::Tiling
    || window.display_state() != DisplayState::Shown
  {
    return false;
  }

  #[cfg(target_os = "windows")]
  if !is_native_window_observable(window) {
    return false;
  }

  let Ok(expected) = window.to_rect() else {
    return false;
  };
  let props = window.native_properties();
  let next_min_w = if (frame_position.x() - expected.x()).abs() <= 4 {
    update_observed_min_size(
      frame_position.width(),
      expected.width(),
      props.min_tiling_width,
    )
  } else {
    MinSizeUpdate::Unchanged
  };
  let next_min_h = if (frame_position.y() - expected.y()).abs() <= 4 {
    update_observed_min_size(
      frame_position.height(),
      expected.height(),
      props.min_tiling_height,
    )
  } else {
    MinSizeUpdate::Unchanged
  };

  let next_max_w = if (frame_position.x() - expected.x()).abs() <= 4 {
    update_observed_max_size(
      frame_position.width(),
      expected.width(),
      props.max_tiling_width,
    )
  } else {
    MinSizeUpdate::Unchanged
  };
  let next_max_h = if (frame_position.y() - expected.y()).abs() <= 4 {
    update_observed_max_size(
      frame_position.height(),
      expected.height(),
      props.max_tiling_height,
    )
  } else {
    MinSizeUpdate::Unchanged
  };

  if next_min_w == MinSizeUpdate::Unchanged
    && next_min_h == MinSizeUpdate::Unchanged
    && next_max_w == MinSizeUpdate::Unchanged
    && next_max_h == MinSizeUpdate::Unchanged
  {
    return false;
  }

  window.update_native_properties(|p| {
    apply_limit_pair(
      &mut p.min_tiling_width,
      &mut p.max_tiling_width,
      next_min_w,
      next_max_w,
    );
    apply_limit_pair(
      &mut p.min_tiling_height,
      &mut p.max_tiling_height,
      next_min_h,
      next_max_h,
    );
  });

  if let Some(workspace) = window.workspace() {
    let before_rects: Vec<_> = workspace
      .tiling_children()
      .map(|child| (child.id(), child.to_rect().ok()))
      .collect();
    let layout_changed =
      enforce_size_limits(&workspace, state).unwrap_or(false);
    let after_rects: Vec<_> = workspace
      .tiling_children()
      .map(|child| (child.id(), child.to_rect().ok()))
      .collect();
    if layout_changed || after_rects != before_rects {
      state
        .pending_sync
        .queue_containers_to_redraw(workspace.tiling_children());
    }
    if layout_changed {
      state.pending_sync.queue_workspace_to_reorder(workspace);
    }
  }

  true
}

fn apply_limit_pair(
  min_slot: &mut Option<i32>,
  max_slot: &mut Option<i32>,
  next_min: MinSizeUpdate,
  next_max: MinSizeUpdate,
) {
  match next_min {
    MinSizeUpdate::Set(v) => {
      *min_slot = Some(v);
      if max_slot.is_some_and(|mx| mx < v) {
        *max_slot = None;
      }
    }
    MinSizeUpdate::Clear => *min_slot = None,
    MinSizeUpdate::Unchanged => {}
  }
  match next_max {
    MinSizeUpdate::Set(v) => {
      *max_slot = Some(v);
      if min_slot.is_some_and(|mn| mn > v) {
        *min_slot = None;
      }
    }
    MinSizeUpdate::Clear => *max_slot = None,
    MinSizeUpdate::Unchanged => {}
  }
}

// TODO: Move to shared location. `handle_window_moved_or_resized_end.rs`
// also uses this.
pub fn update_floating_window_position(
  window: &NonTilingWindow,
  frame_position: Rect,
  nearest_monitor: &Monitor,
  state: &mut WmState,
) -> anyhow::Result<()> {
  tracing::info!(
    "Updating floating window position: {}",
    window.as_window_container()?
  );

  // Update state with the new location of the floating window.
  window.set_floating_placement(frame_position);
  window.set_has_custom_floating_placement(true);

  let monitor = window.monitor().context("No monitor.")?;

  // Update the window's workspace if it goes out of bounds of its
  // current workspace.
  if monitor.id() != nearest_monitor.id() {
    let updated_workspace = nearest_monitor
      .displayed_workspace()
      .context("Failed to get workspace of nearest monitor.")?;

    tracing::info!(
      "Floating window moved to new workspace: {updated_workspace}",
    );

    window.set_insertion_target(None);

    move_container_within_tree(
      &window.clone().into(),
      &updated_workspace.clone().into(),
      updated_workspace.child_count(),
      state,
    )?;
  }

  Ok(())
}

/// Updates the window operation based on changes in frame position.
///
/// This function determines whether a window is being moved or resized and
/// updates its operation state accordingly. If the window is being moved,
/// it's set to floating mode.
fn update_drag_state(
  window: &WindowContainer,
  frame_position: &Rect,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(active_drag) = window.active_drag() else {
    return Ok(());
  };

  // Ignore if the window position has not changed yet.
  if *frame_position == active_drag.initial_position {
    return Ok(());
  }

  // Determine the drag operation if not already set.
  let is_move = if let Some(operation) = active_drag.operation {
    matches!(operation, ActiveDragOperation::Move)
  } else {
    let is_move = *frame_position != active_drag.initial_position
      && frame_position.height() == active_drag.initial_position.height()
      && frame_position.width() == active_drag.initial_position.width();

    let operation = if is_move {
      ActiveDragOperation::Move
    } else {
      ActiveDragOperation::Resize
    };

    window.set_active_drag(Some(ActiveDrag {
      operation: Some(operation),
      ..active_drag.clone()
    }));

    is_move
  };

  // Transition window to be floating while it's being dragged, but only
  // after it has been moved at least 10px from its initial position. The
  // 10px threshold is to account for small movements that may be
  // accidental.
  if is_move && !matches!(window.state(), WindowState::Floating(_)) {
    let move_distance = frame_position
      .center_point()
      .distance_between(&active_drag.initial_position.center_point());

    // Dragging operations on a maximized window can only occur on Windows.
    // The OS immediately restores it while it's being dragged, so we need
    // to update state accordingly without a redraw.
    let is_maximized = matches!(
      window.state(),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: true,
        ..
      })
    );

    if move_distance >= 10.0 || is_maximized {
      let parent = window.parent().context("No parent")?;

      let is_fullscreen =
        matches!(window.state(), WindowState::Fullscreen(_))
          && !is_maximized;

      let window = update_window_state(
        window.clone(),
        WindowState::Floating(FloatingStateConfig {
          centered: false,
          ..config.value.window_behavior.state_defaults.floating
        }),
        state,
        config,
      )?;

      // `update_window_state` automatically adds the window for redraw,
      // which we don't want in this case. However, for fullscreen windows,
      // we do actually want it to be resized initially so that it's
      // easier to move around while dragging.
      if !is_fullscreen {
        state
          .pending_sync
          .dequeue_container_from_redraw(window.clone());
      }

      // Flatten the parent split container if it only contains the window.
      // TODO: Consider doing this to `move_container_within_tree`, so that
      // the behavior is consistent.
      if let Some(split_parent) = parent.as_split() {
        if split_parent.child_count() == 1 {
          flatten_split_container(split_parent.clone())?;

          // Hacky fix to redraw siblings after flattening. The parent is
          // queued for redraw from the state change, which gets detached
          // on flatten.
          // TODO: Change `queue_containers_to_redraw` to iterate over its
          // descendant windows and store those instead.
          state
            .pending_sync
            .queue_containers_to_redraw(window.tiling_siblings());
        }
      }
    }
  }

  Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MinSizeUpdate {
  Unchanged,
  Set(i32),
  Clear,
}

/// Updates an observed window minimum dimension when an app refuses to
/// shrink to its expected tiled size (e.g. `WM_GETMINMAXINFO`), returning
/// `MinSizeUpdate::Unchanged` when the constraint does not change so
/// callers avoid redundant redraw loops.
fn update_observed_min_size(
  observed: i32,
  expected: i32,
  current_min: Option<i32>,
) -> MinSizeUpdate {
  const TOLERANCE_PX: i32 = 4;

  if expected > 0 && observed > expected + TOLERANCE_PX {
    if current_min.is_none_or(|m| (m - observed).abs() > 2) {
      return MinSizeUpdate::Set(observed);
    }
    return MinSizeUpdate::Unchanged;
  }

  if let Some(m) = current_min {
    if observed < m - 2 {
      return if observed <= expected + 2 {
        MinSizeUpdate::Clear
      } else {
        MinSizeUpdate::Set(observed)
      };
    }
  }

  MinSizeUpdate::Unchanged
}

/// Updates an observed window maximum dimension when an app refuses to
/// expand to its expected tiled size, returning `MinSizeUpdate::Unchanged`
/// when unchanged so callers avoid redundant redraw loops.
fn update_observed_max_size(
  observed: i32,
  expected: i32,
  current_max: Option<i32>,
) -> MinSizeUpdate {
  const TOLERANCE_PX: i32 = 4;

  if expected > 0 && observed > 0 && observed < expected - TOLERANCE_PX {
    if current_max.is_none_or(|mx| (mx - observed).abs() > 2) {
      return MinSizeUpdate::Set(observed);
    }
    return MinSizeUpdate::Unchanged;
  }

  if let Some(mx) = current_max {
    if observed > mx + 2 {
      return if observed >= expected - 2 {
        MinSizeUpdate::Clear
      } else {
        MinSizeUpdate::Set(observed)
      };
    }
  }

  MinSizeUpdate::Unchanged
}

/// Gets whether the window is in the corner of the monitor.
fn is_in_corner(window_frame: &Rect, monitor_rect: &Rect) -> bool {
  // Visible portion of the window used when positioning windows in the
  // monitor's corner. See `platform_sync` for how hidden windows are
  // positioned.
  const VISIBLE_SLIVER_PX: i32 = 1;

  // Allow 1px of leeway.
  let is_left_corner =
    (window_frame.right - VISIBLE_SLIVER_PX - monitor_rect.left).abs()
      <= 1;

  // Allow 1px of leeway.
  let is_right_corner =
    (window_frame.x() + VISIBLE_SLIVER_PX - monitor_rect.right).abs() <= 1;

  // On macOS, the window's title bar is prevented from being positioned
  // outside of monitor's working area, so we need to allow ~55px of
  // vertical leeway. Title bar height varies, but can be up to 52px.
  // TODO: See if possible to make this dynamic based on the window's title
  // bar height.
  let is_bottom_of_monitor =
    (window_frame.y() - monitor_rect.bottom).abs() <= 55;

  (is_left_corner || is_right_corner) && is_bottom_of_monitor
}

#[cfg(test)]
mod tests {
  use wm_platform::Rect;

  use super::is_in_corner;

  #[test]
  fn matches_corner_positions() {
    let monitor = Rect::from_xy(0, 0, 1920, 1080);

    let frame_in_right_corner = Rect::from_xy(1919, 1050, 600, 600);
    assert!(is_in_corner(&frame_in_right_corner, &monitor));

    let frame_in_left_corner = Rect::from_xy(-599, 1050, 600, 600);
    assert!(is_in_corner(&frame_in_left_corner, &monitor));
  }

  #[test]
  fn does_not_match_non_corner_positions() {
    let monitor = Rect::from_xy(0, 0, 1920, 1080);
    let frame = Rect::from_xy(100, 100, 800, 600);

    assert!(!is_in_corner(&frame, &monitor));
  }

  #[test]
  fn records_updates_and_clears_observed_min_size() {
    use super::MinSizeUpdate;
    assert_eq!(
      super::update_observed_min_size(800, 620, None),
      MinSizeUpdate::Set(800)
    );
    assert_eq!(
      super::update_observed_min_size(800, 620, Some(800)),
      MinSizeUpdate::Unchanged
    );
    assert_eq!(
      super::update_observed_min_size(801, 620, Some(800)),
      MinSizeUpdate::Unchanged
    );
    assert_eq!(
      super::update_observed_min_size(700, 620, Some(800)),
      MinSizeUpdate::Set(700)
    );
    assert_eq!(
      super::update_observed_min_size(620, 620, Some(800)),
      MinSizeUpdate::Clear
    );
    assert_eq!(
      super::update_observed_min_size(622, 620, None),
      MinSizeUpdate::Unchanged
    );
  }

  #[test]
  fn records_updates_and_clears_observed_max_size() {
    use super::MinSizeUpdate;
    assert_eq!(
      super::update_observed_max_size(500, 900, None),
      MinSizeUpdate::Set(500)
    );
    assert_eq!(
      super::update_observed_max_size(500, 900, Some(500)),
      MinSizeUpdate::Unchanged
    );
    assert_eq!(
      super::update_observed_max_size(450, 900, Some(500)),
      MinSizeUpdate::Set(450)
    );
    assert_eq!(
      super::update_observed_max_size(600, 900, Some(500)),
      MinSizeUpdate::Set(600)
    );
    assert_eq!(
      super::update_observed_max_size(900, 900, Some(500)),
      MinSizeUpdate::Clear
    );
    assert_eq!(
      super::update_observed_max_size(898, 900, None),
      MinSizeUpdate::Unchanged
    );
  }

  #[test]
  fn observe_tiling_size_limits_flips_layout_when_both_siblings_clamp() {
    use tokio::sync::mpsc;
    use wm_common::{GapsConfig, TilingDirection};
    use wm_platform::Dispatcher;

    use crate::{
      commands::container::attach_container,
      models::{Monitor, TilingWindow, WindowContainer, Workspace},
      traits::{PositionGetters, TilingDirectionGetters},
      wm_state::WmState,
    };

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);

    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .gaps_config(GapsConfig::default())
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .expect("attach monitor");

    let a_rect = a.to_rect().expect("a rect");
    let a_clamped =
      Rect::from_xy(a_rect.x(), a_rect.y(), 900, a_rect.height());

    let a_wc: WindowContainer = a.into();
    let b_wc: WindowContainer = b.into();
    assert!(super::observe_tiling_size_limits(
      &a_wc, &a_clamped, &mut state
    ));
    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
    let b_after_redist = b_wc.to_rect().expect("b redistributed rect");
    let b_clamped_after = Rect::from_xy(
      b_after_redist.x(),
      b_after_redist.y(),
      900,
      b_after_redist.height(),
    );
    assert!(super::observe_tiling_size_limits(
      &b_wc,
      &b_clamped_after,
      &mut state
    ));
    assert_eq!(workspace.tiling_direction(), TilingDirection::Vertical);
    assert!(!state.pending_sync.containers_to_redraw().is_empty());
  }

  #[test]
  fn can_observe_tiling_size_limits_rejects_fullscreen_transitions() {
    assert!(super::can_observe_tiling_size_limits(
      true, true, true, false, false
    ));
    // Mock windows (`is_valid_native == false`) remain observable.
    assert!(super::can_observe_tiling_size_limits(
      false, false, false, false, false
    ));
    assert!(!super::can_observe_tiling_size_limits(
      true, false, true, false, false
    ));
    assert!(!super::can_observe_tiling_size_limits(
      true, true, false, false, false
    ));
    assert!(!super::can_observe_tiling_size_limits(
      true, true, true, true, false
    ));
    assert!(!super::can_observe_tiling_size_limits(
      true, true, true, false, true
    ));
  }

  #[test]
  fn observe_tiling_size_limits_skips_redraw_for_solo_window() {
    use tokio::sync::mpsc;
    use wm_common::{GapsConfig, TilingDirection};
    use wm_platform::Dispatcher;

    use crate::{
      commands::container::attach_container,
      models::{Monitor, TilingWindow, WindowContainer, Workspace},
      traits::PositionGetters,
      wm_state::WmState,
    };

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);

    let solo = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .gaps_config(GapsConfig::default())
      .tiling_containers(vec![solo.clone().into()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![workspace]).call();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .expect("attach monitor");

    let rect = solo.to_rect().expect("solo rect");
    // Simulate a +7px height jump from losing invisible shadow borders.
    let jumped =
      Rect::from_xy(rect.x(), rect.y(), rect.width(), rect.height() + 7);
    let solo_wc: WindowContainer = solo.into();
    assert!(super::observe_tiling_size_limits(
      &solo_wc, &jumped, &mut state
    ));
    assert!(state.pending_sync.containers_to_redraw().is_empty());
  }

  #[test]
  fn should_cancel_move_for_fullscreen_handles_frame_and_borderless() {
    use wm_platform::RectDelta;

    let ws_rect = Rect::from_xy(14, 54, 1892, 1012);
    let fs_frame = Rect::from_xy(0, 0, 1920, 1080);
    let tiled_frame = Rect::from_xy(14, 54, 940, 1012);
    let border_delta = RectDelta::zero();

    assert!(super::should_cancel_move_for_fullscreen(
      false,
      true,
      Some(&tiled_frame),
      &border_delta,
      Some(&ws_rect),
    ));
    assert!(super::should_cancel_move_for_fullscreen(
      false,
      false,
      Some(&fs_frame),
      &border_delta,
      Some(&ws_rect),
    ));
    assert!(!super::should_cancel_move_for_fullscreen(
      false,
      false,
      Some(&tiled_frame),
      &border_delta,
      Some(&ws_rect),
    ));
    assert!(!super::should_cancel_move_for_fullscreen(
      true,
      true,
      Some(&fs_frame),
      &border_delta,
      Some(&ws_rect),
    ));
  }

  #[test]
  fn decide_tiling_reconcile_snaps_back_before_observing_limits() {
    use super::{decide_tiling_reconcile, ReconcileAction};

    let expected = Rect::from_xy(14, 54, 940, 1012);
    let drifted = Rect::from_xy(200, 100, 940, 1012);
    let clamped = Rect::from_xy(14, 54, 1050, 1012);
    let near = Rect::from_xy(16, 55, 938, 1010);

    assert_eq!(
      decide_tiling_reconcile(&near, &expected, 0),
      ReconcileAction::Matched
    );
    assert_eq!(
      decide_tiling_reconcile(&clamped, &expected, 0),
      ReconcileAction::SnapBack
    );
    assert_eq!(
      decide_tiling_reconcile(&clamped, &expected, 1),
      ReconcileAction::ObserveLimits
    );
    assert_eq!(
      decide_tiling_reconcile(&drifted, &expected, 1),
      ReconcileAction::SnapBack
    );
    assert_eq!(
      decide_tiling_reconcile(&drifted, &expected, 2),
      ReconcileAction::GiveUp
    );
  }
}
