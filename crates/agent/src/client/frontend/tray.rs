//! System tray icon and menu.

use muda::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::client::frontend::icon::tray_icon_image;

/// Action produced by polling tray/menu events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    OpenDashboard,
    Quit,
}

/// Handles needed to keep the tray alive and to match menu item IDs.
pub struct Handles {
    /// Kept alive for as long as the tray icon should be shown; dropping it
    /// removes the icon.
    pub tray: Option<TrayIcon>,
    pub open_item_id: MenuId,
    pub quit_item_id: MenuId,
}

/// Build the tray icon and its right-click menu.
pub fn build(tooltip: &str) -> Handles {
    #[cfg(target_os = "linux")]
    {
        // tray-icon on Linux requires a GTK main loop on the same thread that
        // creates the AppIndicator. iced owns the process main thread with its
        // winit loop, so run the tray on its own GTK thread. Menu click events
        // still arrive on muda's global receiver polled by the iced UI.
        let (tx, rx) = std::sync::mpsc::channel();
        let tooltip = tooltip.to_string();
        std::thread::spawn(move || {
            if let Err(e) = gtk::init() {
                tracing::warn!("failed to initialize GTK for tray icon: {}", e);
                let _ = tx.send(None);
                return;
            }
            let open_item = MenuItem::new("Open Dashboard", true, None);
            let quit_item = MenuItem::new("Quit AuditReady", true, None);
            let ids = (open_item.id().clone(), quit_item.id().clone());
            let menu = Menu::new();
            let _ = menu.append(&open_item);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&quit_item);
            let tray = TrayIconBuilder::new()
                .with_tooltip(&tooltip)
                .with_icon(tray_icon_image())
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| tracing::warn!("failed to create tray icon: {}", e))
                .ok();
            let _ = tx.send(Some(ids));
            gtk::main();
            drop(tray);
        });
        let (open_item_id, quit_item_id) = rx
            .recv()
            .ok()
            .flatten()
            .expect("failed to initialize GTK tray icon");
        return Handles {
            tray: None,
            open_item_id,
            quit_item_id,
        };
    }

    #[cfg(not(target_os = "linux"))]
    {
        let open_item = MenuItem::new("Open Dashboard", true, None);
        let quit_item = MenuItem::new("Quit AuditReady", true, None);
        let open_item_id = open_item.id().clone();
        let quit_item_id = quit_item.id().clone();

        let menu = Menu::new();
        let _ = menu.append(&open_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let tray = TrayIconBuilder::new()
            .with_tooltip(tooltip)
            .with_icon(tray_icon_image())
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| tracing::warn!("failed to create tray icon: {}", e))
            .ok();

        Handles {
            tray,
            open_item_id,
            quit_item_id,
        }
    }
}

/// Update the tooltip shown when hovering the tray icon.
pub fn set_tooltip(tray: &TrayIcon, tooltip: &str) {
    let _ = tray.set_tooltip(Some(tooltip));
}

/// Non-blocking poll of menu and tray click events.
pub fn poll(open_item_id: &MenuId, quit_item_id: &MenuId) -> Option<Action> {
    if let Ok(event) = MenuEvent::receiver().try_recv() {
        if event.id == *open_item_id {
            return Some(Action::OpenDashboard);
        } else if event.id == *quit_item_id {
            return Some(Action::Quit);
        }
    }

    if let Ok(TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    }) = TrayIconEvent::receiver().try_recv()
    {
        return Some(Action::OpenDashboard);
    }

    None
}
