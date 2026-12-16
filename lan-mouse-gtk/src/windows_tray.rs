//! Windows notification-area ("system tray") icon and the "close / minimize
//! to tray" behaviour of the main window.
//!
//! The icon lives on the GTK thread. tray-icon creates a hidden message
//! window on the thread that builds the icon, and GDK's Win32 backend
//! dispatches every message queued for its thread (`PeekMessage` with a null
//! HWND), so the tray's window procedure runs from inside the GTK main loop.
//! The tray and menu event handlers only forward events into a channel that
//! a local future drains: no GTK object is touched from the window procedure
//! and no polling timer is needed.
//!
//! If the icon cannot be created the window behaves as before (closing it
//! quits), so it can never end up hidden with no way to bring it back.

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use adw::prelude::*;
use gtk::{gdk, glib, glib::clone};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use windows_sys::Win32::UI::{Input::KeyboardAndMouse::GetDoubleClickTime, WindowsAndMessaging};

use crate::{gui_settings::GuiSettings, window::Window};

/// 32x32 RGBA rendering of `resources/de.feschber.LanMouse.svg`, generated with
/// librsvg 2.63 (from the gvsbuild GTK bundle):
/// `rsvg-convert -w 32 -h 32 -o tray-icon-32.png de.feschber.LanMouse.svg`
const ICON_PNG: &[u8] = include_bytes!("../resources/tray-icon-32.png");

const MENU_SHOW: &str = "show";
const MENU_HIDE: &str = "hide";
const MENU_QUIT: &str = "quit";

#[derive(Debug)]
enum TrayCommand {
    Click(Instant),
    DoubleClick(Instant),
    Show,
    Hide,
    Quit,
}

/// Creates the tray icon, wires the window's close / minimize behaviour and
/// the settings switches, and presents the window unless it should start
/// hidden.
pub(crate) fn setup(
    app: &adw::Application,
    window: &Window,
    config_dir: &Path,
    start_minimized: bool,
) {
    let (tx, rx) = async_channel::unbounded();
    let tray = match create_tray(tx) {
        Ok(tray) => tray,
        Err(e) => {
            log::warn!("could not create tray icon: {e}; closing the window will quit Lan Mouse");
            window.present();
            return;
        }
    };

    // Dropping the icon removes it from the notification area. Do that on
    // shutdown so no stale icon is left behind until the user hovers it.
    let tray = Rc::new(RefCell::new(Some(tray)));
    app.connect_shutdown(move |_| {
        tray.borrow_mut().take();
    });

    let settings = Rc::new(Cell::new(GuiSettings::load(config_dir)));

    window.connect_close_request(clone!(
        #[strong]
        settings,
        move |window| {
            if settings.get().close_to_tray {
                window.set_visible(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    ));

    // The toplevel surface only exists once the window is realized, which
    // happens on first show (possibly much later with start_minimized).
    window.connect_realize(clone!(
        #[strong]
        settings,
        move |window| watch_minimize(window, settings.clone())
    ));

    add_settings_rows(window, &settings, config_dir);

    glib::spawn_future_local(clone!(
        #[weak]
        app,
        #[weak]
        window,
        async move {
            let double_click = Duration::from_millis(unsafe { GetDoubleClickTime() }.into());
            let mut last_double_click: Option<Instant> = None;
            while let Ok(cmd) = rx.recv().await {
                log::debug!("tray: {cmd:?}");
                match cmd {
                    TrayCommand::Click(at) => {
                        // A double click arrives as click, double click,
                        // click. The first click toggles, the double click
                        // shows, and the trailing click is ignored, so a
                        // double click always leaves the window shown.
                        if last_double_click
                            .is_some_and(|dc| at.saturating_duration_since(dc) < double_click)
                        {
                            continue;
                        }
                        toggle(&window);
                    }
                    TrayCommand::DoubleClick(at) => {
                        last_double_click = Some(at);
                        show(&window);
                    }
                    TrayCommand::Show => show(&window),
                    TrayCommand::Hide => window.set_visible(false),
                    TrayCommand::Quit => app.activate_action("quit", None),
                }
            }
        }
    ));

    if start_minimized || settings.get().start_minimized {
        log::info!("starting minimized to the tray");
    } else {
        window.present();
    }
}

fn create_tray(
    tx: async_channel::Sender<TrayCommand>,
) -> Result<TrayIcon, Box<dyn std::error::Error>> {
    // tray-icon silently waits for Explorer's "TaskbarCreated" broadcast if
    // the notification area is missing; we'd rather fall back to a normal
    // window than hide into a tray that may never appear.
    if !taskbar_present() {
        return Err("the Windows taskbar (explorer.exe) is not running".into());
    }

    let menu = Menu::new();
    menu.append_items(&[
        &MenuItem::with_id(MENU_SHOW, "Show Lan Mouse", true, None),
        &MenuItem::with_id(MENU_HIDE, "Hide to tray", true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id(MENU_QUIT, "Quit Lan Mouse", true, None),
    ])?;

    let tray = TrayIconBuilder::new()
        .with_icon(load_icon()?)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;

    // tray-icon 0.28 tolerates a failed NIM_ADD while waiting for Explorer.
    // Setting the tooltip checks NIM_MODIFY and fails for an unregistered
    // icon, before we install any handlers that could hide the window.
    tray.set_tooltip(Some("Lan Mouse"))?;
    log::debug!("Windows tray icon registration confirmed");

    // Both handlers run synchronously inside the tray's window procedure on
    // the GTK thread; they must only forward. The channel is unbounded, so
    // try_send only fails once the receiving future is gone (on shutdown).
    let tray_tx = tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        let cmd = match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => TrayCommand::Click(Instant::now()),
            TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => TrayCommand::DoubleClick(Instant::now()),
            _ => return,
        };
        let _ = tray_tx.try_send(cmd);
    }));
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let cmd = match event.id.0.as_str() {
            MENU_SHOW => TrayCommand::Show,
            MENU_HIDE => TrayCommand::Hide,
            MENU_QUIT => TrayCommand::Quit,
            _ => return,
        };
        let _ = tx.try_send(cmd);
    })));

    Ok(tray)
}

fn taskbar_present() -> bool {
    let class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    // SAFETY: `class` is a valid, NUL-terminated UTF-16 string that outlives the call.
    let hwnd = unsafe { WindowsAndMessaging::FindWindowW(class.as_ptr(), std::ptr::null()) };
    !hwnd.is_null()
}

fn load_icon() -> Result<Icon, Box<dyn std::error::Error>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("tray icon too large")?];
    let info = reader.next_frame(&mut buf)?;
    if info.color_type != png::ColorType::Rgba {
        return Err(format!("tray icon must be RGBA, is {:?}", info.color_type).into());
    }
    buf.truncate(info.buffer_size());
    Ok(Icon::from_rgba(buf, info.width, info.height)?)
}

fn is_minimized(window: &Window) -> bool {
    window
        .surface()
        .and_downcast::<gdk::Toplevel>()
        .is_some_and(|t| t.state().contains(gdk::ToplevelState::MINIMIZED))
}

fn show(window: &Window) {
    window.unminimize();
    window.present();
}

fn toggle(window: &Window) {
    if window.is_visible() && !is_minimized(window) {
        window.set_visible(false);
    } else {
        show(window);
    }
}

/// Hides the window to the tray when it gets minimized and
/// `minimize_to_tray` is on.
fn watch_minimize(window: &Window, settings: Rc<Cell<GuiSettings>>) {
    let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() else {
        log::warn!("main window has no toplevel surface; minimize to tray unavailable");
        return;
    };
    let window = window.downgrade();
    toplevel.connect_state_notify(move |toplevel| {
        if !toplevel.state().contains(gdk::ToplevelState::MINIMIZED)
            || !settings.get().minimize_to_tray
        {
            return;
        }
        // Don't hide from within GDK's state update; re-check once idle in
        // case the window was restored in the meantime.
        let window = window.clone();
        glib::idle_add_local_once(move || {
            if let Some(window) = window.upgrade() {
                if is_minimized(&window) {
                    window.set_visible(false);
                }
            }
        });
    });
}

/// Adds switches for the tray settings to the "General" group. Each change
/// is written to `gui.toml` immediately.
fn add_settings_rows(window: &Window, settings: &Rc<Cell<GuiSettings>>, config_dir: &Path) {
    type Field = fn(&mut GuiSettings) -> &mut bool;
    let rows: [(&str, &str, Field); 3] = [
        (
            "close to tray",
            "the close button hides the window to the tray",
            |s| &mut s.close_to_tray,
        ),
        (
            "minimize to tray",
            "minimizing hides the window to the tray",
            |s| &mut s.minimize_to_tray,
        ),
        ("start minimized", "start hidden in the tray", |s| {
            &mut s.start_minimized
        }),
    ];
    let config_dir: Rc<PathBuf> = Rc::new(config_dir.to_owned());
    for (title, subtitle, field) in rows {
        let switch = gtk::Switch::builder()
            .valign(gtk::Align::Center)
            .active(*field(&mut settings.get()))
            .build();
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(subtitle)
            .build();
        row.add_suffix(&switch);
        row.set_activatable_widget(Some(&switch));
        switch.connect_active_notify(clone!(
            #[strong]
            settings,
            #[strong]
            config_dir,
            #[weak]
            window,
            move |switch| {
                let mut s = settings.get();
                *field(&mut s) = switch.is_active();
                settings.set(s);
                if let Err(e) = s.save(&config_dir) {
                    log::warn!("could not save {:?}: {e}", GuiSettings::path(&config_dir));
                    window.show_toast(&format!("could not save GUI settings: {e}"));
                }
            }
        ));
        window.add_general_row(&row);
    }
}
