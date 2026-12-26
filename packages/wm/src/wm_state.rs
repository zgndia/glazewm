use std::time::Instant;

use anyhow::Context;
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
use wm_common::{BindingModeConfig, HideCorner, WindowState, WmEvent};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{
  Direction, Dispatcher, Display, NativeWindow, Point, Rect,
};

use crate::{
  animations::{WindowAnimations, WorkspaceSlide},
  commands::{
    container::set_focused_descendant,
    general::platform_sync,
    monitor::{add_monitor, move_bounded_workspaces_to_new_monitor},
    window::{manage_window, unmanage_window},
  },
  models::{
    Container, Monitor, NativeMonitorProperties, RootContainer,
    WindowContainer, Workspace, WorkspaceTarget,
  },
  pending_sync::PendingSync,
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
};

#[allow(clippy::struct_excessive_bools)]
pub struct WmState {
  /// Root node of the container tree. Monitors are the children of the
  /// root node, followed by workspaces, then split containers/windows.
  pub root_container: RootContainer,

  pub dispatcher: Dispatcher,

  pub pending_sync: PendingSync,

  /// Name of the most recently focused workspace.
  ///
  /// Used for the `general.toggle_workspace_on_refocus` option on
  /// workspace focus.
  pub recent_workspace_name: Option<String>,

  /// The previously focused window that had focus effects applied.
  ///
  /// Used to efficiently update window effects by only removing focus
  /// effects from the previous window rather than all windows when focus
  /// changes.
  pub prev_effects_window: Option<WindowContainer>,

  /// Window animations that are currently running.
  pub animations: WindowAnimations,

  /// Workspace switch to animate on the next platform sync.
  pub pending_workspace_slide: Option<WorkspaceSlide>,

  /// Time since a previously focused window was unmanaged or minimized.
  ///
  /// Used to decide whether to override incoming focus events.
  pub unmanaged_or_minimized_timestamp: Option<Instant>,

  /// Configs of currently enabled binding modes.
  pub binding_modes: Vec<BindingModeConfig>,

  /// Windows that the WM should ignore. Windows can be added via the
  /// `ignore` command.
  pub ignored_windows: Vec<NativeWindow>,

  /// Whether the WM is paused.
  pub is_paused: bool,

  /// Whether the OS focused window is the same as the WM focused window.
  pub is_focus_synced: bool,

  /// Windows the WM asked the OS to focus, awaiting their focus event.
  pub focus_requests: crate::focus_requests::FocusRequests,

  /// State for move-only `grab_and_move` gestures.
  pub grab: crate::grab::GrabState,

  /// Per-window retry counts for post-tile frame reconciliation.
  #[cfg(target_os = "windows")]
  pub reconcile_attempts:
    std::collections::HashMap<wm_platform::WindowId, (u8, Instant)>,

  /// Whether the initial state has been populated.
  has_initialized: bool,

  /// Whether managed windows have already been restored on exit.
  has_restored_windows: bool,

  /// Sender for emitting WM-related events.
  event_tx: mpsc::UnboundedSender<WmEvent>,

  /// Sender for gracefully shutting down the WM.
  exit_tx: mpsc::UnboundedSender<()>,
}

impl WmState {
  pub fn new(
    dispatcher: Dispatcher,
    event_tx: mpsc::UnboundedSender<WmEvent>,
    exit_tx: mpsc::UnboundedSender<()>,
  ) -> Self {
    Self {
      root_container: RootContainer::new(),
      dispatcher,
      pending_sync: PendingSync::default(),
      prev_effects_window: None,
      animations: WindowAnimations::default(),
      pending_workspace_slide: None,
      recent_workspace_name: None,
      unmanaged_or_minimized_timestamp: None,
      binding_modes: Vec::new(),
      ignored_windows: Vec::new(),
      is_paused: false,
      is_focus_synced: false,
      focus_requests: crate::focus_requests::FocusRequests::default(),
      grab: crate::grab::GrabState::default(),
      #[cfg(target_os = "windows")]
      reconcile_attempts: std::collections::HashMap::new(),
      has_initialized: false,
      has_restored_windows: false,
      event_tx,
      exit_tx,
    }
  }

  /// Populates the initial WM state by creating containers for all
  /// existing windows and monitors.
  pub fn populate(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // Get the originally focused window when the WM was started.
    let focused_window = self.dispatcher.focused_window().ok();

    // Create a monitor, and consequently a workspace, for each detected
    // native monitor.
    for native_display in self.dispatcher.sorted_displays()? {
      if let Ok(native_properties) =
        NativeMonitorProperties::try_from(&native_display)
      {
        let monitor =
          add_monitor(native_display, native_properties, self)?;
        move_bounded_workspaces_to_new_monitor(&monitor, self, config)?;
      }
    }

    self.sync_animation_refresh_rate();

    // Manage windows in reverse z-order (bottom to top). This helps to
    // preserve the original stacking order.
    for native_window in
      self.dispatcher.visible_windows()?.into_iter().rev()
    {
      let nearest_workspace = self
        .nearest_monitor(&native_window)
        .and_then(|m| m.displayed_workspace());

      if let Some(workspace) = nearest_workspace {
        manage_window(
          native_window,
          Some(workspace.into()),
          self,
          config,
        )?;
      }
    }

    let container_to_focus = focused_window
      .and_then(|focused_window| {
        self.window_from_native(&focused_window).map(Into::into)
      })
      .or_else(|| self.windows().pop().map(Into::into))
      .or_else(|| self.workspaces().pop().map(Into::into))
      .context("Failed to get container to focus.")?;

    set_focused_descendant(&container_to_focus, None);
    self.is_focus_synced = true;

    self
      .pending_sync
      .queue_focus_change()
      .queue_all_effects_update();

    for workspace in self.workspaces() {
      self.pending_sync.queue_workspace_to_reorder(workspace);
    }

    platform_sync(self, config)?;
    self.has_initialized = true;

    Ok(())
  }

  pub fn monitors(&self) -> Vec<Monitor> {
    self.root_container.monitors()
  }

  pub fn workspaces(&self) -> Vec<Workspace> {
    self
      .monitors()
      .iter()
      .flat_map(Monitor::workspaces)
      .collect()
  }

  /// Gets workspaces sorted by their position in the user config.
  pub fn sorted_workspaces(&self, config: &UserConfig) -> Vec<Workspace> {
    let mut workspaces = self.workspaces();
    config.sort_workspaces(&mut workspaces);
    workspaces
  }

  pub fn windows(&self) -> Vec<WindowContainer> {
    self
      .root_container
      .descendants()
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the monitor that encompasses the largest portion of a given
  /// window.
  ///
  /// Defaults to the first monitor if the nearest monitor is invalid.
  pub fn nearest_monitor(
    &self,
    native_window: &NativeWindow,
  ) -> Option<Monitor> {
    self
      .monitor_from_native(
        &self.dispatcher.nearest_display(native_window).ok()?,
      )
      .or(self.monitors().first().cloned())
  }

  /// Gets monitor that corresponds to the given `Display`.
  pub fn monitor_from_native(
    &self,
    native_display: &Display,
  ) -> Option<Monitor> {
    self
      .monitors()
      .into_iter()
      .find(|monitor| monitor.native() == *native_display)
  }

  /// Gets the closest monitor in a given direction.
  ///
  /// Uses i3wm's algorithm for finding best guess.
  pub fn monitor_in_direction(
    &self,
    origin_monitor: &Monitor,
    direction: &Direction,
  ) -> anyhow::Result<Option<Monitor>> {
    let origin_rect = origin_monitor.native_properties().bounds;

    // Create a tuple of monitors and their rect.
    let monitors_with_rect = self
      .monitors()
      .into_iter()
      .map(|monitor| {
        let rect = monitor.native_properties().bounds;
        anyhow::Ok((monitor, rect))
      })
      .try_collect::<Vec<_>>()?;

    let closest_monitor = monitors_with_rect
      .into_iter()
      .filter(|(_, rect)| match direction {
        Direction::Right => {
          rect.x() > origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Left => {
          rect.x() < origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Down => {
          rect.y() > origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
        Direction::Up => {
          rect.y() < origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
      })
      .min_by(|(_, rect_a), (_, rect_b)| match direction {
        Direction::Right => rect_a.x().cmp(&rect_b.x()),
        Direction::Left => rect_b.x().cmp(&rect_a.x()),
        Direction::Down => rect_a.y().cmp(&rect_b.y()),
        Direction::Up => rect_b.y().cmp(&rect_a.y()),
      })
      .map(|(monitor, _)| monitor);

    Ok(closest_monitor)
  }

  /// Syncs the animation driver's reference refresh rate to the highest
  /// active monitor refresh rate.
  pub fn sync_animation_refresh_rate(&self) {
    if let Some(max_hz) = self
      .monitors()
      .into_iter()
      .filter_map(|monitor| monitor.native_properties().refresh_rate)
      .reduce(f32::max)
    {
      self.animations.set_display_refresh_rate(max_hz);
    }
  }

  /// Determines the preferred hide corner for each monitor. Used for
  /// [`HideMethod::PlaceInCorner`].
  ///
  /// The corner is chosen by simulating a 400x400 window frame in the
  /// bottom-left and bottom-right of the monitor's working area, then
  /// picking the side that overlaps the least with other monitors'
  /// working areas (ties favor bottom-right).
  pub fn monitors_by_hide_corner(&self) -> Vec<(Monitor, HideCorner)> {
    const TEST_FRAME_SIZE: i32 = 400;
    const VISIBLE_SLIVER: i32 = 1;

    let monitors = self.monitors();
    let working_areas = monitors
      .iter()
      .map(|monitor| monitor.native_properties().working_area)
      .collect::<Vec<_>>();

    monitors
      .into_iter()
      .enumerate()
      .map(|(idx, monitor)| {
        let monitor_rect = &working_areas[idx];
        let test_frame_y = monitor_rect.bottom - TEST_FRAME_SIZE;

        let left_test_frame = Rect::from_xy(
          monitor_rect.left - TEST_FRAME_SIZE + VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let right_test_frame = Rect::from_xy(
          monitor_rect.right - VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let overlap_area = |test_frame: &Rect| -> i32 {
          working_areas
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, rect)| test_frame.intersection_area(rect))
            .sum()
        };

        let left_overlap = overlap_area(&left_test_frame);
        let right_overlap = overlap_area(&right_test_frame);

        let corner = if left_overlap < right_overlap {
          HideCorner::BottomLeft
        } else {
          HideCorner::BottomRight
        };

        (monitor, corner)
      })
      .collect()
  }

  /// Gets window that corresponds to the given `NativeWindow`.
  pub fn window_from_native(
    &self,
    native_window: &NativeWindow,
  ) -> Option<WindowContainer> {
    self
      .windows()
      .into_iter()
      .find(|window| &*window.native() == native_window)
  }

  /// Most recently focused non-special workspace on `monitor`, falling
  /// back to the global recent workspace.
  pub fn workspace_before_special(
    &self,
    monitor: &Monitor,
  ) -> Option<String> {
    monitor
      .child_focus_order()
      .find_map(|child| child.as_workspace().cloned())
      .filter(|workspace| !workspace.is_special())
      .map(|workspace| workspace.config().name)
      .or_else(|| self.recent_workspace_name.clone())
  }

  pub fn workspace_by_name(
    &self,
    workspace_name: &str,
  ) -> Option<Workspace> {
    self
      .workspaces()
      .into_iter()
      .find(|workspace| workspace.config().name == workspace_name)
  }

  /// Gets a workspace and its name by the given target.
  ///
  /// Returns a tuple of the workspace name and the `Workspace` instance
  /// if active.
  #[allow(clippy::too_many_lines)]
  pub fn workspace_by_target(
    &self,
    origin_workspace: &Workspace,
    target: WorkspaceTarget,
    config: &UserConfig,
  ) -> anyhow::Result<(Option<String>, Option<Workspace>)> {
    let (name, workspace) = match target {
      WorkspaceTarget::Name(name) => {
        #[allow(clippy::match_bool)]
        match origin_workspace.config().name == name {
          false => (Some(name.clone()), self.workspace_by_name(&name)),
          // Toggle the workspace if it's already focused.
          true if config.value.general.toggle_workspace_on_refocus => (
            self.recent_workspace_name.clone(),
            self
              .recent_workspace_name
              .as_ref()
              .and_then(|name| self.workspace_by_name(name)),
          ),
          true => (None, None),
        }
      }
      WorkspaceTarget::Recent => (
        self.recent_workspace_name.clone(),
        self
          .recent_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name)),
      ),
      WorkspaceTarget::NextActive => {
        let active_workspaces: Vec<_> = self
          .sorted_workspaces(config)
          .into_iter()
          .filter(|ws| !ws.is_special())
          .collect();
        if active_workspaces.is_empty() {
          return Ok((None, None));
        }
        let target = if origin_workspace.is_special() {
          active_workspaces.first()
        } else {
          let origin_index = active_workspaces
            .iter()
            .position(|workspace| workspace.id() == origin_workspace.id())
            .context("Failed to get index of given workspace.")?;
          active_workspaces
            .get(origin_index + 1)
            .or_else(|| active_workspaces.first())
        };

        (
          target.map(|workspace| workspace.config().name),
          target.cloned(),
        )
      }
      WorkspaceTarget::PreviousActive => {
        let active_workspaces: Vec<_> = self
          .sorted_workspaces(config)
          .into_iter()
          .filter(|ws| !ws.is_special())
          .collect();
        if active_workspaces.is_empty() {
          return Ok((None, None));
        }
        let target = if origin_workspace.is_special() {
          active_workspaces.last()
        } else {
          let origin_index = active_workspaces
            .iter()
            .position(|workspace| workspace.id() == origin_workspace.id())
            .context("Failed to get index of given workspace.")?;
          active_workspaces.get(
            origin_index
              .checked_sub(1)
              .unwrap_or(active_workspaces.len() - 1),
          )
        };

        (
          target.map(|workspace| workspace.config().name),
          target.cloned(),
        )
      }
      WorkspaceTarget::NextActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor: Vec<_> = monitor
          .workspaces()
          .into_iter()
          .filter(|ws| !ws.is_special())
          .collect();
        config.sort_workspaces(&mut workspace_in_monitor);
        if workspace_in_monitor.is_empty() {
          return Ok((None, None));
        }

        let target = if origin_workspace.is_special() {
          workspace_in_monitor.first()
        } else {
          let origin_index = workspace_in_monitor
            .iter()
            .position(|workspace| workspace.id() == origin_workspace.id())
            .context("Failed to get index of give workspace")?;
          workspace_in_monitor
            .get(origin_index + 1)
            .or_else(|| workspace_in_monitor.first())
        };

        (
          target.map(|workspace| workspace.config().name),
          target.cloned(),
        )
      }
      WorkspaceTarget::PreviousActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor: Vec<_> = monitor
          .workspaces()
          .into_iter()
          .filter(|ws| !ws.is_special())
          .collect();
        config.sort_workspaces(&mut workspace_in_monitor);
        if workspace_in_monitor.is_empty() {
          return Ok((None, None));
        }

        let target = if origin_workspace.is_special() {
          workspace_in_monitor.last()
        } else {
          let origin_index = workspace_in_monitor
            .iter()
            .position(|workspace| workspace.id() == origin_workspace.id())
            .context("Failed to get index of give workspace")?;
          workspace_in_monitor.get(
            origin_index
              .checked_sub(1)
              .unwrap_or(workspace_in_monitor.len() - 1),
          )
        };

        (
          target.map(|workspace| workspace.config().name),
          target.cloned(),
        )
      }
      WorkspaceTarget::Next => {
        let mut names: Vec<String> = config
          .value
          .workspaces
          .iter()
          .map(|workspace| workspace.name.clone())
          .collect();
        let mut dynamic: Vec<String> = self
          .sorted_workspaces(config)
          .into_iter()
          .filter(|ws| !ws.is_special())
          .map(|ws| ws.config().name)
          .filter(|name| config.workspace_config_index(name).is_none())
          .collect();
        names.append(&mut dynamic);

        let next_workspace_name = if origin_workspace.is_special() {
          names.first().cloned()
        } else {
          let origin_name = origin_workspace.config().name.clone();
          let origin_index = names
            .iter()
            .position(|name| name == &origin_name)
            .context("Failed to get index of given workspace.")?;
          names
            .get(origin_index + 1)
            .or_else(|| names.first())
            .cloned()
        };

        let next_workspace = next_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (next_workspace_name, next_workspace)
      }
      WorkspaceTarget::Previous => {
        let mut names: Vec<String> = config
          .value
          .workspaces
          .iter()
          .map(|workspace| workspace.name.clone())
          .collect();
        let mut dynamic: Vec<String> = self
          .sorted_workspaces(config)
          .into_iter()
          .filter(|ws| !ws.is_special())
          .map(|ws| ws.config().name)
          .filter(|name| config.workspace_config_index(name).is_none())
          .collect();
        names.append(&mut dynamic);

        let previous_workspace_name = if origin_workspace.is_special() {
          names.last().cloned()
        } else {
          let origin_name = origin_workspace.config().name.clone();
          let origin_index = names
            .iter()
            .position(|name| name == &origin_name)
            .context("Failed to get index of given workspace.")?;
          names
            .get(origin_index.checked_sub(1).unwrap_or(names.len() - 1))
            .cloned()
        };

        let previous_workspace = previous_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (previous_workspace_name, previous_workspace)
      }
      WorkspaceTarget::NextEmpty => {
        if origin_workspace.has_children() {
          let active_workspaces: Vec<_> = self
            .sorted_workspaces(config)
            .into_iter()
            .filter(|ws| !ws.is_special())
            .collect();
          let origin_monitor_id =
            origin_workspace.monitor().map(|monitor| monitor.id());

          let empty_on_same_monitor =
            active_workspaces.iter().find(|ws| {
              !ws.has_children()
                && ws.monitor().map(|m| m.id()) == origin_monitor_id
            });

          if let Some(ws) = empty_on_same_monitor {
            (Some(ws.config().name), Some(ws.clone()))
          } else if let Some(inactive) =
            config.next_inactive_workspace_config(&active_workspaces)
          {
            (Some(inactive.name.clone()), None)
          } else if let Some(ws) =
            active_workspaces.iter().find(|ws| !ws.has_children())
          {
            (Some(ws.config().name), Some(ws.clone()))
          } else if config.value.general.dynamic_workspaces {
            let name =
              config.next_dynamic_workspace_name(&active_workspaces);
            (Some(name), None)
          } else {
            (None, None)
          }
        } else {
          (None, None)
        }
      }

      WorkspaceTarget::Direction(direction) => {
        let origin_monitor =
          origin_workspace.monitor().context("No focused monitor.")?;

        let target_workspace = self
          .monitor_in_direction(&origin_monitor, &direction)?
          .and_then(|monitor| monitor.displayed_workspace());

        (
          target_workspace
            .as_ref()
            .map(|workspace| workspace.config().name),
          target_workspace,
        )
      }
    };

    Ok((name, workspace))
  }

  /// Gets windows that should be redrawn.
  ///
  /// When redrawing after a command that changes a window's type (e.g.
  /// tiling -> floating), the original detached window might still be
  /// queued for a redraw and should be filtered out.
  pub fn windows_to_redraw(&self) -> Vec<WindowContainer> {
    self
      .pending_sync
      .containers_to_redraw()
      .values()
      .flat_map(CommonGetters::self_and_descendants)
      .filter(|container| !container.is_detached())
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the currently focused container. This can either be a window or
  /// a workspace without any descendant windows.
  pub fn focused_container(&self) -> Option<Container> {
    self.root_container.descendant_focus_order().next()
  }

  /// Emits a WM event through an MSPC channel.
  ///
  /// Does not emit events while the WM is paused or populating initial
  /// state. This is to prevent events (e.g. workspace activation events)
  /// from being emitted via IPC server before the initial state is
  /// prepared.
  #[cfg(test)]
  pub fn mark_initialized_for_test(&mut self) {
    self.has_initialized = true;
  }

  pub fn emit_event(&self, event: WmEvent) {
    if self.has_initialized
      && (!self.is_paused || matches!(event, WmEvent::PauseChanged { .. }))
    {
      if let Err(err) = self.event_tx.send(event) {
        warn!("Failed to send event: {}", err);
      }
    }
  }

  /// Starts graceful shutdown via an MSPC channel.
  pub fn emit_exit(&self) -> anyhow::Result<()> {
    self.exit_tx.send(())?;
    Ok(())
  }

  pub fn container_by_id(&self, id: Uuid) -> Option<Container> {
    self
      .root_container
      .self_and_descendants()
      .find(|container| container.id() == id)
  }

  /// Gets container to focus after the given window is unmanaged,
  /// minimized, or moved to another workspace.
  pub fn focus_target_after_removal(
    &self,
    removed_window: &WindowContainer,
  ) -> Option<Container> {
    // If the removed window is not focused, no need to change focus.
    if self.focused_container() != Some(removed_window.clone().into()) {
      return None;
    }

    // Get descendant focus order excluding the removed container.
    let workspace = removed_window.workspace()?;
    let descendant_focus_order = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed_window.id())
      .collect::<Vec<_>>();

    // Get focus target that matches the removed window type. This applies
    // for windows that aren't in a minimized state.
    let focus_target_of_type = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| {
        matches!(
          (descendant.state(), removed_window.state()),
          (WindowState::Tiling, WindowState::Tiling)
            | (WindowState::Floating(_), WindowState::Floating(_))
            | (WindowState::Fullscreen(_), WindowState::Fullscreen(_))
        )
      })
      .map(Into::into);

    if focus_target_of_type.is_some() {
      return focus_target_of_type;
    }

    let non_minimized_focus_target = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| descendant.state() != WindowState::Minimized)
      .map(Into::into);

    non_minimized_focus_target
      .or(descendant_focus_order.first().cloned())
      .or(Some(workspace.into()))
  }

  /// Returns all containers that contain the given point.
  #[allow(clippy::unused_self)]
  pub fn containers_at_point(
    &self,
    origin_container: &Container,
    point: &Point,
  ) -> Vec<Container> {
    origin_container
      .descendants()
      .filter(|descendant| {
        descendant
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .collect()
  }

  /// Returns the monitor that contains the given point.
  pub fn monitor_at_point(&self, point: &Point) -> Option<Monitor> {
    self
      .monitors()
      .iter()
      .find(|monitor| {
        monitor
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .cloned()
  }

  /// Cleans up windows that are no longer alive.
  ///
  /// This addresses the "ghost window" issue where applications may
  /// terminate without sending window destroy events, leaving invalid
  /// windows in WM state.
  ///
  /// See: <https://github.com/glzr-io/glazewm/issues/1219>
  pub fn cleanup_invalid_windows(&mut self) -> anyhow::Result<()> {
    let invalid_windows = self
      .windows()
      .into_iter()
      .filter(|window| !window.native().is_valid());

    for window in invalid_windows {
      tracing::info!("Removing invalid window: {}", window);
      unmanage_window(window, self)?;
    }

    // Prune ignored windows that are no longer valid.
    self.ignored_windows.retain(NativeWindow::is_valid);

    Ok(())
  }
  /// Restores managed windows on exit (uncloaking, showing, clearing
  /// effects, and redrawing frames when the OS session is not ending).
  pub fn restore_managed_windows(&mut self) {
    if self.has_restored_windows {
      return;
    }
    self.has_restored_windows = true;

    // Stop animations before resetting windows, so that no animation frame
    // lands after the reset.
    self.animations.cancel_all();

    let managed_windows = self.windows();

    // Reset visibility and effects first on Windows so no stalled frame
    // redraw can leave windows stranded cloaked or hidden.
    #[cfg(target_os = "windows")]
    for window in &managed_windows {
      // Windows on hidden workspaces stay invisible after exit unless
      // they're uncloaked, since `show` has no effect on cloaked
      // windows. Uncloaking is a no-op for windows that aren't cloaked.
      if let Err(err) = window.native().set_cloaked(false) {
        warn!("Failed to uncloak window: {:?}", err);
      }

      if let Err(err) = window.native().show() {
        warn!("Failed to show window: {:?}", err);
      }

      let _ = window.native().set_taskbar_visibility(true);
      let _ = window.native().set_border_color(None);
      if window.has_applied_transparency() {
        let _ = window.native().clear_transparency();
      }
    }

    if !wm_platform::is_session_ending() {
      for window in &managed_windows {
        // Redraw windows to their intended positions. On macOS, this will
        // unhide windows that are on other workspaces.
        if let Ok(rect) = window.to_rect() {
          if let Err(err) = window.native().set_frame(&rect) {
            warn!("Failed to redraw window on cleanup: {:?}", err);
          }
        }
      }
    }
  }
}

impl Drop for WmState {
  fn drop(&mut self) {
    self.restore_managed_windows();
  }
}
