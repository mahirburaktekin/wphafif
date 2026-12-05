//! Window controls for our own title bar: moving, resizing, minimizing,
//! maximizing and closing a window that has no system frame.

use std::path::PathBuf;

use slint::ComponentHandle;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::winit::window::ResizeDirection;
use slint::winit_030::{EventResult, WinitWindowAccessor};

use crate::AppWindow;

/// Calls `dropped` with each file dropped on the window, shows a hint while
/// files are dragged over it, and tracks whether the window is in front.
pub fn watch(app: &AppWindow, dropped: impl Fn(PathBuf) + 'static) {
    let weak = app.as_weak();
    app.window().on_winit_window_event(move |_, event| {
        let Some(app) = weak.upgrade() else { return EventResult::Propagate };
        match event {
            WindowEvent::HoveredFile(_) => app.set_drop_hover(true),
            WindowEvent::HoveredFileCancelled => app.set_drop_hover(false),
            WindowEvent::Focused(focused) => {
                crate::ui::FOCUSED.store(*focused, std::sync::atomic::Ordering::Relaxed);
            }
            WindowEvent::DroppedFile(path) => {
                app.set_drop_hover(false);
                dropped(path.clone());
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

fn direction(side: &str) -> Option<ResizeDirection> {
    Some(match side {
        "n" => ResizeDirection::North,
        "s" => ResizeDirection::South,
        "e" => ResizeDirection::East,
        "w" => ResizeDirection::West,
        "ne" => ResizeDirection::NorthEast,
        "nw" => ResizeDirection::NorthWest,
        "se" => ResizeDirection::SouthEast,
        "sw" => ResizeDirection::SouthWest,
        _ => return None,
    })
}

pub fn install(app: &AppWindow) {
    let weak = app.as_weak();
    app.on_start_drag(move || {
        if let Some(app) = weak.upgrade() {
            app.window().with_winit_window(|w| {
                let _ = w.drag_window();
            });
        }
    });
    let weak = app.as_weak();
    app.on_start_resize(move |side| {
        let Some(dir) = direction(&side) else { return };
        if let Some(app) = weak.upgrade() {
            app.window().with_winit_window(|w| {
                let _ = w.drag_resize_window(dir);
            });
        }
    });
    let weak = app.as_weak();
    app.on_minimize(move || {
        if let Some(app) = weak.upgrade() {
            app.window().set_minimized(true);
        }
    });
    let weak = app.as_weak();
    app.on_toggle_maximize(move || {
        if let Some(app) = weak.upgrade() {
            let maximized = !app.window().is_maximized();
            app.window().set_maximized(maximized);
            app.set_is_maximized(maximized);
        }
    });
    let weak = app.as_weak();
    app.on_close_window(move || {
        if let Some(app) = weak.upgrade() {
            let _ = app.hide();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_names() {
        assert_eq!(direction("se"), Some(ResizeDirection::SouthEast));
        assert_eq!(direction("n"), Some(ResizeDirection::North));
        assert_eq!(direction("x"), None);
    }
}
