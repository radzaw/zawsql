//! The window on Linux: GTK 3 and WebKitGTK, loaded at run time, so that the app starts (and uses a browser window)
//! on systems without them.

use super::{Action, Answer, Command, Dialog, HEIGHT, MIN_HEIGHT, MIN_WIDTH, Page, Setup, TITLE, WIDTH, ask_to_close};
use libloading::Library;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr, c_char, c_double, c_int, c_uint, c_ulong, c_void};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Arc, mpsc};
use std::time::Instant;
use tokio::sync::oneshot;

/// A GObject or another object of the libraries.
type Object = *mut c_void;
type Text = *const c_char;
/// gboolean.
type Bool = c_int;

/// Declares the functions the window uses and how to find them in the library.
macro_rules! functions {
    ($($name:ident: fn($($arg:ty),* $(; $dots:tt)?) $(-> $ret:ty)?;)*) => {
        #[allow(non_snake_case)]
        struct Api { $($name: unsafe extern "C" fn($($arg),* $(, $dots)?) $(-> $ret)?,)* }

        impl Api {
            /// # Safety
            /// `lib` must be WebKitGTK, and stay loaded as long as the functions are used.
            unsafe fn find(lib: &Library) -> Result<Api, String> {
                // SAFETY: the signatures are those of the headers of GLib, GTK 3 and WebKitGTK 4.0 / 4.1.
                unsafe { Ok(Api { $($name: *lib.get(stringify!($name)).map_err(|e| e.to_string())?,)* }) }
            }
        }
    };
}

// All of them are found through WebKitGTK, which brings along the GTK, GLib and JavaScriptCore it was built for.
functions! {
    g_free: fn(*mut c_void);
    g_idle_add: fn(unsafe extern "C" fn(*mut c_void) -> Bool, *mut c_void) -> c_uint;
    g_object_unref: fn(Object);
    g_set_prgname: fn(Text);
    g_signal_connect_data: fn(Object, Text, *const c_void, *mut c_void, *const c_void, c_int) -> c_ulong;
    g_slist_free: fn(*mut List);
    gdk_display_get_default: fn() -> Object;
    gdk_display_get_monitor: fn(Object, c_int) -> Object;
    gdk_display_get_primary_monitor: fn(Object) -> Object;
    gdk_monitor_get_workarea: fn(Object, *mut Rectangle);
    gdk_pixbuf_loader_close: fn(Object, *mut *mut c_void) -> Bool;
    gdk_pixbuf_loader_get_pixbuf: fn(Object) -> Object;
    gdk_pixbuf_loader_new: fn() -> Object;
    gdk_pixbuf_loader_write: fn(Object, *const u8, usize, *mut *mut c_void) -> Bool;
    gtk_container_add: fn(Object, Object);
    gtk_file_chooser_add_filter: fn(Object, Object);
    gtk_file_chooser_get_filenames: fn(Object) -> *mut List;
    gtk_file_chooser_native_new: fn(Text, Object, c_int, Text, Text) -> Object;
    gtk_file_chooser_set_current_folder: fn(Object, Text) -> Bool;
    gtk_file_chooser_set_do_overwrite_confirmation: fn(Object, Bool);
    gtk_file_chooser_set_select_multiple: fn(Object, Bool);
    gtk_file_filter_add_pattern: fn(Object, Text);
    gtk_file_filter_new: fn() -> Object;
    gtk_file_filter_set_name: fn(Object, Text);
    gtk_init_check: fn(*mut c_int, *mut *mut *mut c_char) -> Bool;
    gtk_main: fn();
    gtk_main_quit: fn();
    gtk_native_dialog_set_modal: fn(Object, Bool);
    gtk_native_dialog_show: fn(Object);
    gtk_widget_destroy: fn(Object);
    gtk_widget_grab_focus: fn(Object);
    gtk_widget_set_size_request: fn(Object, c_int, c_int);
    gtk_widget_show_all: fn(Object);
    gtk_window_maximize: fn(Object);
    gtk_window_new: fn(c_int) -> Object;
    gtk_window_set_default_size: fn(Object, c_int, c_int);
    gtk_window_set_icon: fn(Object, Object);
    gtk_window_set_position: fn(Object, c_int);
    gtk_window_set_title: fn(Object, Text);
    jsc_value_to_string: fn(Object) -> *mut c_char;
    webkit_javascript_result_get_js_value: fn(Object) -> Object;
    webkit_navigation_action_get_request: fn(Object) -> Object;
    webkit_navigation_policy_decision_get_navigation_action: fn(Object) -> Object;
    webkit_permission_request_allow: fn(Object);
    webkit_policy_decision_ignore: fn(Object);
    webkit_settings_set_enable_developer_extras: fn(Object, Bool);
    webkit_settings_set_javascript_can_access_clipboard: fn(Object, Bool);
    webkit_uri_request_get_uri: fn(Object) -> Text;
    webkit_user_content_manager_add_script: fn(Object, Object);
    webkit_user_content_manager_register_script_message_handler: fn(Object, Text) -> Bool;
    webkit_user_script_new: fn(Text, c_int, c_int, *const Text, *const Text) -> Object;
    webkit_web_context_new_with_website_data_manager: fn(Object) -> Object;
    webkit_web_view_get_settings: fn(Object) -> Object;
    webkit_web_view_get_uri: fn(Object) -> Text;
    webkit_web_view_get_user_content_manager: fn(Object) -> Object;
    webkit_web_view_load_uri: fn(Object, Text);
    webkit_web_view_new_with_context: fn(Object) -> Object;
    webkit_web_view_run_javascript: fn(Object, Text, Object, *const c_void, *mut c_void);
    webkit_web_view_set_zoom_level: fn(Object, c_double);
    webkit_website_data_manager_new: fn(Text; ...) -> Object;
}

#[repr(C)]
#[derive(Default)]
struct Rectangle {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
}

/// GSList.
#[repr(C)]
struct List {
    data: *mut c_void,
    next: *mut List,
}

const WINDOW_TOPLEVEL: c_int = 0;
const POSITION_CENTER: c_int = 1;
const CHOOSER_OPEN: c_int = 0;
const CHOOSER_SAVE: c_int = 1;
const RESPONSE_ACCEPT: c_int = -3;
const DECISION_NAVIGATION: c_int = 0;
const DECISION_NEW_WINDOW: c_int = 1;
const FRAMES_TOP: c_int = 1;
const AT_DOCUMENT_START: c_int = 0;

/// Name of the page's message handler.
const HANDLER: &CStr = c"zawsql";

/// Everything the callbacks of the window need. There is one window per process and it is never freed, so pointers
/// to it are always valid; only the main thread uses it.
struct Ui {
    api: Api,
    window: Object,
    view: Object,
    page: RefCell<Page>,
    commands: mpsc::Receiver<Command>,
    /// Open file dialogs, and who waits for them.
    dialogs: RefCell<HashMap<Object, oneshot::Sender<Vec<PathBuf>>>>,
}

/// Lets other threads ask something of the window.
#[derive(Clone)]
pub struct Remote(Arc<RemoteInner>);

struct RemoteInner {
    commands: mpsc::Sender<Command>,
    /// Address of the [`Ui`], only handed to GLib.
    ui: usize,
    idle_add: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void) -> Bool, *mut c_void) -> c_uint,
}

impl Remote {
    pub fn send(&self, command: Command) {
        if self.0.commands.send(command).is_ok() {
            // SAFETY: g_idle_add may be called from any thread, and the Ui lives forever.
            unsafe { (self.0.idle_add)(on_commands, self.0.ui as *mut c_void) };
        }
    }
}

/// Finds WebKitGTK: 4.1, or 4.0 on older distributions.
fn load() -> Result<&'static Library, String> {
    let mut reason = None;
    for name in ["libwebkit2gtk-4.1.so.0", "libwebkit2gtk-4.0.so.37"] {
        // SAFETY: a library of the system; loading it runs its initializers only.
        match unsafe { Library::new(name) } {
            // Never unloaded: GTK doesn't support that.
            Ok(lib) => return Ok(Box::leak(Box::new(lib))),
            Err(e) => reason = reason.or(Some(missing(&e.to_string()))),
        }
    }
    Err(reason.unwrap_or_default())
}

/// A short reason from the loader's message ("libfoo.so.1: cannot open shared object file: …").
fn missing(error: &str) -> String {
    match error.split_once(": cannot open shared object file") {
        Some((lib, _)) => {
            format!("{lib} is missing; install WebKitGTK 4.1 (libwebkit2gtk-4.1-0 on Debian and Ubuntu, webkit2gtk4.1 on Fedora)")
        }
        None => error.chars().take(300).collect(),
    }
}

/// A string for the libraries; they end at a null character.
fn text(s: impl Into<Vec<u8>>) -> CString {
    let mut bytes = s.into();
    bytes.retain(|b| *b != 0);
    CString::new(bytes).unwrap_or_default()
}

/// Copies a string of the libraries.
///
/// # Safety
/// `s` must be null or a null-terminated string.
unsafe fn string(s: Text) -> String {
    // SAFETY: see above.
    if s.is_null() { String::new() } else { unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned() }
}

/// Shows the window and returns when it is closed. `opened` is called once it exists. An error means that nothing was
/// shown.
pub fn run(setup: Setup, opened: impl FnOnce(Remote)) -> Result<(), String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if !set("DISPLAY") && !set("WAYLAND_DISPLAY") {
        return Err("no display was found".into()); // e.g. over SSH
    }
    let lib = load()?;
    // SAFETY: the library is WebKitGTK and stays loaded. GTK is used as documented: initialized first, and only
    // from this thread, the main one. All strings live through the calls they are passed to (the libraries copy
    // them), the callbacks have the signatures of their signals, and get a pointer to the Ui, which is never freed.
    unsafe {
        let api = Api::find(lib)?;
        (api.g_set_prgname)(c"ZawSQL".as_ptr()); // the window class, which desktops match with a launcher
        if (api.gtk_init_check)(null_mut(), null_mut()) == 0 {
            return Err("the display can't be opened".into());
        }
        let window = (api.gtk_window_new)(WINDOW_TOPLEVEL);
        (api.gtk_window_set_title)(window, text(TITLE).as_ptr());
        (api.gtk_window_set_default_size)(window, WIDTH as c_int, HEIGHT as c_int);
        (api.gtk_window_set_position)(window, POSITION_CENTER);
        if let Some(area) = work_area(&api)
            && (area.width < WIDTH as c_int || area.height < HEIGHT as c_int)
        {
            (api.gtk_window_maximize)(window);
        }
        set_icon(&api, window);

        let data = text(setup.data_dir.as_os_str().as_bytes());
        let cache = text(setup.data_dir.join("cache").as_os_str().as_bytes());
        let manager = (api.webkit_website_data_manager_new)(
            c"base-data-directory".as_ptr(),
            data.as_ptr(),
            c"base-cache-directory".as_ptr(),
            cache.as_ptr(),
            null::<c_char>(),
        );
        let context = (api.webkit_web_context_new_with_website_data_manager)(manager);
        let view = (api.webkit_web_view_new_with_context)(context);
        let settings = (api.webkit_web_view_get_settings)(view);
        (api.webkit_settings_set_enable_developer_extras)(settings, 0);
        (api.webkit_settings_set_javascript_can_access_clipboard)(settings, 1);
        (api.webkit_web_view_set_zoom_level)(view, setup.zoom);
        (api.gtk_widget_set_size_request)(view, MIN_WIDTH as c_int, MIN_HEIGHT as c_int);

        let content = (api.webkit_web_view_get_user_content_manager)(view);
        let script = text(setup.page.site.bridge("message => window.webkit.messageHandlers.zawsql.postMessage(message)"));
        let script = (api.webkit_user_script_new)(script.as_ptr(), FRAMES_TOP, AT_DOCUMENT_START, null(), null());
        (api.webkit_user_content_manager_add_script)(content, script);

        let (sender, commands) = mpsc::channel();
        let idle_add = api.g_idle_add;
        let ui: &'static Ui = Box::leak(Box::new(Ui { api, window, view, page: RefCell::new(setup.page), commands, dialogs: RefCell::default() }));
        ui.connect(content, c"script-message-received::zawsql", on_message as *const c_void);
        (ui.api.webkit_user_content_manager_register_script_message_handler)(content, HANDLER.as_ptr());
        ui.connect(view, c"decide-policy", on_decide_policy as *const c_void);
        ui.connect(view, c"permission-request", on_permission_request as *const c_void);
        ui.connect(window, c"delete-event", on_delete_event as *const c_void);
        ui.connect(window, c"destroy", on_destroy as *const c_void);

        (ui.api.gtk_container_add)(window, view);
        (ui.api.webkit_web_view_load_uri)(view, text(setup.url).as_ptr());
        (ui.api.gtk_widget_show_all)(window);
        (ui.api.gtk_widget_grab_focus)(view);
        opened(Remote(Arc::new(RemoteInner { commands: sender, ui: std::ptr::from_ref(ui) as usize, idle_add })));
        (ui.api.gtk_main)();
        // Whoever still waits for a dialog gets told.
        ui.dialogs.borrow_mut().clear();
        while ui.commands.try_recv().is_ok() {}
    }
    Ok(())
}

/// The part of the primary screen that panels leave free.
///
/// # Safety
/// GTK must be initialized.
unsafe fn work_area(api: &Api) -> Option<Rectangle> {
    // SAFETY: the display and the monitor are checked for null.
    unsafe {
        let display = (api.gdk_display_get_default)();
        if display.is_null() {
            return None;
        }
        let mut monitor = (api.gdk_display_get_primary_monitor)(display);
        if monitor.is_null() {
            monitor = (api.gdk_display_get_monitor)(display, 0); // Wayland knows no primary one
        }
        if monitor.is_null() {
            return None;
        }
        let mut area = Rectangle::default();
        (api.gdk_monitor_get_workarea)(monitor, &mut area);
        (area.width > 0 && area.height > 0).then_some(area)
    }
}

/// # Safety
/// `window` must be a GTK window.
unsafe fn set_icon(api: &Api, window: Object) {
    const ICON: &[u8] = include_bytes!("../ZawSQL/wwwroot/icon-256.png");
    // SAFETY: the buffer is valid for its length; errors aren't asked for (null); the window keeps its own
    // reference to the image, which belongs to the loader.
    unsafe {
        let loader = (api.gdk_pixbuf_loader_new)();
        let written = (api.gdk_pixbuf_loader_write)(loader, ICON.as_ptr(), ICON.len(), null_mut());
        let closed = (api.gdk_pixbuf_loader_close)(loader, null_mut());
        let image = (api.gdk_pixbuf_loader_get_pixbuf)(loader);
        if written != 0 && closed != 0 && !image.is_null() {
            (api.gtk_window_set_icon)(window, image);
        }
        (api.g_object_unref)(loader);
    }
}

impl Ui {
    /// The argument that brings a callback back here.
    fn data(&self) -> *mut c_void {
        std::ptr::from_ref(self).cast_mut().cast()
    }

    /// # Safety
    /// `handler` must have the signature of the signal, and `self` live as long as the object.
    unsafe fn connect(&self, object: Object, signal: &CStr, handler: *const c_void) {
        // SAFETY: see above.
        unsafe { (self.api.g_signal_connect_data)(object, signal.as_ptr(), handler, self.data(), null(), 0) };
    }

    fn close(&self) {
        // SAFETY: on the main thread; destroyed once, as this ends the main loop.
        unsafe { (self.api.gtk_widget_destroy)(self.window) };
    }

    fn handle(&self, command: Command) {
        match command {
            Command::Close => self.close(),
            Command::Dialog(dialog, reply) => {
                let _ = reply.send(self.show(dialog));
            }
            Command::Message(message) => {
                let action = self.page.borrow_mut().on_message(&message);
                match action {
                    Action::Close => self.close(),
                    // SAFETY: the view exists as long as the window.
                    Action::Zoom(factor) => unsafe { (self.api.webkit_web_view_set_zoom_level)(self.view, factor) },
                    // Title bars belong to the desktop's theme here.
                    Action::DarkTitleBar(_) | Action::Nothing => {}
                }
            }
        }
    }

    /// Opens a file dialog; it doesn't block the window's thread.
    fn show(&self, dialog: Dialog) -> Answer {
        let api = &self.api;
        let (reply, answer) = oneshot::channel();
        // SAFETY: on the main thread; the strings are copied by the calls; the filters are taken over by the dialog.
        unsafe {
            let add_filter = |chooser: Object, name: &str, extensions: &[String]| {
                let filter = (api.gtk_file_filter_new)();
                (api.gtk_file_filter_set_name)(filter, text(name).as_ptr());
                for pattern in extensions.iter().map(|e| any_case(e)) {
                    (api.gtk_file_filter_add_pattern)(filter, text(pattern).as_ptr());
                }
                if extensions.is_empty() {
                    (api.gtk_file_filter_add_pattern)(filter, c"*".as_ptr());
                }
                (api.gtk_file_chooser_add_filter)(chooser, filter);
            };
            let new = |title: &CStr, action| (api.gtk_file_chooser_native_new)(title.as_ptr(), self.window, action, null(), null());
            let chooser = match dialog {
                Dialog::Open { extensions, multiple } => {
                    let chooser = new(c"Open", CHOOSER_OPEN);
                    (api.gtk_file_chooser_set_select_multiple)(chooser, multiple.into());
                    if !extensions.is_empty() {
                        add_filter(chooser, "Supported files", &extensions);
                    }
                    chooser
                }
                Dialog::Save { description, extension } => {
                    let chooser = new(c"Save as", CHOOSER_SAVE);
                    (api.gtk_file_chooser_set_do_overwrite_confirmation)(chooser, 1);
                    if !extension.is_empty() {
                        add_filter(chooser, &description, &[extension]);
                    }
                    chooser
                }
            };
            add_filter(chooser, "All files", &[]);
            let folder = text(super::start_folder().into_os_string().into_vec());
            (api.gtk_file_chooser_set_current_folder)(chooser, folder.as_ptr());
            (api.gtk_native_dialog_set_modal)(chooser, 1);
            self.connect(chooser, c"response", on_response as *const c_void);
            self.dialogs.borrow_mut().insert(chooser, reply);
            (api.gtk_native_dialog_show)(chooser);
        }
        Box::pin(async { answer.await.unwrap_or_default() })
    }
}

/// A file name pattern for an extension in upper or lower case: "sql" → "*.[sS][qQ][lL]".
fn any_case(extension: &str) -> String {
    let either = |c: char| if c.is_ascii_alphabetic() { format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase()) } else { c.into() };
    std::iter::once("*.".to_string()).chain(extension.chars().map(either)).collect()
}

// ---- callbacks: `ui` is always the pointer from Ui::data, and they run on the main thread ----

/// GSourceFunc: does what other threads asked for.
unsafe extern "C" fn on_commands(ui: *mut c_void) -> Bool {
    // SAFETY: see above.
    let ui = unsafe { &*ui.cast::<Ui>() };
    while let Ok(command) = ui.commands.try_recv() {
        let last = matches!(command, Command::Close);
        ui.handle(command);
        if last {
            break; // the window is gone
        }
    }
    0 // called once
}

/// WebKitUserContentManager::script-message-received.
unsafe extern "C" fn on_message(_content: Object, result: Object, ui: *mut c_void) {
    // SAFETY: see above; the value belongs to the result, the string is copied and freed.
    let (ui, message) = unsafe {
        let ui = &*ui.cast::<Ui>();
        let raw = (ui.api.jsc_value_to_string)((ui.api.webkit_javascript_result_get_js_value)(result));
        let message = string(raw);
        (ui.api.g_free)(raw.cast());
        // Only the app's own page may ask for something.
        let from = string((ui.api.webkit_web_view_get_uri)(ui.view));
        if !ui.page.borrow().site.includes(&from) {
            return;
        }
        (ui, message)
    };
    ui.handle(Command::Message(message));
}

/// WebKitWebView::decide-policy: the window stays on the app and opens no other windows.
unsafe extern "C" fn on_decide_policy(_view: Object, decision: Object, kind: c_int, ui: *mut c_void) -> Bool {
    if kind != DECISION_NAVIGATION && kind != DECISION_NEW_WINDOW {
        return 0;
    }
    // SAFETY: see above; for these kinds the decision is a WebKitNavigationPolicyDecision.
    unsafe {
        let ui = &*ui.cast::<Ui>();
        let action = (ui.api.webkit_navigation_policy_decision_get_navigation_action)(decision);
        let url = string((ui.api.webkit_uri_request_get_uri)((ui.api.webkit_navigation_action_get_request)(action)));
        if kind == DECISION_NEW_WINDOW {
            super::open_in_browser(&url);
        } else if ui.page.borrow().site.may_show(&url) {
            return 0;
        }
        (ui.api.webkit_policy_decision_ignore)(decision);
    }
    1
}

/// WebKitWebView::permission-request: the only page there is may read the clipboard.
unsafe extern "C" fn on_permission_request(_view: Object, request: Object, ui: *mut c_void) -> Bool {
    // SAFETY: see above.
    unsafe { ((*ui.cast::<Ui>()).api.webkit_permission_request_allow)(request) };
    1
}

/// GtkWidget::delete-event, the close button.
unsafe extern "C" fn on_delete_event(_window: Object, _event: *mut c_void, ui: *mut c_void) -> Bool {
    // SAFETY: see above; no callback is needed for the script's result.
    let ui = unsafe { &*ui.cast::<Ui>() };
    if ui.page.borrow_mut().closes_now(Instant::now()) {
        return 0;
    }
    unsafe { (ui.api.webkit_web_view_run_javascript)(ui.view, text(ask_to_close()).as_ptr(), null_mut(), null(), null_mut()) };
    1
}

/// GtkWidget::destroy.
unsafe extern "C" fn on_destroy(_window: Object, ui: *mut c_void) {
    // SAFETY: see above.
    unsafe { ((*ui.cast::<Ui>()).api.gtk_main_quit)() };
}

/// GtkNativeDialog::response.
unsafe extern "C" fn on_response(chooser: Object, response: c_int, ui: *mut c_void) {
    // SAFETY: see above; the list and the strings in it are handed over by the dialog, which is freed last.
    unsafe {
        let ui = &*ui.cast::<Ui>();
        let reply = ui.dialogs.borrow_mut().remove(&chooser);
        let mut files = Vec::new();
        if response == RESPONSE_ACCEPT {
            let list = (ui.api.gtk_file_chooser_get_filenames)(chooser);
            let mut item = list;
            while !item.is_null() {
                let name = (*item).data.cast::<c_char>();
                files.push(Path::new(OsStr::from_bytes(CStr::from_ptr(name).to_bytes())).to_path_buf());
                (ui.api.g_free)(name.cast());
                item = (*item).next;
            }
            (ui.api.g_slist_free)(list);
        }
        if let Some(reply) = reply {
            let _ = reply.send(files);
        }
        (ui.api.g_object_unref)(chooser);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_libraries_are_named() {
        let m = missing("libwebkit2gtk-4.1.so.0: cannot open shared object file: No such file or directory");
        assert!(m.starts_with("libwebkit2gtk-4.1.so.0 is missing; install WebKitGTK 4.1 ("), "{m}");
        assert_eq!(missing("something else"), "something else");
    }

    #[test]
    fn patterns_ignore_case() {
        assert_eq!(any_case("sql"), "*.[sS][qQ][lL]");
        assert_eq!(any_case("7z"), "*.7[zZ]");
    }
}
