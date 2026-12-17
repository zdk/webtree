//! macOS backend. It reads the browser through the accessibility API (`AXUIElement`).

use std::process::{Command, Stdio};
use std::ptr::{self, NonNull};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

use objc2_app_kit::NSRunningApplication;
use objc2_application_services::{AXCopyMultipleAttributeOptions, AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFNull, CFNumber, CFRetained, CFString, CFType, CFURL};
use objc2_core_graphics::{CGSessionCopyCurrentDictionary, CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowLayer, kCGWindowOwnerPID};
use objc2_foundation::NSString;

use crate::{Info, Item, Kind, Result, clean};

type Element = CFRetained<AXUIElement>;
type Value = Option<CFRetained<CFType>>;

/// Browser name -> bundle identifier.
const BROWSERS: &[(&str, &str)] = &[
    ("safari", "com.apple.Safari"),
    ("chrome", "com.google.Chrome"),
    ("firefox", "org.mozilla.firefox"),
    ("edge", "com.microsoft.edgemac"),
    ("brave", "com.brave.Browser"),
    ("arc", "company.thebrowser.Browser"),
    ("opera", "com.operasoftware.Opera"),
    ("vivaldi", "com.vivaldi.Vivaldi"),
];

/// Browsers picked by bundle identifier for this run. Their name is the identifier.
static EXTRA: Mutex<Vec<(&str, &str)>> = Mutex::new(Vec::new());

fn browsers() -> Vec<(&'static str, &'static str)> {
    BROWSERS.iter().chain(EXTRA.lock().unwrap().iter()).copied().collect()
}

pub(crate) fn names() -> Vec<&'static str> {
    BROWSERS.iter().map(|b| b.0).collect()
}

pub(crate) const OTHER: &str = "or a bundle identifier, such as com.google.Chrome.beta";

/// The name to use for a browser. Also accepts a browser that is not in the table, by its bundle identifier.
pub(crate) fn adopt(id: &str) -> Option<&'static str> {
    if let Some(known) = browsers().iter().find(|b| b.0.eq_ignore_ascii_case(id) || b.1.eq_ignore_ascii_case(id)) {
        return Some(known.0);
    }
    // A bundle identifier always has a dot. That keeps a mistyped command from being taken for one.
    let plain = id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !plain || !id.contains('.') {
        return None;
    }
    // Leaked on purpose. It is one short string per run, and the rest of the code keeps static names.
    let id: &'static str = id.to_string().leak();
    EXTRA.lock().unwrap().push((id, id));
    Some(id)
}

/// Role -> file name suffix. These become files.
fn leaf(role: &str) -> Option<&'static str> {
    Some(match role {
        "AXButton" | "AXMenuButton" => "btn",
        "AXLink" => "link",
        "AXTextField" | "AXTextArea" => "input",
        "AXCheckBox" => "chk",
        "AXRadioButton" => "radio",
        "AXPopUpButton" | "AXComboBox" => "select",
        "AXSlider" => "slider",
        "AXHeading" => "heading",
        "AXImage" => "img",
        "AXMenuItem" => "item",
        _ => return None,
    })
}

/// Subrole -> folder name for page landmarks.
fn landmark(subrole: &str) -> Option<&'static str> {
    Some(match subrole {
        "AXLandmarkMain" => "main",
        "AXLandmarkNavigation" => "navigation",
        "AXLandmarkBanner" => "banner",
        "AXLandmarkContentInfo" => "contentinfo",
        "AXLandmarkSearch" => "search",
        "AXLandmarkComplementary" => "complementary",
        "AXLandmarkRegion" => "region",
        "AXLandmarkForm" => "form",
        "AXDocumentArticle" => "article",
        "AXApplicationDialog" | "AXApplicationAlertDialog" => "dialog",
        _ => return None,
    })
}

/// Role -> folder name for other containers.
fn container(role: &str) -> Option<&'static str> {
    Some(match role {
        "AXList" => "list",
        "AXTable" => "table",
        "AXOutline" => "tree",
        "AXToolbar" => "toolbar",
        "AXTabGroup" => "tabs",
        "AXMenu" => "menu",
        "AXMenuBar" => "menubar",
        "AXWebArea" => "frame",
        _ => return None,
    })
}

// MARK: - Accessibility helpers

fn attr(e: &AXUIElement, name: &str) -> Value {
    let mut value: *const CFType = ptr::null();
    // SAFETY: `value` is a valid out pointer. On success the API hands back an owned reference.
    unsafe {
        let error = e.copy_attribute_value(&CFString::from_str(name), NonNull::from(&mut value));
        if error != AXError::Success {
            return None;
        }
        NonNull::new(value.cast_mut()).map(|v| CFRetained::from_raw(v))
    }
}

/// Several attributes in one round trip. Each call is a message to the browser, so this matters.
fn attrs(e: &AXUIElement, names: &[&str]) -> Vec<Value> {
    let keys: Vec<_> = names.iter().map(|n| CFString::from_str(n)).collect();
    let keys = CFArray::from_retained_objects(&keys);
    let mut values: *const CFArray = ptr::null();
    // SAFETY: `values` is a valid out pointer. On success it holds an owned array of CF objects.
    let list = unsafe {
        let error = e.copy_multiple_attribute_values(keys.as_opaque(), AXCopyMultipleAttributeOptions(0), NonNull::from(&mut values));
        match NonNull::new(values.cast_mut()) {
            Some(v) if error == AXError::Success => CFRetained::from_raw(v).cast_unchecked::<CFType>().to_vec(),
            _ => Vec::new(),
        }
    };
    if list.len() != names.len() {
        return names.iter().map(|_| None).collect();
    }
    list.into_iter().map(|v| if missing(&v) { None } else { Some(v) }).collect()
}

/// A missing attribute comes back as an error value or a null.
fn missing(v: &CFType) -> bool {
    // SAFETY: reading the type tag of a valid AXValue.
    v.downcast_ref::<CFNull>().is_some() || v.downcast_ref::<AXValue>().is_some_and(|x| unsafe { x.r#type() } == AXValueType::AXError)
}

fn element(v: &Value) -> Option<Element> {
    v.clone()?.downcast::<AXUIElement>().ok()
}

fn elements(v: &Value) -> Vec<Element> {
    let Some(list) = v.as_ref().and_then(|v| v.downcast_ref::<CFArray>()) else { return Vec::new() };
    // SAFETY: CFArray only holds CF objects, and `downcast` checks each one's type.
    let list = unsafe { list.cast_unchecked::<CFType>() }.to_vec();
    list.into_iter().filter_map(|v| v.downcast::<AXUIElement>().ok()).collect()
}

/// The value as the browser gave it. Numbers and addresses become text.
fn raw(v: &Value) -> String {
    let Some(v) = v else { return String::new() };
    if let Some(s) = v.downcast_ref::<CFString>() {
        s.to_string()
    } else if let Some(b) = v.downcast_ref::<CFBoolean>() {
        u8::from(b.as_bool()).to_string()
    } else if let Some(n) = v.downcast_ref::<CFNumber>() {
        match (n.as_i64(), n.as_f64()) {
            (Some(i), Some(f)) if i as f64 == f => i.to_string(),
            (_, Some(f)) => f.to_string(),
            _ => String::new(),
        }
    } else if let Some(u) = v.downcast_ref::<CFURL>() {
        u.absolute_url().map(|u| u.string().to_string()).unwrap_or_default()
    } else {
        String::new()
    }
}

fn text(v: &Value) -> String {
    clean(&raw(v))
}

fn inner_text(e: &AXUIElement, depth: usize) -> String {
    let a = attrs(e, &["AXRole", "AXValue", "AXTitle", "AXChildren"]);
    if text(&a[0]) == "AXStaticText" {
        let value = text(&a[1]);
        return if value.is_empty() { text(&a[2]) } else { value };
    }
    if depth >= 5 {
        return String::new();
    }
    let parts: Vec<String> = elements(&a[3]).iter().map(|k| inner_text(k, depth + 1)).filter(|t| !t.is_empty()).collect();
    parts.join(" ")
}

fn perform(e: &AXUIElement, action: &str) -> AXError {
    // SAFETY: plain call with valid arguments.
    unsafe { e.perform_action(&CFString::from_str(action)) }
}

fn set(e: &AXUIElement, name: &str, value: &CFType) -> AXError {
    // SAFETY: plain call with valid arguments.
    unsafe { e.set_attribute_value(&CFString::from_str(name), value) }
}

// MARK: - Page nodes

/// One element in the page tree.
pub(crate) struct Node(Element);

impl Node {
    /// Browsers put the visible name in different attributes, so try each in turn.
    pub(crate) fn read(&self) -> (Info, Vec<Item>) {
        const NAMES: [&str; 9] =
            ["AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXValue", "AXURL", "AXChildren", "AXTitleUIElement", "AXPlaceholderValue"];
        let a = attrs(&self.0, &NAMES);
        let (role, subrole, value) = (text(&a[0]), text(&a[1]), text(&a[4]));
        let mut label = text(&a[2]);
        if label.is_empty() {
            label = text(&a[3]);
        }
        if label.is_empty() {
            label = element(&a[7]).map(|e| inner_text(&e, 0)).unwrap_or_default();
        }
        if label.is_empty() {
            label = text(&a[8]);
        }
        let kind = if role == "AXStaticText" {
            if !value.is_empty() {
                label = value.clone();
            }
            Kind::Text
        } else if let Some(suffix) = leaf(&role) {
            // An input's inner text is its value, not its name.
            if label.is_empty() && suffix != "input" {
                label = inner_text(&self.0, 0);
            }
            Kind::Leaf(suffix)
        } else if let Some(suffix) = landmark(&subrole) {
            Kind::Dir { suffix, landmark: true }
        } else if let Some(suffix) = container(&role) {
            Kind::Dir { suffix, landmark: false }
        } else if !label.is_empty() {
            Kind::Dir { suffix: "group", landmark: false }
        } else {
            Kind::Plain
        };
        let role = role.trim_start_matches("AX").to_lowercase();
        let items = elements(&a[6]).into_iter().enumerate().map(|(n, e)| Item::Node(n, Node(e))).collect();
        (Info { kind, role, label, value, url: text(&a[5]) }, items)
    }

    pub(crate) fn children(&self) -> Vec<Node> {
        elements(&attr(&self.0, "AXChildren")).into_iter().map(Node).collect()
    }

    pub(crate) fn value(&self) -> String {
        raw(&attr(&self.0, "AXValue"))
    }

    pub(crate) fn press(&self) -> Result<()> {
        // ponytail: press only. Add a real mouse click for elements that do not support press.
        match perform(&self.0, "AXPress") {
            AXError::Success => Ok(()),
            error => Err(format!("error {}", error.0)),
        }
    }

    pub(crate) fn set_text(&self, text: &str) -> Result<()> {
        // ponytail: sets the value directly. Send real key presses if a site ignores this.
        set(&self.0, "AXFocused", CFBoolean::new(true));
        match set(&self.0, "AXValue", &CFString::from_str(text)) {
            AXError::Success => Ok(()),
            _ => Err("It may not be a text field.".into()),
        }
    }
}

// MARK: - Browsers, windows, tabs

fn bundle(name: &str) -> Option<&'static str> {
    browsers().into_iter().find(|b| b.0 == name).map(|b| b.1)
}

fn pid(name: &str) -> Option<(i32, bool)> {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle(name)?));
    apps.firstObject().map(|app| (app.processIdentifier(), app.isFinishedLaunching()))
}

/// Where a running browser's app is on disk.
fn place(name: &str) -> Option<String> {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle(name)?));
    Some(apps.firstObject()?.bundleURL()?.path()?.to_string())
}

fn main_window(app: &AXUIElement) -> Option<Element> {
    let window = element(&attr(app, "AXMainWindow")).or_else(|| element(&attr(app, "AXFocusedWindow"))).or_else(|| elements(&attr(app, "AXWindows")).into_iter().next())?;
    // When macOS hides the windows, it hands back the app itself instead.
    // The app lists itself among its children, so a walk from it would never end.
    (*window != *app).then_some(window)
}

/// A locked screen hides every window from the accessibility API.
fn locked() -> bool {
    let Some(session) = CGSessionCopyCurrentDictionary() else { return false };
    // SAFETY: the session dictionary has string keys.
    let session = unsafe { session.cast_unchecked::<CFString, CFType>() };
    // ponytail: this key is not documented, but it has meant "locked" for many macOS versions.
    let lock = session.get(&CFString::from_static_str("CGSSessionScreenIsLocked"));
    lock.is_some_and(|v| v.downcast_ref::<CFBoolean>().is_none_or(|on| on.as_bool()))
}

/// Walk the window's own controls, not the page. Returns the page root and the tab buttons.
// ponytail: takes the first page found. A docked DevTools pane could win; pick by size if that bites.
fn chrome(window: &Element) -> (Option<Element>, Vec<Element>) {
    let (mut page, mut tabs) = (None, Vec::new());
    let mut queue = std::collections::VecDeque::from([(window.clone(), 0)]);
    while let Some((e, depth)) = queue.pop_front() {
        let a = attrs(&e, &["AXRole", "AXSubrole", "AXChildren"]);
        if text(&a[0]) == "AXWebArea" {
            page.get_or_insert(e);
        } else if text(&a[1]) == "AXTabButton" {
            tabs.push(e);
        } else if depth < 15 {
            queue.extend(elements(&a[2]).into_iter().map(|k| (k, depth + 1)));
        }
    }
    (page, tabs)
}

/// The page in a browser's front window.
pub(crate) struct Page {
    pub root: Node,
    pub title: String,
    pub url: String,
}

/// A running browser.
pub(crate) struct App(Element);

impl App {
    pub(crate) fn running(name: &str) -> Option<App> {
        // SAFETY: creating an element for a process id has no preconditions.
        pid(name).map(|(pid, _)| App(unsafe { AXUIElement::new_application(pid) }))
    }

    /// The app, started if needed, with its page tree switched on. An address opens in a new tab.
    pub(crate) fn open(name: &str, url: Option<&str>) -> Result<App> {
        let id = bundle(name).ok_or_else(|| format!("Unknown browser: {name}"))?;
        if pid(name).is_none() || url.is_some() {
            // A running browser is named by its place on disk. macOS cannot find every app by its
            // identifier, for example one that runs from a temporary folder.
            let place = place(name);
            let target = place.as_deref().map_or(["-b", id], |path| ["-a", path]);
            let started = Command::new("/usr/bin/open").args(target).args(url).stderr(Stdio::null()).status();
            if !started.is_ok_and(|s| s.success()) {
                return Err(format!("{name} is not installed."));
            }
            for _ in 0..40 {
                if pid(name).is_some_and(|(_, launched)| launched) {
                    break;
                }
                sleep(Duration::from_millis(250));
            }
        }
        let app = App::running(name).ok_or_else(|| format!("Could not start {name}."))?;
        // Chromium and Firefox build the page tree only when an assistive tool asks for it.
        if name != "safari" {
            for key in ["AXManualAccessibility", "AXEnhancedUserInterface"] {
                if set(&app.0, key, CFBoolean::new(true)) == AXError::Success {
                    break;
                }
            }
        }
        Ok(app)
    }

    pub(crate) fn page(&self) -> Option<Page> {
        let window = main_window(&self.0)?;
        let page = chrome(&window).0?;
        let mut title = text(&attr(&page, "AXTitle"));
        if title.is_empty() {
            title = text(&attr(&window, "AXTitle"));
        }
        let url = text(&attr(&page, "AXURL"));
        Some(Page { root: Node(page), title, url })
    }

    pub(crate) fn loaded(&self) -> bool {
        let page = main_window(&self.0).and_then(|w| chrome(&w).0);
        page.is_some_and(|p| raw(&attr(&p, "AXLoaded")) != "0")
    }
}

/// One tab in some browser window.
pub(crate) struct Tab {
    pub browser: &'static str,
    pub title: String,
    pub current: bool,
    window: Element,
    /// A window with one tab can hide its tab bar. Then there is no button.
    button: Option<Element>,
}

impl Tab {
    pub(crate) fn switch(&self) {
        if let Some(button) = &self.button {
            perform(button, "AXPress");
        }
        perform(&self.window, "AXRaise");
        set(&self.window, "AXMain", CFBoolean::new(true));
    }
}

/// Tabs in every open browser. `chosen` is the browser whose front tab gets the `*`.
pub(crate) fn tabs(chosen: Option<&str>) -> Vec<Tab> {
    let mut out = Vec::new();
    for (browser, _) in browsers() {
        let Some(app) = App::running(browser) else { continue };
        let main = main_window(&app.0);
        for window in elements(&attr(&app.0, "AXWindows")) {
            if text(&attr(&window, "AXSubrole")) != "AXStandardWindow" {
                continue;
            }
            let is_main = chosen == Some(browser) && main.as_ref() == Some(&window);
            let buttons = chrome(&window).1;
            if buttons.is_empty() {
                let title = text(&attr(&window, "AXTitle"));
                out.push(Tab { browser, title, current: is_main, window: window.clone(), button: None });
            }
            for button in buttons {
                let a = attrs(&button, &["AXTitle", "AXDescription", "AXValue"]);
                let title = if text(&a[0]).is_empty() { text(&a[1]) } else { text(&a[0]) };
                let current = is_main && text(&a[2]) == "1";
                out.push(Tab { browser, title, current, window: window.clone(), button: Some(button) });
            }
        }
    }
    out
}

/// The browser whose window is closest to the front.
pub(crate) fn front() -> Option<&'static str> {
    let options = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let windows = CGWindowListCopyWindowInfo(options, 0)?;
    // SAFETY: the window list is an array of dictionaries with string keys.
    let windows = unsafe { windows.cast_unchecked::<CFDictionary<CFString, CFType>>() }.to_vec();
    let number = |w: &CFDictionary<CFString, CFType>, key: &CFString| w.get(key)?.downcast_ref::<CFNumber>()?.as_i64();
    for window in &windows {
        // SAFETY: these keys are constants exported by CoreGraphics.
        let (layer, owner) = unsafe { (number(window, kCGWindowLayer), number(window, kCGWindowOwnerPID)) };
        if layer != Some(0) {
            continue;
        }
        let id = owner.and_then(|pid| NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32)).and_then(|app| app.bundleIdentifier());
        if let Some(browser) = id.and_then(|id| browsers().into_iter().find(|b| b.1 == id.to_string())) {
            return Some(browser.0);
        }
    }
    browsers().into_iter().map(|b| b.0).find(|name| pid(name).is_some())
}

pub(crate) fn check_access() -> Result<()> {
    // SAFETY: plain query with no arguments.
    if locked() {
        return Err("The screen is locked. macOS hides browser windows until you unlock it.".into());
    }
    if unsafe { AXIsProcessTrusted() } {
        return Ok(());
    }
    let _ = Command::new("/usr/bin/open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility").status();
    Err("webtree needs permission to read your browser.
System Settings is now open at Privacy & Security > Accessibility.
Turn on the switch for your terminal app, then run webtree again."
        .into())
}
