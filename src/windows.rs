//! Windows backend. It reads the browser through UI Automation, the Windows accessibility API.
//!
//! Tested with Chrome, by `test/e2e.sh` in CI. The other browsers have not been run.

// Windows spells its constants in mixed case.
#![allow(non_upper_case_globals)]

use std::cell::OnceCell;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::{GW_HWNDNEXT, GetTopWindow, GetWindow, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, SW_SHOWNORMAL};
use windows::core::{BSTR, HSTRING, PCWSTR, PWSTR};

use crate::{Info, Item, Kind, Result, clean};

type Element = IUIAutomationElement;

/// Browser name -> program file.
const BROWSERS: &[(&str, &str)] = &[
    ("chrome", "chrome.exe"),
    ("edge", "msedge.exe"),
    ("firefox", "firefox.exe"),
    ("brave", "brave.exe"),
    ("opera", "opera.exe"),
    ("vivaldi", "vivaldi.exe"),
];

/// Browsers picked by program file for this run. Their name is the file name.
static EXTRA: Mutex<Vec<(&str, &str)>> = Mutex::new(Vec::new());

fn browsers() -> Vec<(&'static str, &'static str)> {
    BROWSERS.iter().chain(EXTRA.lock().unwrap().iter()).copied().collect()
}

pub(crate) fn names() -> Vec<&'static str> {
    BROWSERS.iter().map(|b| b.0).collect()
}

pub(crate) const OTHER: &str = "or a program file, such as thorium.exe";

/// The name to use for a browser. Also accepts a browser that is not in the table, by its program file.
pub(crate) fn adopt(word: &str) -> Option<&'static str> {
    let word = word.to_lowercase();
    if let Some(known) = browsers().iter().find(|b| b.0 == word || b.1 == word) {
        return Some(known.0);
    }
    // The name becomes part of a registry path, so it must be a plain file name.
    let plain = word.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !plain || !word.ends_with(".exe") {
        return None;
    }
    // Leaked on purpose. It is one short string per run, and the rest of the code keeps static names.
    let word: &'static str = word.leak();
    EXTRA.lock().unwrap().push((word, word));
    Some(word)
}

/// The full path of a program, from the registry list that installers fill in.
// A bare file name would also start a file of that name planted in the current folder.
fn program(file: &str) -> Option<HSTRING> {
    let key = HSTRING::from(format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{file}"));
    let path = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().find_map(|root| {
        let mut buffer = [0u16; 1024];
        let mut size = size_of_val(&buffer) as u32;
        // SAFETY: the buffer is valid for `size` bytes.
        let found = unsafe { RegGetValueW(root, &key, PCWSTR::null(), RRF_RT_REG_SZ, None, Some(buffer.as_mut_ptr().cast()), Some(&mut size)) };
        // The size is in bytes and counts the closing zero.
        found.is_ok().then(|| String::from_utf16_lossy(&buffer[..(size as usize / 2).saturating_sub(1)]))
    })?;
    let path = path.trim_matches('"');
    Path::new(path).is_absolute().then(|| HSTRING::from(path))
}

const DOCUMENT: i32 = UIA_DocumentControlTypeId.0;
const TAB_ITEM: i32 = UIA_TabItemControlTypeId.0;
const TEXT: i32 = UIA_TextControlTypeId.0;
const GROUP: i32 = UIA_GroupControlTypeId.0;
const PANE: i32 = UIA_PaneControlTypeId.0;

/// Control type -> file name suffix. These become files.
fn leaf(control: i32) -> Option<&'static str> {
    Some(match UIA_CONTROLTYPE_ID(control) {
        UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId => "btn",
        UIA_HyperlinkControlTypeId => "link",
        UIA_EditControlTypeId => "input",
        UIA_CheckBoxControlTypeId => "chk",
        UIA_RadioButtonControlTypeId => "radio",
        UIA_ComboBoxControlTypeId => "select",
        UIA_SliderControlTypeId => "slider",
        UIA_ImageControlTypeId => "img",
        UIA_MenuItemControlTypeId => "item",
        _ => return None,
    })
}

/// Folder name for page landmarks. The web role names most of them. Windows itself only knows four.
fn landmark(role: &str, kind: i32) -> Option<&'static str> {
    const ROLES: [&str; 10] = ["main", "navigation", "banner", "contentinfo", "search", "complementary", "region", "form", "article", "dialog"];
    if role == "alertdialog" {
        return Some("dialog");
    }
    ROLES.into_iter().find(|r| *r == role).or(match UIA_LANDMARKTYPE_ID(kind) {
        UIA_MainLandmarkTypeId => Some("main"),
        UIA_NavigationLandmarkTypeId => Some("navigation"),
        UIA_SearchLandmarkTypeId => Some("search"),
        UIA_FormLandmarkTypeId => Some("form"),
        _ => None,
    })
}

/// Control type -> folder name for other containers.
fn container(control: i32) -> Option<&'static str> {
    Some(match UIA_CONTROLTYPE_ID(control) {
        UIA_ListControlTypeId => "list",
        UIA_TableControlTypeId | UIA_DataGridControlTypeId => "table",
        UIA_TreeControlTypeId => "tree",
        UIA_ToolBarControlTypeId => "toolbar",
        UIA_TabControlTypeId => "tabs",
        UIA_MenuControlTypeId => "menu",
        UIA_MenuBarControlTypeId => "menubar",
        UIA_DocumentControlTypeId => "frame",
        _ => return None,
    })
}

// MARK: - UI Automation helpers

/// What `load` fetches for an element and for each of its children.
const PROPERTIES: [UIA_PROPERTY_ID; 9] = [
    UIA_ControlTypePropertyId,
    UIA_NamePropertyId,
    UIA_AriaRolePropertyId,
    UIA_LandmarkTypePropertyId,
    UIA_ValueValuePropertyId,
    UIA_LegacyIAccessibleValuePropertyId,
    UIA_RangeValueValuePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
];

thread_local! {
    /// The connection to UI Automation, and the list of properties to fetch in one go.
    static UIA: OnceCell<(IUIAutomation, IUIAutomationCacheRequest)> = const { OnceCell::new() };
}

fn string(value: windows::core::Result<BSTR>) -> String {
    clean(&value.map(|v| v.display().to_string()).unwrap_or_default())
}

/// A fetched property as text. Numbers become text too. A missing one is empty.
fn text(e: &Element, id: UIA_PROPERTY_ID) -> String {
    // SAFETY: plain COM call on a live element.
    clean(&unsafe { e.GetCachedPropertyValue(id) }.map(|v| v.to_string()).unwrap_or_default())
}

fn number(e: &Element, id: UIA_PROPERTY_ID) -> i32 {
    // SAFETY: plain COM call on a live element.
    unsafe { e.GetCachedPropertyValue(id) }.ok().and_then(|v| i32::try_from(&v).ok()).unwrap_or(0)
}

fn selected(e: &Element) -> bool {
    // SAFETY: plain COM call on a live element.
    unsafe { e.GetCachedPropertyValue(UIA_SelectionItemIsSelectedPropertyId) }.ok().and_then(|v| bool::try_from(&v).ok()).unwrap_or(false)
}

fn control(e: &Element) -> i32 {
    // SAFETY: plain COM call on a live element.
    unsafe { e.CachedControlType() }.map(|c| c.0).unwrap_or(0)
}

/// The address of a link or a page. Browsers report it as the element's value.
fn address(e: &Element) -> String {
    let value = text(e, UIA_ValueValuePropertyId);
    if value.is_empty() { text(e, UIA_LegacyIAccessibleValuePropertyId) } else { value }
}

/// Do the element's main action. It sits under a different pattern for each kind of control, so try each in turn.
fn press(e: &Element) -> windows::core::Result<()> {
    // SAFETY: plain COM calls on a live element. A pattern the element lacks comes back as an error.
    unsafe {
        if let Ok(button) = e.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
            return button.Invoke();
        }
        if let Ok(checkbox) = e.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
            return checkbox.Toggle();
        }
        if let Ok(option) = e.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
            return option.Select();
        }
        e.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)?.DoDefaultAction()
    }
}

// MARK: - Page nodes

/// One element in the page tree.
pub(crate) struct Node(Element);

impl Node {
    /// The element with fresh properties, and its children with theirs. One round trip to the browser.
    fn load(&self) -> Option<(Element, Vec<Element>)> {
        UIA.with(|uia| {
            let (_, request) = uia.get()?;
            // SAFETY: plain COM calls on a live element.
            unsafe {
                let fresh = self.0.BuildUpdatedCache(request).ok()?;
                let mut kids = Vec::new();
                // An element with no children gives an error here, not an empty list.
                if let Ok(list) = fresh.GetCachedChildren() {
                    kids.extend((0..list.Length().unwrap_or(0)).filter_map(|n| list.GetElement(n).ok()));
                }
                Some((fresh, kids))
            }
        })
    }

    pub(crate) fn read(&self) -> (Info, Vec<Item>) {
        let Some((e, kids)) = self.load() else {
            return (Info { kind: Kind::Plain, role: String::new(), label: String::new(), value: String::new(), url: String::new() }, Vec::new());
        };
        let control = control(&e);
        // SAFETY: plain COM calls on a live element.
        let (label, mut role) = unsafe { (string(e.CachedName()), string(e.CachedAriaRole())) };
        let (mut value, mut url) = (String::new(), String::new());
        // ponytail: trusts the browser's name. Read the inner text like mac.rs if buttons show up nameless.
        let kind = if role == "heading" {
            Kind::Leaf("heading")
        } else if let Some(suffix) = leaf(control) {
            match suffix {
                "input" | "select" => value = text(&e, UIA_ValueValuePropertyId),
                "slider" => value = text(&e, UIA_RangeValueValuePropertyId),
                "chk" => value = u8::from(number(&e, UIA_ToggleToggleStatePropertyId) == ToggleState_On.0).to_string(),
                "radio" => value = u8::from(selected(&e)).to_string(),
                "link" => url = address(&e),
                _ => {}
            }
            if role.is_empty() {
                role = suffix.to_string();
            }
            Kind::Leaf(suffix)
        } else if control == TEXT && kids.is_empty() {
            Kind::Text
        } else if let Some(suffix) = landmark(&role, number(&e, UIA_LandmarkTypePropertyId)) {
            Kind::Dir { suffix, landmark: true }
        } else if let Some(suffix) = container(control) {
            Kind::Dir { suffix, landmark: false }
        } else if !label.is_empty() && matches!(control, GROUP | PANE) {
            // Only plain groups. List items and table cells are named after their whole text.
            Kind::Dir { suffix: "group", landmark: false }
        } else {
            Kind::Plain
        };
        let items = kids.into_iter().enumerate().map(|(n, kid)| Item::Node(n, Node(kid))).collect();
        (Info { kind, role, label, value, url }, items)
    }

    pub(crate) fn children(&self) -> Vec<Node> {
        self.load().map(|(_, kids)| kids.into_iter().map(Node).collect()).unwrap_or_default()
    }

    pub(crate) fn value(&self) -> String {
        // SAFETY: plain COM call on a live element.
        unsafe { self.0.GetCurrentPropertyValue(UIA_ValueValuePropertyId) }.map(|v| v.to_string()).unwrap_or_default()
    }

    pub(crate) fn press(&self) -> Result<()> {
        press(&self.0).map_err(|e| format!("error {:#x}", e.code().0))
    }

    pub(crate) fn set_text(&self, text: &str) -> Result<()> {
        let refused = |_| "It may not be a text field.".to_string();
        // SAFETY: plain COM calls on a live element.
        unsafe {
            let _ = self.0.SetFocus();
            let field = self.0.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).map_err(refused)?;
            field.SetValue(&BSTR::from(text)).map_err(refused)
        }
    }
}

// MARK: - Browsers, windows, tabs

/// The browser that owns a window, found by the name of its program file.
fn owner(window: HWND) -> Option<&'static str> {
    let mut buffer = [0u16; 1024];
    let (mut process_id, mut length) = (0, buffer.len() as u32);
    // SAFETY: the out pointers are valid for the calls, and the handle is closed before leaving.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process_id));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()?;
        let found = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut length);
        let _ = CloseHandle(process);
        found.ok()?;
    }
    let path = String::from_utf16_lossy(&buffer[..length as usize]).to_lowercase();
    let file = path.rsplit('\\').next()?;
    browsers().iter().find(|b| b.1 == file).map(|b| b.0)
}

/// Browser windows on screen, front to back.
fn windows() -> Vec<(&'static str, HWND)> {
    let mut out = Vec::new();
    // SAFETY: plain window queries. A window that closes meanwhile just fails the next call.
    unsafe {
        let mut next = GetTopWindow(None);
        while let Ok(window) = next {
            // Browsers also own helper windows. Those are hidden or have no title.
            if IsWindowVisible(window).as_bool() && GetWindowTextLengthW(window) > 0 {
                out.extend(owner(window).map(|browser| (browser, window)));
            }
            next = GetWindow(window, GW_HWNDNEXT);
        }
    }
    out
}

fn element(window: HWND) -> Option<Element> {
    // SAFETY: plain COM call. A stale window handle comes back as an error.
    UIA.with(|uia| unsafe { uia.get()?.0.ElementFromHandle(window).ok() })
}

/// Walk the window's own controls, not the page. Returns the page root and the tab buttons.
// ponytail: takes the first page found. A docked DevTools pane could win; pick by size if that bites.
fn chrome(window: &Element) -> (Option<Element>, Vec<Element>) {
    let (mut page, mut spare, mut tabs) = (None, None, Vec::new());
    let mut queue = VecDeque::from([(window.clone(), 0)]);
    while let Some((e, depth)) = queue.pop_front() {
        for kid in Node(e).children() {
            match control(&kid.0) {
                // Chromium also calls some empty wrappers documents. Only the page has an address.
                DOCUMENT if !address(&kid.0).is_empty() => {
                    page.get_or_insert(kid.0);
                }
                DOCUMENT => {
                    spare.get_or_insert(kid.0);
                }
                TAB_ITEM => tabs.push(kid.0),
                _ if depth < 15 => queue.push_back((kid.0, depth + 1)),
                _ => {}
            }
        }
    }
    (page.or(spare), tabs)
}

/// The page in a browser's front window.
pub(crate) struct Page {
    pub root: Node,
    pub title: String,
    pub url: String,
}

/// A running browser, by name.
pub(crate) struct App(&'static str);

impl App {
    pub(crate) fn running(name: &str) -> Option<App> {
        windows().into_iter().find(|w| w.0 == name).map(|w| App(w.0))
    }

    /// The app, started if needed. An address opens in a new tab.
    pub(crate) fn open(name: &str, url: Option<&str>) -> Result<App> {
        let (name, file) = browsers().into_iter().find(|b| b.0 == name).ok_or_else(|| format!("Unknown browser: {name}"))?;
        if App::running(name).is_none() || url.is_some() {
            let file = program(file).ok_or_else(|| format!("{name} is not installed."))?;
            // Chromium builds the page tree for certain when started with this flag.
            let flag = if name == "firefox" { "" } else { "--force-renderer-accessibility" };
            // In quotes, so the address stays one argument.
            let address = url.map(|u| format!(" \"{}\"", u.replace('"', "%22"))).unwrap_or_default();
            let flag = HSTRING::from(format!("{flag}{address}"));
            let mut start = SHELLEXECUTEINFOW {
                cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
                // No error dialog when the browser is missing.
                fMask: SEE_MASK_FLAG_NO_UI,
                lpFile: PCWSTR(file.as_ptr()),
                lpParameters: PCWSTR(flag.as_ptr()),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            // SAFETY: the struct and its strings live until the call returns.
            if unsafe { ShellExecuteExW(&mut start) }.is_err() {
                return Err(format!("{name} is not installed."));
            }
            for _ in 0..40 {
                if App::running(name).is_some() {
                    break;
                }
                sleep(Duration::from_millis(250));
            }
        }
        App::running(name).ok_or_else(|| format!("Could not start {name}."))
    }

    /// The page root in the browser's front window, and that window.
    fn front(&self) -> Option<(Element, Element)> {
        let window = element(windows().into_iter().find(|w| w.0 == self.0)?.1)?;
        Some((chrome(&window).0?, window))
    }

    pub(crate) fn page(&self) -> Option<Page> {
        let (page, window) = self.front()?;
        // SAFETY: plain COM calls on live elements.
        let mut title = unsafe { string(page.CachedName()) };
        if title.is_empty() {
            title = unsafe { string(window.CurrentName()) };
        }
        let url = address(&page);
        Some(Page { root: Node(page), title, url })
    }

    pub(crate) fn loaded(&self) -> bool {
        // ponytail: a page marks itself "busy" while it loads. If a browser does not say so, this is just "a page exists".
        // SAFETY: plain COM call on a live element.
        self.front().is_some_and(|(page, _)| !unsafe { string(page.CurrentAriaProperties()) }.contains("busy=true"))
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
            let _ = press(button);
        }
        // SAFETY: plain COM call on a live element. Focus brings the window to the front.
        let _ = unsafe { self.window.SetFocus() };
    }
}

/// Tabs in every open browser. `chosen` is the browser whose front tab gets the `*`.
pub(crate) fn tabs(chosen: Option<&str>) -> Vec<Tab> {
    let (mut out, windows) = (Vec::new(), windows());
    for (browser, _) in browsers() {
        let own = windows.iter().filter(|w| w.0 == browser).filter_map(|w| element(w.1));
        for (n, window) in own.enumerate() {
            let is_main = chosen == Some(browser) && n == 0;
            let buttons = chrome(&window).1;
            if buttons.is_empty() {
                // SAFETY: plain COM call on a live element.
                let title = unsafe { string(window.CurrentName()) };
                out.push(Tab { browser, title, current: is_main, window: window.clone(), button: None });
            }
            for button in buttons {
                // Chromium adds " - Memory usage - 23.0 MB" to the name.
                // SAFETY: plain COM call on a live element.
                let name = unsafe { string(button.CachedName()) };
                let title = name.split(" - Memory usage").next().unwrap_or_default().to_string();
                out.push(Tab { browser, title, current: is_main && selected(&button), window: window.clone(), button: Some(button) });
            }
        }
    }
    out
}

/// The browser whose window is closest to the front.
pub(crate) fn front() -> Option<&'static str> {
    windows().first().map(|w| w.0)
}

/// Windows asks for no permission. This only connects to UI Automation.
pub(crate) fn check_access() -> Result<()> {
    let connect = || -> windows::core::Result<(IUIAutomation, IUIAutomationCacheRequest)> {
        // SAFETY: standard COM start-up. The objects are used on this thread only.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let request = automation.CreateCacheRequest()?;
            for id in PROPERTIES {
                request.AddProperty(id)?;
            }
            // Fetch an element together with its children. Take every node, not only the ones Windows calls controls.
            request.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0))?;
            request.SetTreeFilter(&automation.RawViewCondition()?)?;
            Ok((automation, request))
        }
    };
    let uia = connect().map_err(|e| format!("Could not connect to UI Automation: {e}"))?;
    UIA.with(|cell| cell.set(uia).ok());
    Ok(())
}
