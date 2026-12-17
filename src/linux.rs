//! Linux backend. It reads the browser through AT-SPI, the accessibility service on D-Bus.
//!
//! Tested with Firefox, Chrome and Chromium. The other browsers are Chromium builds and should behave the same.

use std::collections::{HashMap, VecDeque};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread::sleep;
use std::time::Duration;

use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::export::serde::Serialize;
use zbus::zvariant::{DynamicDeserialize, DynamicType, OwnedObjectPath, OwnedValue, Value};

use crate::{Info, Item, Kind, Result, clean};

/// Browser name, part of the name it shows on the accessibility bus, and the commands that start it.
const BROWSERS: &[(&str, &str, &[&str])] = &[
    ("firefox", "firefox", &["firefox", "firefox-esr"]),
    ("chrome", "google chrome", &["google-chrome", "google-chrome-stable"]),
    ("chromium", "chromium", &["chromium", "chromium-browser"]),
    ("edge", "edge", &["microsoft-edge", "microsoft-edge-stable"]),
    ("brave", "brave", &["brave-browser", "brave"]),
    ("vivaldi", "vivaldi", &["vivaldi", "vivaldi-stable"]),
    ("opera", "opera", &["opera"]),
];

type Browser = (&'static str, &'static str, &'static [&'static str]);

/// Browsers picked by their name on the accessibility bus for this run. They have no start command.
static EXTRA: Mutex<Vec<Browser>> = Mutex::new(Vec::new());

fn browsers() -> Vec<Browser> {
    BROWSERS.iter().chain(EXTRA.lock().unwrap().iter()).copied().collect()
}

pub(crate) fn names() -> Vec<&'static str> {
    BROWSERS.iter().map(|b| b.0).collect()
}

pub(crate) const OTHER: &str = "or part of the name of another browser that is open";

fn desktop() -> Node {
    Node { dest: "org.a11y.atspi.Registry".into(), path: ROOT.into() }
}

/// The name to use for a browser. Also accepts an open browser that is not in the table,
/// by part of the name it shows on the accessibility bus.
// ponytail: webtree cannot start such a browser or open an address in it, because it does not
// know the command. Read it from /proc/<pid>/exe if someone needs that.
pub(crate) fn adopt(word: &str) -> Option<&'static str> {
    let word = word.to_lowercase();
    if let Some(known) = browsers().iter().find(|b| b.0 == word) {
        return Some(known.0);
    }
    let app = desktop().kids().iter().map(|app| app.name().to_lowercase()).find(|app| !word.is_empty() && app.contains(&word))?;
    // The word may name a browser from the table, such as "google" for Chrome.
    if let Some(known) = browsers().iter().find(|b| app.contains(b.1)) {
        return Some(known.0);
    }
    // Leaked on purpose. It is one short string per run, and the rest of the code keeps static names.
    let word: &'static str = word.leak();
    EXTRA.lock().unwrap().push((word, word, &[]));
    Some(word)
}

// Role numbers. Role names changed between versions ("push button" became "button"). Numbers did not.
const ALERT: u32 = 2;
const DIALOG: u32 = 16;
const FRAME: u32 = 23;
const PAGE_TAB: u32 = 37;
const PANEL: u32 = 39;
const SECTION: u32 = 85;
const DOCUMENT_WEB: u32 = 95;
const GROUPING: u32 = 99;
const ARTICLE: u32 = 109;
const LANDMARK: u32 = 110;
const STATIC: u32 = 116;

// State numbers.
const ACTIVE: u32 = 1;
const BUSY: u32 = 3;
const CHECKED: u32 = 4;
const FOCUSED: u32 = 12;
const SELECTED: u32 = 23;
const SHOWING: u32 = 25;

/// Stands for a child node inside a parent's text.
const OBJECT: char = '\u{fffc}';

/// Role -> file name suffix. These become files.
fn leaf(role: u32) -> Option<&'static str> {
    Some(match role {
        43 | 62 | 129 => "btn", // button, toggle button, menu button
        88 => "link",
        79 | 40 => "input", // entry, password
        7 => "chk",
        44 => "radio",
        11 => "select",
        51 => "slider",
        83 => "heading",
        27 => "img",
        35 | 8 | 45 => "item", // menu item, with a check mark, with a radio mark
        _ => return None,
    })
}

/// Role -> folder name for other containers.
fn container(role: u32) -> Option<&'static str> {
    Some(match role {
        31 | 98 => "list", // list, list box
        55 => "table",
        65 | 66 => "tree",
        63 => "toolbar",
        38 => "tabs",
        33 => "menu",
        34 => "menubar",
        87 => "form",
        DOCUMENT_WEB => "frame",
        _ => return None,
    })
}

const LANDMARKS: [&str; 8] = ["main", "navigation", "banner", "contentinfo", "search", "complementary", "region", "form"];

// MARK: - D-Bus helpers

static BUS: OnceLock<Connection> = OnceLock::new();

/// One method call. `None` when the call fails or the reply has another shape.
fn call<B, R>(bus: &Connection, dest: &str, path: &str, interface: &str, method: &str, body: &B) -> Option<R>
where
    B: Serialize + DynamicType,
    R: for<'d> DynamicDeserialize<'d>,
{
    bus.call_method(Some(dest), path, Some(interface), method, body).ok()?.body().deserialize().ok()
}

/// Send key presses to the active window. `kind` 3 is one key by its code, 4 is a string.
fn keys(code: i32, string: &str, kind: u32) {
    let bus = BUS.get().expect("check_access runs first");
    let (dest, path) = ("org.a11y.atspi.Registry", "/org/a11y/atspi/registry/deviceeventcontroller");
    let _: Option<()> = call(bus, dest, path, "org.a11y.atspi.DeviceEventController", "GenerateKeyboardEvent", &(code, string, kind));
}

// MARK: - Page nodes

const ROOT: &str = "/org/a11y/atspi/accessible/root";

/// One element in the page tree. The pair is its address on the accessibility bus.
#[derive(Clone)]
pub(crate) struct Node {
    dest: String,
    path: String,
}

/// How the bus refers to a node in a reply.
type Address = (String, OwnedObjectPath);

impl From<Address> for Node {
    fn from((dest, path): Address) -> Node {
        Node { dest, path: path.to_string() }
    }
}

impl Node {
    fn call<B, R>(&self, interface: &str, method: &str, body: &B) -> Option<R>
    where
        B: Serialize + DynamicType,
        R: for<'d> DynamicDeserialize<'d>,
    {
        let bus = BUS.get().expect("check_access runs first");
        call(bus, &self.dest, &self.path, &format!("org.a11y.atspi.{interface}"), method, body)
    }

    fn property<R: TryFrom<OwnedValue>>(&self, interface: &str, name: &str) -> Option<R> {
        let bus = BUS.get().expect("check_access runs first");
        let body = (format!("org.a11y.atspi.{interface}"), name);
        let value: OwnedValue = call(bus, &self.dest, &self.path, "org.freedesktop.DBus.Properties", "Get", &body)?;
        R::try_from(value).ok()
    }

    fn role(&self) -> u32 {
        self.call("Accessible", "GetRole", &()).unwrap_or(0)
    }

    fn name(&self) -> String {
        clean(&self.property::<String>("Accessible", "Name").unwrap_or_default())
    }

    fn has(&self, state: u32) -> bool {
        let words: Vec<u32> = self.call("Accessible", "GetState", &()).unwrap_or_default();
        words.get((state / 32) as usize).is_some_and(|w| w >> (state % 32) & 1 == 1)
    }

    fn kids(&self) -> Vec<Node> {
        let list: Vec<Address> = self.call("Accessible", "GetChildren", &()).unwrap_or_default();
        // A missing child comes back as a path that ends in "null".
        list.into_iter().filter(|k| !k.1.ends_with("/null")).map(Node::from).collect()
    }

    /// The node's own text, with one `OBJECT` for each child that sits inside it.
    fn text(&self) -> String {
        self.call("Text", "GetText", &(0i32, -1i32)).unwrap_or_default()
    }

    fn attributes(&self, interface: &str) -> HashMap<String, String> {
        self.call(interface, "GetAttributes", &()).unwrap_or_default()
    }

    pub(crate) fn read(&self) -> (Info, Vec<Item>) {
        let role = self.role();
        let mut label = self.name();
        let (mut value, mut url, mut role_name) = (String::new(), String::new(), String::new());
        let mut items = Vec::new();
        let kind = if let Some(suffix) = leaf(role) {
            role_name = self.call("Accessible", "GetRoleName", &()).unwrap_or_default();
            match suffix {
                // An input's text is its value, not its name.
                "input" => value = clean(&self.text()),
                // A dropdown holds a menu, and the menu knows which option is chosen.
                "select" => {
                    let chosen = self.kids().first().and_then(|menu| menu.call::<_, Address>("Selection", "GetSelectedChild", &0i32));
                    value = chosen.map(|option| Node::from(option).name()).unwrap_or_default();
                }
                "chk" | "radio" => value = u8::from(self.has(CHECKED)).to_string(),
                "slider" => value = self.property::<f64>("Value", "CurrentValue").map(|v| v.to_string()).unwrap_or_default(),
                "link" => url = clean(&self.call::<_, String>("Hyperlink", "GetURI", &0i32).unwrap_or_default()),
                // A heading often wraps a link, so the caller looks inside.
                "heading" => items = self.kids().into_iter().enumerate().map(|(n, k)| Item::Node(n, k)).collect(),
                _ => {}
            }
            if label.is_empty() && suffix != "input" {
                label = clean(&self.text().replace(OBJECT, " "));
            }
            Kind::Leaf(suffix)
        } else {
            let (kids, text) = (self.kids(), self.text());
            if role == STATIC && !text.contains(OBJECT) {
                // Chromium gives each run of text its own node. Stressed text is such a node in both browsers.
                if label.is_empty() {
                    label = clean(&text);
                }
                Kind::Text
            } else {
                // Firefox keeps text in the parent, with one marker for each child.
                // Chromium's markers skip its text nodes. Then the counts differ, and the children carry the text.
                let pieces: Vec<&str> = text.split(OBJECT).collect();
                let between = pieces.len() == kids.len() + 1;
                let say = |items: &mut Vec<Item>, piece: &str| {
                    if between && !clean(piece).is_empty() {
                        items.push(Item::Text(clean(piece)));
                    }
                };
                for (n, kid) in kids.into_iter().enumerate() {
                    say(&mut items, pieces.get(n).copied().unwrap_or_default());
                    items.push(Item::Node(n, kid));
                }
                say(&mut items, pieces.last().copied().unwrap_or_default());
                self.folder(role, &label)
            }
        };
        (Info { kind, role: role_name, label, value, url }, items)
    }

    /// The folder this section becomes, if any.
    fn folder(&self, role: u32, label: &str) -> Kind {
        let landmark = match role {
            LANDMARK => {
                // The kind of landmark is in an attribute, such as "xml-roles: main".
                let roles = self.attributes("Accessible").remove("xml-roles").unwrap_or_default();
                Some(LANDMARKS.into_iter().find(|l| roles.split(' ').any(|r| r == *l)).unwrap_or("region"))
            }
            ARTICLE => Some("article"),
            DIALOG | ALERT => Some("dialog"),
            _ => None,
        };
        if let Some(suffix) = landmark {
            Kind::Dir { suffix, landmark: true }
        } else if let Some(suffix) = container(role) {
            Kind::Dir { suffix, landmark: false }
        } else if !label.is_empty() && matches!(role, PANEL | SECTION | GROUPING) {
            // Only plain groups. Firefox names list items and table cells after their whole text.
            Kind::Dir { suffix: "group", landmark: false }
        } else {
            Kind::Plain
        }
    }

    pub(crate) fn children(&self) -> Vec<Node> {
        self.kids()
    }

    pub(crate) fn value(&self) -> String {
        self.text()
    }

    pub(crate) fn press(&self) -> Result<()> {
        match self.call("Action", "DoAction", &0i32) {
            Some(true) => Ok(()),
            _ => Err("it has no click action".into()),
        }
    }

    pub(crate) fn set_text(&self, text: &str) -> Result<()> {
        // ponytail: real key presses. Firefox ignores the set-text call and Chromium does not offer it.
        // Key presses need X11. Use libei when Wayland support matters.
        // They go to the active window, so wait until that is the browser and never type blind.
        let app = Node { dest: self.dest.clone(), path: ROOT.into() };
        let ready = (0..150).any(|n| {
            // Both checks matter. Chromium calls a field focused even in a background window.
            if self.has(FOCUSED) && app.kids().iter().any(|w| w.has(ACTIVE)) {
                return true;
            }
            // Focus takes a moment to arrive, so only ask the person after a second.
            if n == 10 {
                eprintln!("Switch to the browser window so webtree can type into it. Waiting 15 seconds...");
            }
            // Chromium answers by raising its window. Firefox waits for the person to switch to it.
            // Ask only while focus is missing. Chromium drops key presses while it handles the request.
            let _: Option<bool> = self.call("Component", "GrabFocus", &());
            sleep(Duration::from_millis(100));
            false
        });
        if !ready {
            return Err("The browser window was not active, so nothing was typed.".into());
        }
        // For a character that is not on the keyboard, the service borrows a spare key.
        // It takes the key back 500 ms later, even when a newer character is using it by then.
        // A take-back left over from an earlier run can spoil this one, so check the result and try again.
        for attempt in 0..3 {
            if attempt > 0 {
                sleep(Duration::from_millis(600));
            }
            let length: i32 = self.property("Text", "CharacterCount").unwrap_or(0);
            if length > 0 {
                // Select the old text, then delete it.
                if self.call("Text", "SetSelection", &(0i32, 0i32, length)) != Some(true) {
                    let _: Option<bool> = self.call("Text", "AddSelection", &(0i32, length));
                }
                keys(0xffff, "", 3);
            }
            let mut borrowed = 0;
            for letter in text.chars() {
                keys(0, letter.encode_utf8(&mut [0; 4]), 4);
                if !letter.is_ascii() {
                    borrowed += 1;
                    // The browser needs 30 ms to see each borrowed key.
                    // After 12 of them, wait until every take-back has run.
                    sleep(Duration::from_millis(if borrowed % 12 == 0 { 550 } else { 30 }));
                }
            }
            let landed = (0..20).any(|_| {
                sleep(Duration::from_millis(50));
                self.text() == text
            });
            if landed {
                return Ok(());
            }
        }
        Err("The field does not hold the typed text. Typing sends key presses. That needs an X11 session, not Wayland.".into())
    }
}

// MARK: - Browsers, windows, tabs

/// Walk the window's own controls, not the page. Returns the page root and the tab buttons.
fn chrome(window: &Node) -> (Option<Node>, Vec<Node>) {
    let (mut page, mut tabs) = (None, Vec::new());
    let mut queue = VecDeque::from([(window.clone(), 0)]);
    while let Some((node, depth)) = queue.pop_front() {
        match node.role() {
            // Firefox keeps the pages of background tabs in the tree. Only the front one is showing.
            DOCUMENT_WEB => {
                if page.is_none() && node.has(SHOWING) {
                    page = Some(node);
                }
            }
            PAGE_TAB => tabs.push(node),
            _ if depth < 15 => queue.extend(node.kids().into_iter().map(|k| (k, depth + 1))),
            _ => {}
        }
    }
    (page, tabs)
}

/// Everything a snapshot reads from this node down, as one string.
fn sketch(node: &Node, out: &mut String) {
    let (info, items) = node.read();
    let suffix = match info.kind {
        Kind::Leaf(s) | Kind::Dir { suffix: s, .. } => s,
        _ => "",
    };
    out.push_str(&format!("{suffix}\t{}\t{}\t{}\n", info.label, info.value, info.url));
    for item in items {
        match item {
            Item::Text(text) => out.push_str(&text),
            Item::Node(_, kid) => sketch(&kid, out),
        }
    }
}

/// A Firefox that just started answers the first question about names or attributes with nothing.
/// The real answers arrive a moment later. Until then the page root reports no attributes.
/// Chromium always reports some, so it leaves here at once.
// ponytail: reads the whole page up to 5 extra times, once per Firefox start. Slow on a huge page.
// AT-SPI has no "answers are ready" signal to wait for instead.
fn warm(page: &Node) {
    if !page.attributes("Accessible").is_empty() {
        return;
    }
    let mut last = String::new();
    for _ in 0..5 {
        let mut now = String::new();
        sketch(page, &mut now);
        // Ready when two reads agree and the root has its attributes.
        if now == last && !page.attributes("Accessible").is_empty() {
            return;
        }
        last = now;
        sleep(Duration::from_millis(50));
    }
}

/// The page in a browser's front window.
pub(crate) struct Page {
    pub root: Node,
    pub title: String,
    pub url: String,
}

/// A running browser. The node is its entry on the accessibility bus.
pub(crate) struct App(Node);

/// Every browser on the accessibility bus.
fn running() -> Vec<(&'static str, App)> {
    let apps: Vec<(String, Node)> = desktop().kids().into_iter().map(|a| (a.name().to_lowercase(), a)).collect();
    let mut out = Vec::new();
    for (browser, key, _) in browsers() {
        let Some((_, app)) = apps.iter().find(|a| a.0.contains(key)) else { continue };
        // Chromium is lazy. It builds its tree after someone asks for attributes,
        // and it reports the active window after someone asks for this address.
        for node in app.kids().iter().chain([app]) {
            node.attributes("Accessible");
        }
        let _: Option<String> = app.call("Application", "GetApplicationBusAddress", &());
        out.push((browser, App(app.clone())));
    }
    out
}

impl App {
    pub(crate) fn running(name: &str) -> Option<App> {
        running().into_iter().find(|b| b.0 == name).map(|b| b.1)
    }

    /// The app, started if needed. An address opens in a new tab.
    pub(crate) fn open(name: &str, url: Option<&str>) -> Result<App> {
        if url.is_none()
            && let Some(app) = App::running(name)
        {
            return Ok(app);
        }
        let commands = browsers().iter().find(|b| b.0 == name).ok_or_else(|| format!("Unknown browser: {name}"))?.2;
        if commands.is_empty() {
            return Err(format!("webtree does not know the command that starts {name}. Open the page in it yourself, then run webtree."));
        }
        // A browser that is already open takes the address from the new process, which then exits.
        let started = commands.iter().any(|command| {
            let mut browser = Command::new(command);
            if name != "firefox" {
                browser.arg("--force-renderer-accessibility");
            }
            // Its own process group, so closing the terminal does not close the browser.
            browser.args(url).process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok()
        });
        if !started {
            return Err(format!("{name} is not installed."));
        }
        for _ in 0..40 {
            sleep(Duration::from_millis(250));
            if let Some(app) = App::running(name) {
                return Ok(app);
            }
        }
        // A browser that was open before the accessibility switch went on stays hidden until it restarts.
        Err(format!("{name} is open but does not share its page tree. Close every {name} window, then run: webtree {name}"))
    }

    /// The app's browser windows, the active one first.
    // ponytail: AT-SPI has no window order. With no active window, the first one wins.
    fn windows(&self) -> Vec<Node> {
        // Chromium also lists helper windows. They have no title.
        let mut list: Vec<Node> = self.0.kids().into_iter().filter(|w| w.role() == FRAME && !w.name().is_empty()).collect();
        list.sort_by_key(|w| !w.has(ACTIVE));
        list
    }

    pub(crate) fn page(&self) -> Option<Page> {
        let (window, page) = self.windows().into_iter().find_map(|w| chrome(&w).0.map(|p| (w, p)))?;
        warm(&page);
        let mut title = page.name();
        if title.is_empty() {
            title = window.name();
        }
        // Firefox calls the address "DocURL". Chromium calls it "URI".
        let mut about = page.attributes("Document");
        let url = about.remove("DocURL").or_else(|| about.remove("URI")).unwrap_or_default();
        Some(Page { root: page, title, url: clean(&url) })
    }

    pub(crate) fn loaded(&self) -> bool {
        self.page().is_some_and(|p| !p.root.has(BUSY))
    }
}

/// One tab in some browser window.
pub(crate) struct Tab {
    pub browser: &'static str,
    pub title: String,
    pub current: bool,
    /// A window with one tab can hide its tab bar. Then there is no button.
    button: Option<Node>,
}

impl Tab {
    // ponytail: switches the tab but cannot raise its window. AT-SPI has no call for that.
    pub(crate) fn switch(&self) {
        if let Some(button) = &self.button {
            let _: Option<bool> = button.call("Action", "DoAction", &0i32);
        }
    }
}

/// Tabs in every open browser. `chosen` is the browser whose front tab gets the `*`.
pub(crate) fn tabs(chosen: Option<&str>) -> Vec<Tab> {
    let mut out = Vec::new();
    for (browser, app) in running() {
        for (n, window) in app.windows().into_iter().enumerate() {
            let is_main = chosen == Some(browser) && n == 0;
            let buttons = chrome(&window).1;
            if buttons.is_empty() {
                out.push(Tab { browser, title: window.name(), current: is_main, button: None });
            }
            for button in buttons {
                // Chromium adds " - Memory usage - 23.0 MB" to the name.
                let title = button.name().split(" - Memory usage").next().unwrap_or_default().to_string();
                out.push(Tab { browser, title, current: is_main && button.has(SELECTED), button: Some(button) });
            }
        }
    }
    out
}

/// The browser with the active window. If no browser window is active, the first browser found.
pub(crate) fn front() -> Option<&'static str> {
    let browsers = running();
    let active = browsers.iter().find(|b| b.1.windows().first().is_some_and(|w| w.has(ACTIVE)));
    active.or(browsers.first()).map(|b| b.0)
}

pub(crate) fn check_access() -> Result<()> {
    let missing = "webtree needs the desktop accessibility service (AT-SPI).
Install the at-spi2-core package, log in again, then run webtree.";
    let session = Connection::session().map_err(|_| missing)?;
    let (dest, path) = ("org.a11y.Bus", "/org/a11y/bus");
    // The accessibility service has its own bus. The session bus knows its address.
    let address: String = call(&session, dest, path, "org.a11y.Bus", "GetAddress", &()).ok_or(missing)?;
    let bus = Builder::address(address.as_str()).and_then(|b| b.method_timeout(Duration::from_secs(5)).build()).map_err(|_| missing)?;
    let _ = BUS.set(bus);

    // Browsers share their page tree only while this desktop switch is on.
    let switch = ("org.a11y.Status", "IsEnabled");
    let on = call::<_, OwnedValue>(&session, dest, path, "org.freedesktop.DBus.Properties", "Get", &switch).and_then(|v| bool::try_from(v).ok());
    if on != Some(true) {
        let _: Option<()> = call(&session, dest, path, "org.freedesktop.DBus.Properties", "Set", &(switch.0, switch.1, Value::from(true)));
        eprintln!("Turned on the desktop accessibility switch. Waiting 5 seconds for open browsers to notice.");
        sleep(Duration::from_secs(5));
    }
    Ok(())
}
