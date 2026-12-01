//! Close to the tray: Dancord's icon by the clock keeps it running with the window closed, so calls carry on and it
//! still rings. Left-click (or Open Dancord) brings the window back; Quit Dancord really quits.

use eframe::egui;
use std::sync::atomic::{AtomicU8, Ordering};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// What the tray last asked for, taken by the app's logic: nothing, show the window, or quit.
static WANT: AtomicU8 = AtomicU8::new(NOTHING);
pub const NOTHING: u8 = 0;
pub const SHOW: u8 = 1;
pub const QUIT: u8 = 2;

/// The tray's latest request, cleared.
pub fn take() -> u8 { WANT.swap(NOTHING, Ordering::SeqCst) }

/// Puts the icon by the clock (keep the returned icon alive: dropping it removes it). The handlers run on Windows'
/// side; they only note the request and wake the app, which handles it in its next pass.
pub fn install(ctx: &egui::Context) -> Option<TrayIcon> {
    let (open, quit) = (MenuItem::new("Open Dancord", true, None), MenuItem::new("Quit Dancord", true, None));
    let menu = Menu::with_items(&[&open, &PredefinedMenuItem::separator(), &quit]).ok()?;
    let (open_id, quit_id, c) = (open.id().clone(), quit.id().clone(), ctx.clone());
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        let want = if e.id == quit_id { QUIT } else if e.id == open_id { SHOW } else { return };
        WANT.store(want, Ordering::SeqCst);
        c.request_repaint();
    })));
    let c = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            WANT.store(SHOW, Ordering::SeqCst);
            c.request_repaint();
        }
    }));
    let icon = Icon::from_rgba(crate::logo::logo_rgba(32), 32, 32).ok()?;
    TrayIconBuilder::new().with_icon(icon).with_tooltip("Dancord").with_menu(Box::new(menu)).with_menu_on_left_click(false).build().ok()
}
