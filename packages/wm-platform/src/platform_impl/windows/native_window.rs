use std::time::Duration;

use tokio::task;
use tracing::warn;
use windows::{
  core::{w, PWSTR},
  Win32::{
    Foundation::{CloseHandle, BOOL, HANDLE, HWND, LPARAM, POINT, RECT},
    Graphics::{
      Dwm::{
        DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_BORDER_COLOR,
        DWMWA_CLOAKED, DWMWA_COLOR_NONE, DWMWA_EXTENDED_FRAME_BOUNDS,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT, DWMWCP_DONOTROUND,
        DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DWMWINDOWATTRIBUTE,
      },
      Gdi::{
        RedrawWindow, HRGN, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME,
        RDW_INVALIDATE,
      },
    },
    Security::{
      GetTokenInformation, TokenElevation, TokenUIAccess,
      TOKEN_INFORMATION_CLASS, TOKEN_QUERY,
    },
    System::Threading::{
      GetCurrentProcess, OpenProcess, OpenProcessToken,
      QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
      PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::{
      Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEINPUT,
      },
      WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, FlashWindowEx, GetAncestor,
        GetClassNameW, GetDesktopWindow, GetForegroundWindow,
        GetLayeredWindowAttributes, GetPropW, GetShellWindow, GetWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
        IsZoomed, SendNotifyMessageW, SetForegroundWindow,
        SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPlacement,
        SetWindowPos, ShowWindowAsync, WindowFromPoint, FLASHWINFO,
        FLASHW_STOP, GA_PARENT, GA_ROOT, GWL_EXSTYLE, GWL_STYLE,
        GW_HWNDPREV, GW_OWNER, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST,
        LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, LWA_COLORKEY,
        SET_WINDOW_POS_FLAGS, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
        SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE,
        SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER,
        SWP_SHOWWINDOW, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
        SW_SHOWNA, WINDOWPLACEMENT, WINDOW_EX_STYLE, WINDOW_STYLE,
        WM_CLOSE, WPF_ASYNCWINDOWPLACEMENT, WS_DLGFRAME, WS_EX_LAYERED,
        WS_EX_TOPMOST, WS_THICKFRAME,
      },
    },
  },
};

use super::com::{IApplicationView, COM_INIT};
use crate::{
  Color, CornerStyle, Delta, Dispatcher, LengthValue, OpacityValue, Point,
  Rect, RectDelta, WindowId, WindowZOrder,
};

/// Magic number used to identify programmatic mouse inputs from our own
/// process.
pub(crate) const FOREGROUND_INPUT_IDENTIFIER: u32 = 6379;

/// Platform-specific implementation of [`NativeWindow`].
#[derive(Clone, Debug)]
pub(crate) struct NativeWindow {
  pub(crate) handle: isize,
}

impl NativeWindow {
  /// Creates an instance of `NativeWindow`.
  #[must_use]
  pub(crate) fn new(handle: isize) -> Self {
    Self { handle }
  }

  /// Implements [`NativeWindow::id`].
  #[must_use]
  pub(crate) fn id(&self) -> WindowId {
    WindowId(self.handle)
  }

  /// Implements [`NativeWindow::title`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn title(&self) -> crate::Result<String> {
    let mut text: [u16; 512] = [0; 512];
    let length = unsafe { GetWindowTextW(self.hwnd(), &mut text) };

    #[allow(clippy::cast_sign_loss)]
    Ok(String::from_utf16_lossy(&text[..length as usize]))
  }

  /// Implements [`NativeWindow::process_name`].
  pub(crate) fn process_name(&self) -> crate::Result<String> {
    let mut process_id = 0u32;
    unsafe {
      GetWindowThreadProcessId(self.hwnd(), Some(&raw mut process_id));
    }

    let process_handle = unsafe {
      OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
    }?;

    let mut buffer = [0u16; 256];
    let mut length = u32::try_from(buffer.len())?;

    unsafe {
      let query_res = QueryFullProcessImageNameW(
        process_handle,
        PROCESS_NAME_WIN32,
        PWSTR(buffer.as_mut_ptr()),
        &raw mut length,
      );

      // Always close the process handle regardless of the query result.
      CloseHandle(process_handle)?;

      query_res
    }?;

    let exe_path = String::from_utf16_lossy(&buffer[..length as usize]);

    exe_path
      .split('\\')
      .next_back()
      .map(|file_name| {
        file_name.split('.').next().unwrap_or(file_name).to_string()
      })
      .ok_or_else(|| {
        crate::Error::Platform("Failed to parse process name.".to_string())
      })
  }

  /// Implements [`NativeWindow::frame`].
  pub(crate) fn frame(&self) -> crate::Result<Rect> {
    let mut rect = RECT::default();

    let dwm_res = unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmGetWindowAttribute(
        self.hwnd(),
        DWMWA_EXTENDED_FRAME_BOUNDS,
        std::ptr::from_mut(&mut rect).cast(),
        std::mem::size_of::<RECT>() as u32,
      )
    };

    if let Ok(()) = dwm_res {
      Ok(Rect::from_ltrb(
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
      ))
    } else {
      warn!("Failed to get window's frame position. Falling back to border position.");
      self.frame_with_shadows()
    }
  }

  /// Implements [`NativeWindow::position`].
  pub(crate) fn position(&self) -> crate::Result<(f64, f64)> {
    let frame = self.frame()?;
    Ok((f64::from(frame.left), f64::from(frame.top)))
  }

  /// Implements [`NativeWindow::size`].
  pub(crate) fn size(&self) -> crate::Result<(f64, f64)> {
    let frame = self.frame()?;
    Ok((f64::from(frame.width()), f64::from(frame.height())))
  }

  /// Implements [`NativeWindow::is_valid`].
  pub(crate) fn is_valid(&self) -> bool {
    unsafe { IsWindow(self.hwnd()) }.as_bool()
  }

  /// Implements [`NativeWindow::is_visible`].
  pub(crate) fn is_visible(&self) -> crate::Result<bool> {
    let is_visible = unsafe { IsWindowVisible(self.hwnd()) }.as_bool();

    Ok(is_visible && !self.is_cloaked()?)
  }

  /// Implements [`NativeWindow::is_minimized`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_minimized(&self) -> crate::Result<bool> {
    Ok(unsafe { IsIconic(self.hwnd()) }.as_bool())
  }

  /// Implements [`NativeWindow::is_maximized`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_maximized(&self) -> crate::Result<bool> {
    Ok(unsafe { IsZoomed(self.hwnd()) }.as_bool())
  }

  /// Implements [`NativeWindow::is_resizable`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_resizable(&self) -> crate::Result<bool> {
    Ok(self.has_window_style(WS_THICKFRAME))
  }

  /// Implements [`NativeWindow::is_desktop_window`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_desktop_window(&self) -> crate::Result<bool> {
    Ok(*self == desktop_window())
  }

  /// Implements [`NativeWindow::set_frame`].
  pub(crate) fn set_frame(&self, rect: &Rect) -> crate::Result<()> {
    unsafe {
      SetWindowPos(
        self.hwnd(),
        HWND_NOTOPMOST,
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        SWP_NOACTIVATE
          | SWP_NOZORDER
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_ASYNCWINDOWPOS
          | SWP_FRAMECHANGED,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindow::resize`].
  pub(crate) fn resize(
    &self,
    width: i32,
    height: i32,
  ) -> crate::Result<()> {
    unsafe {
      SetWindowPos(
        self.hwnd(),
        HWND_NOTOPMOST,
        0,
        0,
        width,
        height,
        SWP_NOACTIVATE
          | SWP_NOZORDER
          | SWP_NOMOVE
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_ASYNCWINDOWPOS
          | SWP_FRAMECHANGED,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindow::reposition`].
  pub(crate) fn reposition(&self, x: i32, y: i32) -> crate::Result<()> {
    unsafe {
      SetWindowPos(
        self.hwnd(),
        HWND_NOTOPMOST,
        x,
        y,
        0,
        0,
        SWP_NOACTIVATE
          | SWP_NOZORDER
          | SWP_NOSIZE
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_ASYNCWINDOWPOS
          | SWP_FRAMECHANGED,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindow::minimize`].
  pub(crate) fn minimize(&self) -> crate::Result<()> {
    unsafe { ShowWindowAsync(self.hwnd(), SW_MINIMIZE).ok() }?;
    Ok(())
  }

  /// Implements [`NativeWindow::maximize`].
  pub(crate) fn maximize(&self) -> crate::Result<()> {
    unsafe { ShowWindowAsync(self.hwnd(), SW_MAXIMIZE).ok() }?;
    Ok(())
  }

  /// Implements [`NativeWindow::focus`].
  pub(crate) fn focus(&self) -> crate::Result<()> {
    let input = [INPUT {
      r#type: INPUT_MOUSE,
      Anonymous: INPUT_0 {
        mi: MOUSEINPUT {
          dwExtraInfo: FOREGROUND_INPUT_IDENTIFIER as usize,
          ..Default::default()
        },
      },
    }];

    // Bypass restriction for setting the foreground window by sending an
    // input to our own process first.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    unsafe {
      SendInput(&input, std::mem::size_of::<INPUT>() as i32)
    };

    // Set as the foreground window.
    unsafe { SetForegroundWindow(self.hwnd()) }.ok()?;

    Ok(())
  }

  /// Implements [`NativeWindow::close`].
  pub(crate) fn close(&self) -> crate::Result<()> {
    unsafe { SendNotifyMessageW(self.hwnd(), WM_CLOSE, None, None) }?;
    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::hwnd`].
  pub(crate) fn hwnd(&self) -> HWND {
    HWND(self.handle)
  }

  /// Implements [`NativeWindowWindowsExt::class_name`].
  pub(crate) fn class_name(&self) -> crate::Result<String> {
    let mut buffer = [0u16; 256];
    let result = unsafe { GetClassNameW(self.hwnd(), &mut buffer) };

    if result == 0 {
      return Err(windows::core::Error::from_win32().into());
    }

    #[allow(clippy::cast_sign_loss)]
    let class_name = String::from_utf16_lossy(&buffer[..result as usize]);
    Ok(class_name)
  }

  /// Implements [`NativeWindowWindowsExt::frame_with_shadows`].
  pub(crate) fn frame_with_shadows(&self) -> crate::Result<Rect> {
    let mut rect = RECT::default();

    unsafe {
      GetWindowRect(self.hwnd(), std::ptr::from_mut(&mut rect).cast())
    }?;

    Ok(Rect::from_ltrb(
      rect.left,
      rect.top,
      rect.right,
      rect.bottom,
    ))
  }

  /// Implements [`NativeWindowWindowsExt::shadow_borders`].
  // TODO: Return tuple of (left, top, right, bottom) instead of
  // `RectDelta`.
  pub(crate) fn shadow_borders(&self) -> crate::Result<RectDelta> {
    let border_pos = self.frame_with_shadows()?;
    let frame_pos = self.frame()?;

    Ok(RectDelta::new(
      LengthValue::from_px(frame_pos.left - border_pos.left),
      LengthValue::from_px(frame_pos.top - border_pos.top),
      LengthValue::from_px(border_pos.right - frame_pos.right),
      LengthValue::from_px(border_pos.bottom - frame_pos.bottom),
    ))
  }

  /// Implements [`NativeWindowWindowsExt::is_foreground`].
  pub(crate) fn is_foreground(&self) -> bool {
    unsafe { GetForegroundWindow() == self.hwnd() }
  }

  /// Implements [`NativeWindowWindowsExt::has_owner_window`].
  pub(crate) fn has_owner_window(&self) -> bool {
    unsafe { GetWindow(self.hwnd(), GW_OWNER) }.0 != 0
  }

  /// Implements [`NativeWindowWindowsExt::owner_window_id`].
  pub(crate) fn owner_window_id(&self) -> Option<WindowId> {
    let owner = unsafe { GetWindow(self.hwnd(), GW_OWNER) };
    (owner.0 != 0).then_some(WindowId(owner.0))
  }

  /// Implements [`NativeWindowWindowsExt::is_top_level`].
  pub(crate) fn is_top_level(&self) -> bool {
    // `GA_PARENT`, unlike `GetParent`, never returns the owner window.
    unsafe { GetAncestor(self.hwnd(), GA_PARENT) == GetDesktopWindow() }
  }

  /// Implements [`NativeWindowWindowsExt::is_cloaked_by_owner`].
  pub(crate) fn is_cloaked_by_owner(&self) -> bool {
    let Some(owner) = self.owner_window_id() else {
      return false;
    };

    let is_shown = unsafe { IsWindowVisible(self.hwnd()) }.as_bool();
    is_shown
      && self.is_cloaked().unwrap_or(false)
      && Self::new(owner.0).is_cloaked().unwrap_or(false)
  }

  /// Implements [`NativeWindowWindowsExt::is_out_of_reach`].
  pub(crate) fn is_out_of_reach(&self) -> bool {
    static WM_HAS_REACH: std::sync::OnceLock<bool> =
      std::sync::OnceLock::new();
    let wm_has_reach = *WM_HAS_REACH.get_or_init(|| {
      let process = unsafe { GetCurrentProcess() };
      token_flag(process, TokenElevation) == Some(true)
        || token_flag(process, TokenUIAccess) == Some(true)
    });

    if wm_has_reach {
      return false;
    }

    let mut process_id = 0u32;
    unsafe {
      GetWindowThreadProcessId(self.hwnd(), Some(&raw mut process_id));
    }

    let Ok(process) = (unsafe {
      OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
    }) else {
      return true;
    };

    let mut token = HANDLE::default();
    let is_token_ok =
      unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }
        .is_ok();
    let (target_elevated, target_ui_access) = if is_token_ok {
      let elevated = query_token_flag(token, TokenElevation);
      let ui_access = query_token_flag(token, TokenUIAccess);
      let _ = unsafe { CloseHandle(token) };
      (elevated, ui_access)
    } else {
      (None, None)
    };
    let _ = unsafe { CloseHandle(process) };
    is_target_out_of_reach(wm_has_reach, target_elevated, target_ui_access)
  }

  /// Implements [`NativeWindowWindowsExt::has_window_style`].
  pub(crate) fn has_window_style(&self, style: WINDOW_STYLE) -> bool {
    let current_style =
      unsafe { GetWindowLongPtrW(self.hwnd(), GWL_STYLE) };

    #[allow(clippy::cast_possible_wrap)]
    let style = style.0 as isize;
    (current_style & style) != 0
  }

  /// Implements [`NativeWindowWindowsExt::has_window_style_ex`].
  pub(crate) fn has_window_style_ex(
    &self,
    style: WINDOW_EX_STYLE,
  ) -> bool {
    let current_style =
      unsafe { GetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE) };

    #[allow(clippy::cast_possible_wrap)]
    let style = style.0 as isize;
    (current_style & style) != 0
  }

  /// Returns the `SetWindowPos` insert-after handle for `z_order`, or
  /// `None` when ordering a window against its owner or a window it owns.
  fn insert_after(&self, z_order: &WindowZOrder) -> Option<HWND> {
    match z_order {
      WindowZOrder::TopMost => Some(HWND_TOPMOST),
      WindowZOrder::Top => Some(HWND_TOP),
      WindowZOrder::Normal => Some(HWND_NOTOPMOST),
      WindowZOrder::AfterWindow(window_id) => {
        let target = HWND(window_id.0);
        if is_owned_by(self.hwnd(), target)
          || is_owned_by(target, self.hwnd())
        {
          tracing::debug!(
            "Z-order of {:#x} left as Windows keeps it with {:#x}.",
            self.handle,
            target.0
          );
          return None;
        }
        Some(target)
      }
    }
  }

  /// Implements [`NativeWindowWindowsExt::set_window_pos`].
  pub(crate) fn set_window_pos(
    &self,
    z_order: &WindowZOrder,
    rect: &Rect,
    flags: SET_WINDOW_POS_FLAGS,
  ) -> crate::Result<()> {
    let (z_order_hwnd, flags) = match self.insert_after(z_order) {
      Some(z_order_hwnd) => (z_order_hwnd, flags),
      None => (HWND(0), flags | SWP_NOZORDER),
    };

    unsafe {
      SetWindowPos(
        self.hwnd(),
        z_order_hwnd,
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        flags,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::show`].
  pub(crate) fn show(&self) -> crate::Result<()> {
    unsafe { ShowWindowAsync(self.hwnd(), SW_SHOWNA) }.ok()?;
    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::hide`].
  pub(crate) fn hide(&self) -> crate::Result<()> {
    unsafe { ShowWindowAsync(self.hwnd(), SW_HIDE) }.ok()?;
    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::restore`].
  pub(crate) fn restore(
    &self,
    outer_frame: Option<&Rect>,
  ) -> crate::Result<()> {
    match outer_frame {
      None => {
        unsafe { ShowWindowAsync(self.hwnd(), SW_RESTORE) }.ok()?;
        Ok(())
      }
      Some(rect) => {
        let placement = WINDOWPLACEMENT {
          #[allow(clippy::cast_possible_truncation)]
          length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
          flags: WPF_ASYNCWINDOWPLACEMENT,
          showCmd: SW_RESTORE.0 as u32,
          rcNormalPosition: RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
          },
          ..Default::default()
        };

        unsafe { SetWindowPlacement(self.hwnd(), &raw const placement) }?;
        Ok(())
      }
    }
  }

  /// Implements [`NativeWindowWindowsExt::set_cloaked`].
  pub(crate) fn set_cloaked(&self, cloaked: bool) -> crate::Result<()> {
    let result = COM_INIT.with(|com_init| -> crate::Result<()> {
      com_init.borrow_mut().with_retry(|com| {
        let view_collection = com.application_view_collection()?;

        let mut view: Option<IApplicationView> = None;
        unsafe {
          view_collection.get_view_for_hwnd(self.hwnd().0, &raw mut view)
        }
        .ok()?;

        let view = view.ok_or_else(|| {
          crate::Error::Platform(
            "Unable to get application view by window handle.".to_string(),
          )
        })?;

        // Uncloaking an owner also uncloaks its owned windows without
        // updating their own shell view cloak state; clear the view state
        // first so re-cloaking actually hides them.
        if cloaked
          && self.has_owner_window()
          && self.is_visible().unwrap_or(false)
        {
          unsafe { view.set_cloak(1, 0) }.ok().map_err(|_| {
            crate::Error::Platform("Failed to uncloak window.".to_string())
          })?;
        }

        // Ref: https://github.com/Ciantic/AltTabAccessor/issues/1#issuecomment-1426877843
        unsafe { view.set_cloak(1, if cloaked { 2 } else { 0 }) }
          .ok()
          .map_err(|_| {
            crate::Error::Platform("Failed to cloak window.".to_string())
          })
      })
    });

    if result.is_ok() {
      super::cloak_guard::note_cloaked(self.hwnd(), cloaked);
      self.sync_cross_process_children_visibility(cloaked);
    }

    result
  }

  fn cross_process_children(&self) -> Vec<HWND> {
    let mut children: Vec<HWND> = Vec::new();

    #[allow(clippy::items_after_statements)]
    extern "system" fn collect_cross_process_children_proc(
      container: HWND,
      data: LPARAM,
    ) -> BOOL {
      // Skip hidden containers so app-managed hidden WebView2 tabs stay
      // hidden.
      if !unsafe { IsWindowVisible(container) }.as_bool() {
        return true.into();
      }

      let child = HWND(
        unsafe { GetPropW(container, w!("CrossProcessChildHWND")) }.0,
      );
      if child.0 == 0 {
        return true.into();
      }

      let child_is_window = unsafe { IsWindow(child) }.as_bool();
      let child_is_top_level =
        unsafe { GetAncestor(child, GA_PARENT) == GetDesktopWindow() };
      let back_parent =
        unsafe { GetPropW(child, w!("CrossProcessParentHWND")) }.0;

      if is_verified_cross_process_child(
        container.0,
        child.0,
        child_is_window,
        child_is_top_level,
        back_parent,
      ) {
        let children = data.0 as *mut Vec<HWND>;
        unsafe {
          if !(*children).contains(&child) {
            (*children).push(child);
          }
        }
      }

      true.into()
    }

    unsafe {
      let _ = EnumChildWindows(
        self.hwnd(),
        Some(collect_cross_process_children_proc),
        LPARAM(std::ptr::from_mut(&mut children) as _),
      );
    }

    children
  }

  fn sync_cross_process_children_visibility(&self, cloaked: bool) {
    let vis_flag = if cloaked {
      SWP_HIDEWINDOW
    } else {
      SWP_SHOWWINDOW
    };

    for child in self.cross_process_children() {
      // Keep Z-order and styles untouched (`SWP_NOZORDER`, no
      // `WS_EX_LAYERED`) so WinUI3 caption controls stay uncovered and
      // WebView2 composition stays intact.
      let _ = unsafe {
        SetWindowPos(
          child,
          HWND(0),
          0,
          0,
          0,
          0,
          vis_flag
            | SWP_NOMOVE
            | SWP_NOSIZE
            | SWP_NOZORDER
            | SWP_NOACTIVATE
            | SWP_ASYNCWINDOWPOS,
        )
      };
    }
  }

  /// Makes the window opaque again if it was left fully transparent
  /// (`LWA_ALPHA` of 0). Returns whether the alpha was restored.
  pub(crate) fn restore_zero_alpha(&self) -> bool {
    if !self.has_window_style_ex(WS_EX_LAYERED) {
      return false;
    }

    let mut alpha = u8::MAX;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();

    let is_read = unsafe {
      GetLayeredWindowAttributes(
        self.hwnd(),
        None,
        Some(&raw mut alpha),
        Some(&raw mut flags),
      )
    }
    .is_ok();

    is_read
      && flags.contains(LWA_ALPHA)
      && !flags.contains(LWA_COLORKEY)
      && alpha == 0
      && self
        .set_transparency(&OpacityValue::from_alpha(u8::MAX))
        .is_ok()
  }

  /// Implements [`NativeWindowWindowsExt::stop_flashing`].
  pub(crate) fn stop_flashing(&self) {
    #[allow(clippy::cast_possible_truncation)]
    let flash_info = FLASHWINFO {
      cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
      hwnd: self.hwnd(),
      dwFlags: FLASHW_STOP,
      uCount: 0,
      dwTimeout: 0,
    };

    unsafe {
      let _ = FlashWindowEx(&raw const flash_info);
    }
  }

  /// Implements [`NativeWindowWindowsExt::mark_fullscreen`].
  pub(crate) fn mark_fullscreen(
    &self,
    fullscreen: bool,
  ) -> crate::Result<()> {
    COM_INIT.with(|com_init| -> crate::Result<()> {
      com_init.borrow_mut().with_retry(|com| {
        let taskbar_list = com.taskbar_list()?;

        unsafe {
          taskbar_list.MarkFullscreenWindow(self.hwnd(), fullscreen)
        }?;

        Ok(())
      })
    })
  }

  /// Implements [`NativeWindowWindowsExt::set_taskbar_visibility`].
  pub(crate) fn set_taskbar_visibility(
    &self,
    visible: bool,
  ) -> crate::Result<()> {
    COM_INIT.with(|com_init| -> crate::Result<()> {
      com_init.borrow_mut().with_retry(|com| {
        let taskbar_list = com.taskbar_list()?;

        if visible {
          unsafe { taskbar_list.AddTab(self.hwnd())? };
        } else {
          unsafe { taskbar_list.DeleteTab(self.hwnd())? };
        }

        Ok(())
      })
    })
  }

  /// Implements [`NativeWindowWindowsExt::add_window_style_ex`].
  pub(crate) fn add_window_style_ex(&self, style: WINDOW_EX_STYLE) {
    let current_style =
      unsafe { GetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE) };

    #[allow(clippy::cast_possible_wrap)]
    if current_style & style.0 as isize == 0 {
      let new_style = current_style | style.0 as isize;

      unsafe { SetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE, new_style) };
    }
  }

  /// Whether `handle` is already positioned according to `z_order_hwnd`.
  fn is_z_order_correct(handle: isize, z_order_hwnd: HWND) -> bool {
    if z_order_hwnd == HWND_TOPMOST {
      is_on_top(HWND(handle))
    } else if z_order_hwnd == HWND_NOTOPMOST {
      !is_topmost(HWND(handle))
    } else {
      z_order_hwnd.0 > 0 && is_directly_behind(HWND(handle), z_order_hwnd)
    }
  }

  /// Implements [`NativeWindowWindowsExt::set_z_order`].
  pub(crate) fn set_z_order(
    &self,
    z_order: &WindowZOrder,
  ) -> crate::Result<()> {
    let Some(z_order_hwnd) = self.insert_after(z_order) else {
      return Ok(());
    };

    if Self::is_z_order_correct(self.handle, z_order_hwnd) {
      return Ok(());
    }

    let flags = SWP_NOACTIVATE
      | SWP_NOCOPYBITS
      | SWP_ASYNCWINDOWPOS
      | SWP_SHOWWINDOW
      | SWP_NOMOVE
      | SWP_NOSIZE;

    unsafe { SetWindowPos(self.hwnd(), z_order_hwnd, 0, 0, 0, 0, flags) }?;

    // Z-order can sometimes still be incorrect after the above call.
    let handle = self.handle;
    task::spawn(async move {
      tokio::time::sleep(Duration::from_millis(10)).await;
      if !Self::is_z_order_correct(handle, z_order_hwnd) {
        let _ = unsafe {
          SetWindowPos(HWND(handle), z_order_hwnd, 0, 0, 0, 0, flags)
        };
      }
    });

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_title_bar_visibility`].
  pub(crate) fn set_title_bar_visibility(
    &self,
    visible: bool,
  ) -> crate::Result<()> {
    let style = unsafe { GetWindowLongPtrW(self.hwnd(), GWL_STYLE) };

    #[allow(clippy::cast_possible_wrap)]
    let new_style = if visible {
      style | (WS_DLGFRAME.0 as isize)
    } else {
      style & !(WS_DLGFRAME.0 as isize)
    };

    if new_style != style {
      unsafe {
        SetWindowLongPtrW(self.hwnd(), GWL_STYLE, new_style);
        SetWindowPos(
          self.hwnd(),
          HWND_NOTOPMOST,
          0,
          0,
          0,
          0,
          SWP_FRAMECHANGED
            | SWP_NOMOVE
            | SWP_NOSIZE
            | SWP_NOZORDER
            | SWP_NOOWNERZORDER
            | SWP_NOACTIVATE
            | SWP_NOCOPYBITS
            | SWP_NOSENDCHANGING
            | SWP_ASYNCWINDOWPOS,
        )?;
      }
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_border_color`].
  pub(crate) fn set_border_color(
    &self,
    color: Option<&Color>,
  ) -> crate::Result<()> {
    let bgr = match color {
      Some(color) => color.to_bgr(),
      None => DWMWA_COLOR_NONE,
    };

    unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmSetWindowAttribute(
        self.hwnd(),
        DWMWA_BORDER_COLOR,
        std::ptr::from_ref(&bgr).cast(),
        std::mem::size_of::<u32>() as u32,
      )?;
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_corner_style`].
  pub(crate) fn set_corner_style(
    &self,
    corner_style: &CornerStyle,
  ) -> crate::Result<()> {
    let corner_preference = match corner_style {
      CornerStyle::Default => DWMWCP_DEFAULT,
      CornerStyle::Square => DWMWCP_DONOTROUND,
      CornerStyle::Rounded => DWMWCP_ROUND,
      CornerStyle::SmallRounded => DWMWCP_ROUNDSMALL,
    };

    unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmSetWindowAttribute(
        self.hwnd(),
        DWMWA_WINDOW_CORNER_PREFERENCE,
        std::ptr::from_ref(&(corner_preference.0)).cast(),
        std::mem::size_of::<i32>() as u32,
      )?;
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_transparency`].
  pub(crate) fn set_transparency(
    &self,
    opacity_value: &OpacityValue,
  ) -> crate::Result<()> {
    // Make the window layered if it isn't already.
    self.add_window_style_ex(WS_EX_LAYERED);

    unsafe {
      SetLayeredWindowAttributes(
        self.hwnd(),
        None,
        opacity_value.to_alpha(),
        LWA_ALPHA,
      )?;
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::adjust_transparency`].
  pub(crate) fn adjust_transparency(
    &self,
    opacity_delta: &Delta<OpacityValue>,
  ) -> crate::Result<()> {
    let mut alpha = u8::MAX;
    let mut flag = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();

    unsafe {
      GetLayeredWindowAttributes(
        self.hwnd(),
        None,
        Some(&raw mut alpha),
        Some(&raw mut flag),
      )?;
    }

    if flag.contains(LWA_COLORKEY) {
      return Err(crate::Error::Platform(
        "Window uses color key for its transparency and cannot be adjusted."
          .to_string(),
      ));
    }

    let target_alpha = if opacity_delta.is_negative {
      alpha.saturating_sub(opacity_delta.inner.to_alpha())
    } else {
      alpha.saturating_add(opacity_delta.inner.to_alpha())
    };

    self.set_transparency(&OpacityValue::from_alpha(target_alpha))
  }

  /// Implements [`NativeWindowWindowsExt::layered_alpha_state`].
  #[allow(clippy::option_option)]
  pub(crate) fn layered_alpha_state(&self) -> Option<Option<u8>> {
    if !self.has_window_style_ex(WS_EX_LAYERED) {
      return Some(None);
    }

    let mut alpha = u8::MAX;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();

    let ok = unsafe {
      GetLayeredWindowAttributes(
        self.hwnd(),
        None,
        Some(&raw mut alpha),
        Some(&raw mut flags),
      )
    }
    .is_ok();

    if ok
      && !flags.contains(LWA_COLORKEY)
      && flags.contains(LWA_ALPHA)
      && alpha > 0
    {
      Some(Some(alpha))
    } else {
      None
    }
  }

  /// Implements [`NativeWindowWindowsExt::clear_transparency`].
  pub(crate) fn clear_transparency(&self) -> crate::Result<()> {
    if !self.has_window_style_ex(WS_EX_LAYERED) {
      return Ok(());
    }

    self.set_transparency(&OpacityValue::from_alpha(u8::MAX))?;

    // SAFETY: `hwnd` is a window handle, and reading its extended style
    // returns 0 if the window no longer exists.
    let style = unsafe { GetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE) };

    #[allow(clippy::cast_possible_wrap)]
    let new_style = style & !(WS_EX_LAYERED.0 as isize);

    // Per the `WS_EX_LAYERED` docs, the window needs to be repainted after
    // the style is removed.
    // SAFETY: `hwnd` is a window handle; both calls fail gracefully if the
    // window has since been destroyed.
    unsafe {
      SetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE, new_style);
      RedrawWindow(
        self.hwnd(),
        None,
        HRGN::default(),
        RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN,
      )
      .ok()?;
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::is_window_visible`].
  pub(crate) fn is_window_visible(&self) -> bool {
    unsafe { IsWindowVisible(self.hwnd()) }.as_bool()
  }

  /// Implements [`NativeWindowWindowsExt::has_acrylic_backdrop`].
  pub(crate) fn has_acrylic_backdrop(&self) -> bool {
    const DWMWA_SYSTEMBACKDROP_TYPE: DWMWINDOWATTRIBUTE =
      DWMWINDOWATTRIBUTE(38);
    const DWMSBT_TRANSIENTWINDOW: u32 = 3;

    let mut backdrop = 0u32;
    #[allow(clippy::cast_possible_truncation)]
    let ok = unsafe {
      DwmGetWindowAttribute(
        self.hwnd(),
        DWMWA_SYSTEMBACKDROP_TYPE,
        std::ptr::from_mut::<u32>(&mut backdrop).cast(),
        std::mem::size_of::<u32>() as u32,
      )
    }
    .is_ok();

    ok && backdrop == DWMSBT_TRANSIENTWINDOW
  }

  /// Implements [`NativeWindowWindowsExt::cloaked_reason`].
  pub(crate) fn cloaked_reason(&self) -> crate::Result<u32> {
    let mut cloaked = 0u32;

    unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmGetWindowAttribute(
        self.hwnd(),
        DWMWA_CLOAKED,
        std::ptr::from_mut::<u32>(&mut cloaked).cast(),
        std::mem::size_of::<u32>() as u32,
      )
    }?;

    Ok(cloaked)
  }

  /// Whether the window is cloaked. For some UWP apps, `WS_VISIBLE` will
  /// be present even if the window isn't actually visible. The
  /// `DWMWA_CLOAKED` attribute is used to check whether these apps are
  /// visible.
  fn is_cloaked(&self) -> crate::Result<bool> {
    Ok(self.cloaked_reason()? != 0)
  }
}

impl PartialEq for NativeWindow {
  fn eq(&self, other: &Self) -> bool {
    self.handle == other.handle
  }
}

impl Eq for NativeWindow {}

impl From<NativeWindow> for crate::NativeWindow {
  fn from(window: NativeWindow) -> Self {
    crate::NativeWindow { inner: window }
  }
}

/// Implements [`Dispatcher::visible_windows`].
pub(crate) fn visible_windows(
  _: &Dispatcher,
) -> crate::Result<Vec<crate::NativeWindow>> {
  let mut handles: Vec<isize> = Vec::new();

  #[allow(clippy::items_after_statements)]
  extern "system" fn visible_windows_proc(
    handle: HWND,
    data: LPARAM,
  ) -> BOOL {
    let handles = data.0 as *mut Vec<isize>;
    unsafe { (*handles).push(handle.0) };
    true.into()
  }

  unsafe {
    EnumWindows(
      Some(visible_windows_proc),
      LPARAM(std::ptr::from_mut(&mut handles) as _),
    )
  }?;

  Ok(
    handles
      .into_iter()
      .map(NativeWindow::new)
      .filter(|window| window.is_visible().unwrap_or(false))
      .map(Into::into)
      .collect(),
  )
}

/// Implements [`Dispatcher::focused_window`].
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn focused_window(
  _: &Dispatcher,
) -> crate::Result<crate::NativeWindow> {
  let handle = unsafe { GetForegroundWindow() };
  Ok(NativeWindow::new(handle.0).into())
}

/// Implements [`Dispatcher::window_from_point`].
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn window_from_point(
  point: &Point,
  _: &Dispatcher,
) -> crate::Result<Option<crate::NativeWindow>> {
  let point = POINT {
    x: point.x,
    y: point.y,
  };

  let handle = unsafe { WindowFromPoint(point) };
  if handle.0 == 0 {
    return Ok(None);
  }

  let root = unsafe { GetAncestor(handle, GA_ROOT) };
  if root.0 == 0 {
    return Ok(None);
  }

  Ok(Some(NativeWindow::new(root.0).into()))
}

/// Implements [`Dispatcher::reset_focus`].
pub(crate) fn reset_focus(_dispatcher: &Dispatcher) -> crate::Result<()> {
  desktop_window().focus()
}

/// Gets the `NativeWindow` instance of the desktop window.
///
/// This is the explorer.exe wallpaper window (i.e. "Progman"). If
/// explorer.exe isn't running, then default to the desktop window below
/// the wallpaper window.
#[must_use]
fn desktop_window() -> NativeWindow {
  let handle = match unsafe { GetShellWindow() } {
    HWND(0) => unsafe { GetDesktopWindow() },
    handle => handle,
  };

  NativeWindow::new(handle.0)
}

fn query_token_flag(
  token: HANDLE,
  class: TOKEN_INFORMATION_CLASS,
) -> Option<bool> {
  let mut value = 0u32;
  let mut length = 0u32;
  #[allow(clippy::cast_possible_truncation)]
  let result = unsafe {
    GetTokenInformation(
      token,
      class,
      Some((&raw mut value).cast()),
      std::mem::size_of::<u32>() as u32,
      &raw mut length,
    )
  };
  result.ok().map(|()| value != 0)
}

fn token_flag(
  process: HANDLE,
  class: TOKEN_INFORMATION_CLASS,
) -> Option<bool> {
  let mut token = HANDLE::default();
  unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }
    .ok()?;

  let flag = query_token_flag(token, class);
  let _ = unsafe { CloseHandle(token) };
  flag
}

fn is_verified_cross_process_child(
  container: isize,
  child: isize,
  child_is_window: bool,
  child_is_top_level: bool,
  back_parent: isize,
) -> bool {
  container != 0
    && child != 0
    && child != container
    && child_is_window
    && child_is_top_level
    && back_parent == container
}

fn is_target_out_of_reach(
  wm_has_reach: bool,
  target_elevated: Option<bool>,
  target_ui_access: Option<bool>,
) -> bool {
  if wm_has_reach {
    return false;
  }

  target_elevated != Some(false) || target_ui_access != Some(false)
}

const MAX_OWNER_WALK: usize = 32;
const MAX_Z_ORDER_WALK: usize = 64;

fn is_topmost(window: HWND) -> bool {
  let ex_style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) };
  #[allow(clippy::cast_possible_wrap)]
  let topmost = WS_EX_TOPMOST.0 as isize;
  (ex_style & topmost) != 0
}

fn is_owned_by(window: HWND, owner: HWND) -> bool {
  owner_chain_contains(window.0, owner.0, |hwnd| unsafe {
    GetWindow(HWND(hwnd), GW_OWNER).0
  })
}

fn owner_chain_contains(
  window: isize,
  target: isize,
  owner_of: impl Fn(isize) -> isize,
) -> bool {
  if target == 0 {
    return false;
  }

  let mut current = window;
  for _ in 0..MAX_OWNER_WALK {
    current = owner_of(current);
    if current == 0 {
      return false;
    }
    if current == target {
      return true;
    }
  }

  false
}

fn is_directly_behind(window: HWND, insert_after: HWND) -> bool {
  directly_behind_past_owned(
    window.0,
    insert_after.0,
    |hwnd| unsafe { GetWindow(HWND(hwnd), GW_HWNDPREV).0 },
    |hwnd| unsafe { GetWindow(HWND(hwnd), GW_OWNER).0 },
  )
}

fn directly_behind_past_owned(
  window: isize,
  insert_after: isize,
  prev_of: impl Fn(isize) -> isize,
  owner_of: impl Fn(isize) -> isize,
) -> bool {
  let mut above = window;
  for _ in 0..MAX_Z_ORDER_WALK {
    above = prev_of(above);
    if above == insert_after {
      return above != 0;
    }
    if above == 0 || !owner_chain_contains(above, window, &owner_of) {
      return false;
    }
  }

  false
}

fn is_on_top(window: HWND) -> bool {
  is_topmost(window)
    && on_top_past(
      window.0,
      |hwnd| unsafe { GetWindow(HWND(hwnd), GW_HWNDPREV).0 },
      |above| {
        let is_visible = unsafe { IsWindowVisible(HWND(above)) }.as_bool();
        !is_visible
          || NativeWindow::new(above).is_cloaked().unwrap_or(false)
          || is_owned_by(HWND(above), window)
      },
    )
}

fn on_top_past(
  window: isize,
  prev_of: impl Fn(isize) -> isize,
  leaves_on_top: impl Fn(isize) -> bool,
) -> bool {
  let mut above = window;
  for _ in 0..MAX_Z_ORDER_WALK {
    above = prev_of(above);
    if above == 0 {
      return true;
    }
    if !leaves_on_top(above) {
      return false;
    }
  }

  false
}

#[cfg(test)]
mod tests {
  use super::{
    directly_behind_past_owned, is_target_out_of_reach,
    is_verified_cross_process_child, on_top_past, owner_chain_contains,
  };

  fn owner_of(hwnd: isize) -> isize {
    match hwnd {
      3 => 2,
      2 => 1,
      5 => 6,
      6 => 5,
      _ => 0,
    }
  }

  fn prev_of(hwnd: isize) -> isize {
    match hwnd {
      3 => 10,
      2 => 3,
      1 => 2,
      11 => 1,
      _ => 0,
    }
  }

  #[test]
  fn finds_owners_up_the_chain_and_stops_on_cycles() {
    assert!(owner_chain_contains(3, 2, owner_of));
    assert!(owner_chain_contains(3, 1, owner_of));
    assert!(!owner_chain_contains(1, 3, owner_of));
    assert!(!owner_chain_contains(3, 4, owner_of));
    assert!(!owner_chain_contains(3, 3, owner_of));
    assert!(!owner_chain_contains(3, 0, owner_of));
    assert!(!owner_chain_contains(5, 7, owner_of));
  }

  #[test]
  fn window_counts_as_behind_past_owned_windows() {
    assert!(directly_behind_past_owned(1, 10, prev_of, owner_of));
    assert!(directly_behind_past_owned(11, 1, prev_of, owner_of));
    assert!(!directly_behind_past_owned(11, 10, prev_of, owner_of));
    assert!(!directly_behind_past_owned(2, 11, prev_of, owner_of));
    assert!(!directly_behind_past_owned(10, 0, prev_of, owner_of));
  }

  #[test]
  fn window_counts_as_on_top_past_windows_leaving_it_there() {
    assert!(on_top_past(1, prev_of, |above| above != 1));
    assert!(!on_top_past(11, prev_of, |above| above != 1));
    assert!(on_top_past(10, prev_of, |_| false));
  }

  #[test]
  fn target_out_of_reach_respects_wm_reach_elevation_and_ui_access() {
    // Elevated / UIAccess WM can always reach targets.
    assert!(!is_target_out_of_reach(true, Some(true), Some(true)));
    assert!(!is_target_out_of_reach(true, None, None));

    // Unelevated WM can only reach unelevated, non-UIAccess targets.
    assert!(!is_target_out_of_reach(false, Some(false), Some(false)));
    assert!(is_target_out_of_reach(false, Some(true), Some(false)));
    assert!(is_target_out_of_reach(false, Some(false), Some(true)));
    assert!(is_target_out_of_reach(false, Some(true), Some(true)));
    assert!(is_target_out_of_reach(false, None, Some(false)));
    assert!(is_target_out_of_reach(false, Some(false), None));
    assert!(is_target_out_of_reach(false, None, None));
  }

  #[test]
  fn verifies_bidirectional_top_level_cross_process_children() {
    assert!(is_verified_cross_process_child(10, 20, true, true, 10));
    assert!(!is_verified_cross_process_child(0, 20, true, true, 0));
    assert!(!is_verified_cross_process_child(10, 0, true, true, 10));
    assert!(!is_verified_cross_process_child(10, 10, true, true, 10));
    assert!(!is_verified_cross_process_child(10, 20, false, true, 10));
    assert!(!is_verified_cross_process_child(10, 20, true, false, 10));
    assert!(!is_verified_cross_process_child(10, 20, true, true, 30));
  }
}
