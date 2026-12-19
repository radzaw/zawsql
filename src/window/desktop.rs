//! The window on Windows (WebView2) and macOS (WKWebView).

use super::{Action, Answer, Command, Dialog, HEIGHT, MIN_HEIGHT, MIN_WIDTH, Setup, TITLE, WIDTH, ask_to_close};
use std::time::Instant;
use tao::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy};
use tao::monitor::MonitorHandle;
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Window, WindowBuilder};
use wry::{NewWindowResponse, PermissionResponse, WebContext, WebViewBuilder};

/// Lets other threads ask something of the window.
#[derive(Clone)]
pub struct Remote(EventLoopProxy<Command>);

impl Remote {
    pub fn send(&self, command: Command) {
        let _ = self.0.send_event(command); // fails when the window is closed
    }
}

/// Shows the window and returns when it is closed. `opened` is called once it exists. An error means that nothing was
/// shown.
pub fn run(setup: Setup, opened: impl FnOnce(Remote)) -> Result<(), String> {
    let Setup { url, mut page, zoom, data_dir } = setup;
    let mut events = EventLoopBuilder::<Command>::with_user_event().build();
    let window = hidden_window(&events)?;
    let remote = Remote(events.create_proxy());

    let mut context = WebContext::new(Some(data_dir));
    let (messages, sender) = (remote.clone(), page.site.clone());
    let site = page.site.clone();
    // Without a web view this fails, and the window, still hidden, goes away again.
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_initialization_script_for_main_only(site.bridge("message => window.ipc.postMessage(message)"), true)
        .with_ipc_handler(move |request| {
            // Only the app's own page may ask for something.
            if sender.includes(&request.uri().to_string()) {
                messages.send(Command::Message(request.into_body()));
            }
        })
        .with_navigation_handler(move |url| site.may_show(&url))
        .with_new_window_req_handler(|url, _| {
            super::open_in_browser(&url);
            NewWindowResponse::Deny
        })
        .with_permission_handler(|_| PermissionResponse::Allow) // the only page there is: clipboard, several downloads
        .with_devtools(false)
        .with_clipboard(true)
        .with_hotkeys_zoom(true) // the page takes Ctrl+wheel and pinching over for its zoom preference
        .with_url(url)
        .build(&window)
        .map_err(|e| e.to_string())?;
    let _ = view.zoom(zoom);
    window.set_visible(true);
    window.set_focus();
    opened(remote);

    // Dialogs run beside the window's event loop, which therefore never waits for anything.
    events.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                if page.closes_now(Instant::now()) || view.evaluate_script(ask_to_close()).is_err() {
                    *flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent { event: WindowEvent::Destroyed, .. } | Event::UserEvent(Command::Close) => *flow = ControlFlow::Exit,
            Event::UserEvent(Command::Dialog(dialog, reply)) => {
                let _ = reply.send(show(&window, dialog));
            }
            Event::UserEvent(Command::Message(message)) => match page.on_message(&message) {
                Action::Close => *flow = ControlFlow::Exit,
                Action::DarkTitleBar(dark) => dark_title_bar(&window, dark),
                Action::Zoom(factor) => {
                    let _ = view.zoom(factor);
                }
                Action::Nothing => {}
            },
            _ => {}
        }
    });
    // What follows (closing the connections) may take a moment.
    window.set_visible(false);
    Ok(())
}

fn hidden_window(events: &EventLoop<Command>) -> Result<Window, String> {
    let monitor = events.primary_monitor().or_else(|| events.available_monitors().next());
    let size = LogicalSize::new(f64::from(WIDTH), f64::from(HEIGHT));
    let area = monitor.as_ref().map(|m| (work_area(m), m.scale_factor()));
    let small = area.as_ref().is_some_and(|((_, area), scale)| {
        let area = area.to_logical::<f64>(*scale);
        area.width < size.width || area.height < size.height
    });
    #[cfg(target_os = "macos")]
    set_menu();
    let builder = WindowBuilder::new()
        .with_title(TITLE)
        .with_inner_size(size)
        .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT))
        .with_maximized(small)
        .with_visible(false);
    #[cfg(windows)]
    let builder = {
        use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
        let icon = || tao::window::Icon::from_resource(1, None).ok(); // see build.rs
        builder.with_window_icon(icon()).with_taskbar_icon(icon())
    };
    let window = builder.build(events).map_err(|e| e.to_string())?;
    if let Some(((corner, area), _)) = area.filter(|_| !small) {
        let outer = window.outer_size();
        let middle = |start: i32, space: u32, size: u32| start + (space.saturating_sub(size) / 2) as i32;
        window.set_outer_position(PhysicalPosition::new(middle(corner.x, area.width, outer.width), middle(corner.y, area.height, outer.height)));
    }
    Ok(window)
}

/// Opens a file dialog above the window. On Windows it gets a (COM single-threaded) thread of its own; on macOS it is
/// a sheet of the window, run by its event loop. Either way the request that asked waits, not this thread.
fn show(window: &Window, dialog: Dialog) -> Answer {
    let new = |title: &str| rfd::AsyncFileDialog::new().set_parent(window).set_title(title).set_directory(super::start_folder());
    match dialog {
        Dialog::Open { extensions, multiple } => {
            let mut d = new("Open");
            // macOS can't switch between filters when opening: every file is allowed, as with "All files".
            if cfg!(windows) && !extensions.is_empty() {
                d = d.add_filter("Supported files", &extensions);
            }
            if cfg!(windows) {
                d = d.add_filter("All files", &["*"]);
            }
            if multiple {
                let files = d.pick_files();
                Box::pin(async { files.await.unwrap_or_default().into_iter().map(Into::into).collect() })
            } else {
                let file = d.pick_file();
                Box::pin(async { file.await.map(Into::into).into_iter().collect() })
            }
        }
        Dialog::Save { description, extension } => {
            let mut d = new("Save as");
            if !extension.is_empty() {
                d = d.add_filter(description, &[extension]);
            }
            if cfg!(windows) {
                d = d.add_filter("All files", &["*"]);
            }
            let file = d.save_file();
            Box::pin(async { file.await.map(Into::into).into_iter().collect() })
        }
    }
}

/// The part of a screen that the taskbar leaves free.
#[cfg(windows)]
fn work_area(monitor: &MonitorHandle) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    use tao::platform::windows::MonitorHandleExtWindows;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `info` is valid and has its size set; a monitor that is gone makes the call fail.
    if unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &mut info) } == 0 {
        return (monitor.position(), monitor.size());
    }
    let r = info.rcWork;
    (PhysicalPosition::new(r.left, r.top), PhysicalSize::new((r.right - r.left) as u32, (r.bottom - r.top) as u32))
}

/// The part of a screen that the menu bar and the Dock leave free.
#[cfg(target_os = "macos")]
fn work_area(monitor: &MonitorHandle) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    let screens = MainThreadMarker::new().map(NSScreen::screens);
    // The first screen is the primary one. Its origin is at the bottom left; the window's position counts from the top.
    let Some(screen) = screens.and_then(|s| s.firstObject()) else { return (monitor.position(), monitor.size()) };
    let (all, free) = (screen.frame(), screen.visibleFrame());
    let top = all.size.height - (free.origin.y + free.size.height);
    let scale = monitor.scale_factor();
    (tao::dpi::LogicalPosition::new(free.origin.x, top).to_physical(scale), LogicalSize::new(free.size.width, free.size.height).to_physical(scale))
}

#[cfg(windows)]
fn dark_title_bar(window: &Window, dark: bool) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    let on = i32::from(dark);
    // SAFETY: the attribute is a 32-bit BOOL. Windows 10 before 20H1 doesn't know it and returns an error.
    unsafe { DwmSetWindowAttribute(window.hwnd() as _, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&raw const on).cast(), size_of::<i32>() as u32) };
}

#[cfg(target_os = "macos")]
fn dark_title_bar(_window: &Window, _dark: bool) {
    // Follows the system; changing it would also change what the page sees as the system's theme.
}

/// The menu bar. macOS sends Cmd+C, Cmd+V and the like to the page through menu items only. Quitting goes the way of
/// the close button, so the page is asked.
#[cfg(target_os = "macos")]
fn set_menu() {
    use objc2::runtime::Sel;
    use objc2::{MainThreadMarker, MainThreadOnly, sel};
    use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    let Some(main) = MainThreadMarker::new() else { return };
    let bar = NSMenu::new(main);
    let add = |title: &str, items: &[(&str, Sel, &str)]| {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(main), &NSString::from_str(title));
        for (title, action, key) in items {
            // SAFETY: the actions are standard ones that the window or the web view responds to.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(main),
                    &NSString::from_str(title),
                    Some(*action),
                    &NSString::from_str(&key.to_lowercase()),
                )
            };
            if key.chars().all(|k| k.is_ascii_uppercase()) {
                item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
            }
            menu.addItem(&item);
        }
        let holder = NSMenuItem::new(main);
        holder.setSubmenu(Some(&menu));
        bar.addItem(&holder);
    };
    add(TITLE, &[("Hide ZawSQL", sel!(hide:), "h"), ("Quit ZawSQL", sel!(performClose:), "q")]);
    add(
        "Edit",
        &[
            ("Undo", sel!(undo:), "z"),
            ("Redo", sel!(redo:), "Z"),
            ("Cut", sel!(cut:), "x"),
            ("Copy", sel!(copy:), "c"),
            ("Paste", sel!(paste:), "v"),
            ("Select All", sel!(selectAll:), "a"),
        ],
    );
    add("Window", &[("Minimize", sel!(performMiniaturize:), "m"), ("Close", sel!(performClose:), "w")]);
    NSApplication::sharedApplication(main).setMainMenu(Some(&bar));
}
