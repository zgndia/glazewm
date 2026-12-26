use anyhow::Context;
use tracing::info;
use wm_common::{
  TilingDirection, TilingLayout, WindowRuleEvent, WindowState, WmEvent,
};
use wm_platform::{NativeWindow, Rect, RectDelta};

use crate::{
  commands::{
    container::{
      attach_container, set_focused_descendant, set_tiling_direction,
    },
    window::run_window_rules,
  },
  models::{
    Container, Monitor, NativeWindowProperties, NonTilingWindow,
    TilingWindow, WindowContainer,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn manage_window(
  native_window: NativeWindow,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let Some(native_properties) =
    check_is_manageable(&native_window).unwrap_or(None)
  else {
    // Only restore a pre-hidden window if it is actually visible; early
    // events (e.g. `EVENT_SYSTEM_FOREGROUND` while `WS_VISIBLE` is unset
    // or the window is still cloaked) must not strip the pre-hide before
    // `EVENT_OBJECT_SHOW` arrives.
    #[cfg(target_os = "windows")]
    if native_window.is_visible().unwrap_or(false) {
      wm_platform::restore_pre_hidden(native_window.id());
    }
    return Ok(());
  };

  #[cfg(target_os = "windows")]
  let native_window_id = native_window.id();

  // Create the window instance. This may fail if the window handle has
  // already been destroyed.
  let window = match create_window(
    native_window,
    native_properties,
    target_parent,
    state,
    config,
  ) {
    Ok(window) => window,
    Err(err) => {
      #[cfg(target_os = "windows")]
      wm_platform::restore_pre_hidden(native_window_id);
      tracing::warn!("{err:?}");
      return Ok(());
    }
  };

  // Set the newly added window as focus descendant. This means the window
  // rules will be run as if the window is focused.
  set_focused_descendant(&window.clone().into(), None);

  // Window might be detached if `ignore` command has been invoked.
  let updated_window = run_window_rules(
    window.clone(),
    &WindowRuleEvent::Manage,
    state,
    config,
  )?;

  if let Some(window) = updated_window {
    info!("New window managed: {window}");

    state.emit_event(WmEvent::WindowManaged {
      managed_window: window.to_dto()?,
    });

    // OS focus should be set to the newly added window in case it's not
    // already focused.
    state.pending_sync.queue_focus_change();

    // Normally, a `PlatformEvent::WindowFocused` event is what triggers
    // focus effects and workspace reordering to be applied. However, when
    // a window is first launched, this event can come before the
    // window is managed, and so we need to force an update here.
    state.pending_sync.queue_focused_effect_update();
    state.pending_sync.queue_workspace_to_reorder(
      window.workspace().context("No workspace.")?,
    );

    // Sibling containers need to be redrawn if the window is tiling.
    if window.state() == WindowState::Tiling {
      let workspace = window.workspace().context("No workspace.")?;
      let layout_changed =
        crate::commands::container::enforce_size_limits(&workspace, state)
          .unwrap_or(false);
      let parent = window.parent().context("No parent.")?;
      #[cfg(target_os = "windows")]
      {
        let verify_delay = std::time::Duration::from_millis(350);
        for sibling in parent
          .tiling_children()
          .filter_map(|child| child.as_window_container().ok())
        {
          state
            .animations
            .schedule_move_finished(sibling.native().id(), verify_delay);
        }
      }
      if layout_changed {
        state
          .pending_sync
          .queue_containers_to_redraw(workspace.tiling_children());
      } else {
        state.pending_sync.queue_container_to_redraw(parent);
      }
    } else {
      state.pending_sync.queue_container_to_redraw(window);
    }
  } else {
    #[cfg(target_os = "windows")]
    wm_platform::restore_pre_hidden(native_window_id);
  }

  Ok(())
}

/// Returns `true` for ZeFork/Zebar widget bar windows (even if their
/// title is still empty on first show or the user's legacy config only
/// ignores `zebar`), while still letting Settings UI windows through to
/// user window rules.
fn is_companion_bar_window(process_name: &str, title: &str) -> bool {
  (process_name.eq_ignore_ascii_case("zefork")
    || process_name.eq_ignore_ascii_case("zebar"))
    && !title.eq_ignore_ascii_case("ZeFork Settings")
    && !title.eq_ignore_ascii_case("Zebar Settings")
}

/// Returns `true` for transient browser transition windows that must
/// never be managed or focused (e.g. Gecko's
/// `MozillaTransitionWindowClass` fade overlay used when Firefox/Zen
/// toggles HTML5 fullscreen).
#[cfg(target_os = "windows")]
pub(crate) fn is_browser_transition_window(class_name: &str) -> bool {
  class_name == "MozillaTransitionWindowClass"
}

/// Checks if a window is manageable and retrieves its native properties.
///
/// Returns `Ok(Some(properties))` if the window is manageable and its
/// properties were retrieved successfully.
fn check_is_manageable(
  native_window: &NativeWindow,
) -> anyhow::Result<Option<NativeWindowProperties>> {
  if !native_window.is_visible()? {
    return Ok(None);
  }

  #[cfg(target_os = "windows")]
  {
    use wm_platform::NativeWindowWindowsExt;

    if native_window.is_out_of_reach() {
      tracing::debug!(
        "Skipping out-of-reach elevated/UIAccess window: {:?}",
        native_window.id()
      );
      return Ok(None);
    }
  }

  #[cfg(target_os = "macos")]
  {
    use wm_platform::NativeWindowExtMacOs;

    let is_standard_window = native_window.role()? == "AXWindow"
      && native_window.subrole()? == "AXStandardWindow";

    if !is_standard_window {
      return Ok(None);
    }
  }

  // Ensure window has a valid process name, title, etc.
  let native_properties = NativeWindowProperties::try_from(native_window)?;

  if is_companion_bar_window(
    &native_properties.process_name,
    &native_properties.title,
  ) {
    return Ok(None);
  }

  #[cfg(target_os = "windows")]
  if is_browser_transition_window(&native_properties.class_name) {
    return Ok(None);
  }

  #[cfg(target_os = "windows")]
  {
    use wm_platform::{
      NativeWindowWindowsExt, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW,
    };

    // Never manage windows embedded into another window (e.g. tabbing
    // apps).
    if !native_window.is_top_level() {
      tracing::debug!("Skipping embedded window: {native_properties:?}");
      return Ok(None);
    }

    // TODO: Temporary fix for managing Flow Launcher until a force manage
    // command is added.
    let is_flow_launcher = native_properties.process_name
      == "Flow.Launcher"
      && native_properties.title == "Flow.Launcher";

    if !is_flow_launcher {
      // Ensure window is top-level (i.e. not a child window). Ignore
      // windows that cannot be focused or if they're unavailable in
      // task switcher (alt+tab menu).
      if native_window.has_window_style(WS_CHILD)
        || native_window
          .has_window_style_ex(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
      {
        return Ok(None);
      }

      // Some applications spawn top-level windows for menus that
      // should be ignored. This includes the autocomplete popup in
      // Notepad++ and title bar menu in Keepass. Although not
      // foolproof, these can typically be identified by having an
      // owner window and no title bar.
      if native_window.has_owner_window()
        && !native_window.has_window_style(WS_CAPTION)
      {
        return Ok(None);
      }
    }
  }

  Ok(Some(native_properties))
}

fn create_window(
  native_window: NativeWindow,
  native_properties: NativeWindowProperties,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let nearest_monitor = state
    .nearest_monitor(&native_window)
    .context("No nearest monitor.")?;

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No nearest workspace.")?;

  let gaps_config = config.value.gaps.clone();
  let window_state = window_state_to_create(
    &native_window,
    &native_properties,
    &nearest_monitor,
    config,
  )?;

  // Attach the new window as the first child of the target parent (if
  // provided), otherwise, add as a sibling of the focused container.
  let (target_parent, target_index) = match target_parent {
    Some(parent) => (parent, 0),
    None => insertion_target(&window_state, state, config)?,
  };

  let target_workspace =
    target_parent.workspace().context("No target workspace.")?;

  let prefers_centered = config
    .value
    .window_behavior
    .state_defaults
    .floating
    .centered;

  // Calculate where window should be placed when floating is enabled. Use
  // the original width/height of the window and optionally position it in
  // the center of the workspace.
  let is_same_workspace = nearest_workspace.id() == target_workspace.id();
  let floating_placement = {
    let placement = if !is_same_workspace || prefers_centered {
      native_properties
        .frame
        .translate_to_center(&target_workspace.to_rect()?)
    } else {
      native_properties.frame.clone()
    };

    // Clamp the window size to be within the workspace's outer gaps. 10px
    // is arbitrary - helps differentiate from tiling windows.
    let max_workspace_rect = target_workspace.max_workspace_rect()?;
    placement.clamp_size(
      max_workspace_rect.width() - 10,
      max_workspace_rect.height() - 10,
    )
  };

  // Window has no border delta unless it's later changed via the
  // `adjust_borders` command.
  let border_delta = RectDelta::zero();

  let window_container: WindowContainer = match window_state {
    WindowState::Tiling => TilingWindow::new(
      None,
      native_window,
      native_properties,
      None,
      border_delta,
      floating_placement,
      false,
      gaps_config,
      Vec::new(),
      None,
    )
    .into(),
    _ => NonTilingWindow::new(
      None,
      native_window,
      native_properties,
      window_state,
      None,
      border_delta,
      None,
      floating_placement,
      !prefers_centered,
      Vec::new(),
      None,
    )
    .into(),
  };

  // Flag newly managed windows so first sync pops and fades them in at
  // their target tile with a settle guard instead of gliding from their
  // OS spawn position.
  window_container.set_has_pending_initial_placement(true);

  attach_container(
    &window_container.clone().into(),
    &target_parent,
    Some(target_index),
  )?;

  // The OS might spawn the window on a different monitor to the target
  // parent, so adjustments might need to be made because of DPI.
  if nearest_monitor
    .has_dpi_difference(&window_container.clone().into())?
  {
    window_container.set_has_pending_dpi_adjustment(true);
  }

  Ok(window_container)
}

/// Gets the initial state for a window based on its native state.
///
/// Note that maximized windows are initialized as tiling.
fn window_state_to_create(
  // LINT: `native_window` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  native_window: &NativeWindow,
  native_properties: &NativeWindowProperties,
  nearest_monitor: &Monitor,
  config: &UserConfig,
) -> anyhow::Result<WindowState> {
  if native_properties.is_minimized {
    return Ok(WindowState::Minimized);
  }

  #[cfg(target_os = "windows")]
  if !native_properties.is_maximized
    && nearest_monitor.to_rect().is_ok_and(|monitor_rect| {
      crate::commands::general::is_native_borderless_fullscreen(
        native_window,
        &monitor_rect,
      )
    })
  {
    return Ok(WindowState::Fullscreen(
      wm_common::FullscreenStateConfig {
        maximized: false,
        ..config
          .value
          .window_behavior
          .state_defaults
          .fullscreen
          .clone()
      },
    ));
  }

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No workspace.")?;

  // Only initialize as fullscreen if the window *exceeds* the workspace
  // bounds (due to the 1px inset).
  //
  // For example, with 0px outer gaps and a window that covers the entire
  // workspace, it would still not be initialized as fullscreen. The window
  // needs to be within the workspace's outer gaps by at least 1px on each
  // side.
  if !native_properties.is_maximized
    && native_properties
      .frame
      .inset(1)
      .contains_rect(&nearest_workspace.max_workspace_rect()?)
  {
    return Ok(WindowState::Fullscreen(
      config
        .value
        .window_behavior
        .state_defaults
        .fullscreen
        .clone(),
    ));
  }

  // Initialize windows that can't be resized as floating.
  if !native_properties.is_resizable {
    return Ok(WindowState::Floating(
      config.value.window_behavior.state_defaults.floating.clone(),
    ));
  }

  Ok(WindowState::default_from_config(&config.value))
}

/// Returns the dwindle split direction for a container rect: horizontal
/// (split right) when wide or square, vertical (split down) when tall.
fn dwindle_direction_for_rect(rect: &Rect) -> TilingDirection {
  if rect.width() >= rect.height() {
    TilingDirection::Horizontal
  } else {
    TilingDirection::Vertical
  }
}

/// Gets where to insert a new window in the container tree.
///
/// Rules:
/// - For non-tiling windows: Always append to the workspace.
/// - For tiling windows:
///   1. Try to insert after the focused tiling window if one exists.
///   2. If a non-tiling window is focused, try to insert after the first
///      tiling window found.
///   3. If no tiling windows exist, append to the workspace.
///
/// When `window_behavior.dwindle` is enabled and the sibling lives in a
/// `Tiles` container, the tiling direction is updated synchronously before
/// returning so rapid launches always alternate right -> down.
///
/// Returns tuple of (parent container, insertion index).
fn insertion_target(
  window_state: &WindowState,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<(Container, usize)> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // For tiling windows, try to find a suitable tiling window to insert
  // next to.
  if *window_state == WindowState::Tiling {
    let sibling = match focused_container {
      Container::TilingWindow(_) => Some(focused_container),
      _ => focused_workspace
        .descendant_focus_order()
        .find(Container::is_tiling_window),
    };

    if let Some(sibling) = sibling {
      if config.value.window_behavior.dwindle {
        if let Some(parent) = sibling.direction_container() {
          if parent.tiling_layout() == TilingLayout::Tiles {
            let desired = dwindle_direction_for_rect(&sibling.to_rect()?);
            if parent.tiling_direction() != desired {
              set_tiling_direction(
                sibling.clone(),
                state,
                config,
                &desired,
              )?;
            }
          }
        }
      }

      return Ok((
        sibling.parent().context("No parent.")?,
        sibling.index() + 1,
      ));
    }
  }

  // Default to appending to workspace.
  Ok((
    focused_workspace.clone().into(),
    focused_workspace.child_count(),
  ))
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::{TilingDirection, TilingLayout, WindowState};
  use wm_platform::{Dispatcher, Rect};

  use super::{dwindle_direction_for_rect, insertion_target};
  use crate::{
    commands::container::{attach_container, set_focused_descendant},
    models::{Monitor, TilingWindow, Workspace},
    traits::{CommonGetters, TilingDirectionGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  fn test_config(dwindle: bool) -> UserConfig {
    let temp = std::env::temp_dir().join(format!(
      "glazewm-test-dwindle-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    let mut config = UserConfig::new(Some(temp.clone())).expect("config");
    let _ = std::fs::remove_file(temp);
    config.value.window_behavior.dwindle = dwindle;
    config
  }

  fn mock_state_with_workspace(
  ) -> (WmState, Monitor, Workspace, TilingWindow) {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);

    let first = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![first.clone().into()])
      .call();
    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    state
      .root_container
      .borrow_children_mut()
      .push_back(monitor.clone().into());
    *monitor.borrow_parent_mut() =
      Some(state.root_container.clone().into());
    state
      .root_container
      .borrow_child_focus_order_mut()
      .push_back(monitor.id());
    set_focused_descendant(&first.clone().into(), None);

    (state, monitor, workspace, first)
  }

  #[test]
  fn dwindle_direction_picks_horizontal_when_wide_and_vertical_when_tall()
  {
    assert_eq!(
      dwindle_direction_for_rect(&Rect::from_xy(0, 0, 1892, 1012)),
      TilingDirection::Horizontal
    );
    assert_eq!(
      dwindle_direction_for_rect(&Rect::from_xy(0, 0, 800, 800)),
      TilingDirection::Horizontal
    );
    assert_eq!(
      dwindle_direction_for_rect(&Rect::from_xy(0, 0, 940, 1012)),
      TilingDirection::Vertical
    );
  }

  #[test]
  fn insertion_target_dwindle_alternates_right_then_down_synchronously() {
    let config = test_config(true);
    let (mut state, _monitor, workspace, w1) = mock_state_with_workspace();

    let mut windows = vec![w1];
    for _ in 0..4 {
      let (parent, index) =
        insertion_target(&WindowState::Tiling, &mut state, &config)
          .expect("insertion target");
      let next = TilingWindow::mock().call();
      attach_container(&next.clone().into(), &parent, Some(index))
        .expect("attach");
      set_focused_descendant(&next.clone().into(), None);
      windows.push(next);
    }

    // Expected spiral: H[W1, V[W2, H[W3, V[W4, W5]]]]
    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
    let ws_children = workspace.children();
    assert_eq!(ws_children.len(), 2);
    assert_eq!(ws_children[0].id(), windows[0].id());

    let s1 = ws_children[1].as_split().expect("V split");
    assert_eq!(s1.tiling_direction(), TilingDirection::Vertical);
    let s1_children = s1.children();
    assert_eq!(s1_children.len(), 2);
    assert_eq!(s1_children[0].id(), windows[1].id());

    let s2 = s1_children[1].as_split().expect("H split");
    assert_eq!(s2.tiling_direction(), TilingDirection::Horizontal);
    let s2_children = s2.children();
    assert_eq!(s2_children.len(), 2);
    assert_eq!(s2_children[0].id(), windows[2].id());

    let s3 = s2_children[1].as_split().expect("V split");
    assert_eq!(s3.tiling_direction(), TilingDirection::Vertical);
    let s3_children = s3.children();
    assert_eq!(s3_children.len(), 2);
    assert_eq!(s3_children[0].id(), windows[3].id());
    assert_eq!(s3_children[1].id(), windows[4].id());
  }

  #[test]
  fn insertion_target_keeps_flat_layout_when_dwindle_off_or_accordion() {
    let flat_config = test_config(false);
    let (mut state, _monitor, workspace, _w1) =
      mock_state_with_workspace();
    for _ in 0..2 {
      let (parent, index) =
        insertion_target(&WindowState::Tiling, &mut state, &flat_config)
          .expect("insertion target");
      let next = TilingWindow::mock().call();
      attach_container(&next.clone().into(), &parent, Some(index))
        .expect("attach");
      set_focused_descendant(&next.clone().into(), None);
    }
    assert_eq!(workspace.children().len(), 3);
    assert!(workspace.children().iter().all(|c| !c.is_split()));

    let dwindle_config = test_config(true);
    let (mut acc_state, _m, acc_ws, _w1) = mock_state_with_workspace();
    acc_ws.set_tiling_layout(TilingLayout::Accordion);
    for _ in 0..2 {
      let (parent, index) = insertion_target(
        &WindowState::Tiling,
        &mut acc_state,
        &dwindle_config,
      )
      .expect("insertion target");
      let next = TilingWindow::mock().call();
      attach_container(&next.clone().into(), &parent, Some(index))
        .expect("attach");
      set_focused_descendant(&next.clone().into(), None);
    }
    assert_eq!(acc_ws.children().len(), 3);
    assert!(acc_ws.children().iter().all(|c| !c.is_split()));
  }

  #[test]
  fn companion_bar_window_detection_ignores_bars_only() {
    assert!(super::is_companion_bar_window(
      "zefork",
      "ZeFork - glzr-io.starter / with-glazewm"
    ));
    assert!(super::is_companion_bar_window("ZeFork", ""));
    assert!(super::is_companion_bar_window("zebar", ""));
    assert!(!super::is_companion_bar_window("zefork", "ZeFork Settings"));
    assert!(!super::is_companion_bar_window("zebar", "Zebar Settings"));
    assert!(!super::is_companion_bar_window(
      "WindowsTerminal",
      "PowerShell"
    ));
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn browser_transition_window_detection_matches_gecko_overlay_only() {
    assert!(super::is_browser_transition_window(
      "MozillaTransitionWindowClass"
    ));
    assert!(!super::is_browser_transition_window("MozillaWindowClass"));
    assert!(!super::is_browser_transition_window("Chrome_WidgetWin_1"));
  }
}
