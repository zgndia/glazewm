use anyhow::Context;
use wm_common::{WindowState, WmEvent};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;

use crate::{
  animations::AnimationKind,
  commands::{
    container::{
      detach_container, flatten_child_split_containers,
      set_focused_descendant,
    },
    general::is_fullscreen_or_borderless,
  },
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  wm_state::WmState,
};

#[allow(clippy::needless_pass_by_value)]
pub fn unmanage_window(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // Create iterator of parent, grandparent, and great-grandparent.
  let ancestors = window.ancestors().take(3).collect::<Vec<_>>();

  // Stop any running animations before unmanaging so an in-flight proxy
  // move or focus fade can't race with teardown.
  state
    .animations
    .cancel(window.native().id(), AnimationKind::Focus);
  state
    .animations
    .cancel(window.native().id(), AnimationKind::Move);
  #[cfg(target_os = "windows")]
  state.reconcile_attempts.remove(&window.native().id());

  if is_fullscreen_or_borderless(&window) {
    state.pending_sync.queue_leaving_fullscreen();
  }

  if state
    .prev_effects_window
    .as_ref()
    .is_some_and(|prev| prev.id() == window.id())
  {
    state.prev_effects_window = None;
  }

  // Get container to switch focus to after the window has been removed.
  let focus_target = state.focus_target_after_removal(&window.clone());

  detach_container(window.clone().into())?;

  // After detaching the container, flatten any redundant split containers.
  // For example, in the layout V[1 H[2]] where container 1 is detached to
  // become V[H[2]], this will then need to be flattened to V[2].
  for ancestor in ancestors.iter().rev() {
    flatten_child_split_containers(ancestor)?;
  }

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });

  // Reassign focus to suitable target.
  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change();
    state.unmanaged_or_minimized_timestamp =
      Some(std::time::Instant::now());
  }

  // Sibling containers need to be redrawn if the window was tiling.
  if window.state() == WindowState::Tiling {
    let ancestor_to_redraw = ancestors
      .into_iter()
      .find(|ancestor| !ancestor.is_detached())
      .context("No ancestor to redraw.")?;

    if let Some(workspace) = ancestor_to_redraw.workspace() {
      let layout_changed =
        crate::commands::container::enforce_size_limits(&workspace, state)
          .unwrap_or(false);
      if layout_changed {
        state
          .pending_sync
          .queue_containers_to_redraw(workspace.tiling_children())
          .queue_workspace_to_reorder(workspace);
      } else {
        state.pending_sync.queue_containers_to_redraw(
          ancestor_to_redraw.tiling_children(),
        );
      }
    } else {
      state
        .pending_sync
        .queue_containers_to_redraw(ancestor_to_redraw.tiling_children());
    }
  }

  Ok(())
}

/// Unmanages `window` if another app has embedded it into one of its own
/// windows. Returns whether it did.
#[cfg(target_os = "windows")]
pub fn unmanage_if_embedded(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<bool> {
  if window.native().is_top_level() {
    return Ok(false);
  }

  tracing::info!("Window embedded into another window: {window}");
  unmanage_window(window, state)?;
  Ok(true)
}

#[cfg(test)]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::{FullscreenStateConfig, WindowState};
  use wm_platform::Dispatcher;

  use super::unmanage_window;
  use crate::{
    commands::container::attach_container,
    models::{Monitor, TilingWindow, Workspace},
    wm_state::WmState,
  };

  #[test]
  fn queues_leaving_fullscreen_when_unmanaging_fullscreen_window() {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);

    let fs_window = TilingWindow::mock().call().to_non_tiling(
      WindowState::Fullscreen(FullscreenStateConfig::default()),
      None,
    );
    let ws = Workspace::mock()
      .non_tiling_windows(vec![fs_window.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![ws]).call();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .expect("attach monitor");

    unmanage_window(fs_window.into(), &mut state)
      .expect("unmanage fullscreen window");
    assert!(state.pending_sync.is_leaving_fullscreen());
  }
}
