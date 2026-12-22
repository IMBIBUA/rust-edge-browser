#![windows_subsystem = "windows"]

//! Windows 极薄原生浏览器外壳：
//! - 严格上下分区布局：顶层标签栏（30px）+ 导航栏（40px），下方挂载 Edge WebView2（无 Z-order 遮挡）。
//! - 接入 `browser-core`：
//!   1. `AdBlocker` 通过 WebView2 `WebResourceRequested` 在网络请求发出前拦截广告/追踪资源。
//!   2. `TabManager` 管理多标签状态与后台休眠（超过上限自动 `Close()` 底层 WebView2 释放内存）。
//!   3. `OmniboxIndex` 记录浏览历史，支持 URL / 搜索词自动识别。

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::size_of;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use browser_core::{
    normalize_or_search, AdBlocker, OmniboxIndex, TabId, TabManager, DEFAULT_HOME_URL,
    DEFAULT_SEARCH_ENGINE,
};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2Environment, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
};
use webview2_com::{
    take_pwstr, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DocumentTitleChangedEventHandler,
    NavigationStartingEventHandler, SourceChangedEventHandler, WebResourceRequestedEventHandler,
};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION,
    FONT_QUALITY, HFONT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, LoadCursorW, MessageBoxW, PostQuitMessage,
    RegisterClassExW, SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, ES_AUTOHSCROLL, HMENU,
    IDC_ARROW, MB_ICONERROR, MB_OK, MSG, SWP_NOZORDER, SW_SHOW, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND, WM_DESTROY, WM_KEYDOWN, WM_SETFONT, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD,
    WS_EX_CLIENTEDGE, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
};

const TAB_BAR_HEIGHT: i32 = 30;
const NAV_BAR_HEIGHT: i32 = 40;
const HEADER_HEIGHT: i32 = TAB_BAR_HEIGHT + NAV_BAR_HEIGHT;

const ID_BTN_BACK: usize = 1001;
const ID_BTN_FWD: usize = 1002;
const ID_BTN_RELOAD: usize = 1003;
const ID_BTN_HOME: usize = 1004;
const ID_EDIT_URL: usize = 1005;
const ID_BTN_GO: usize = 1006;
const ID_BTN_ADBLOCK: usize = 1007;
const ID_BTN_NEW_TAB: usize = 1008;
const ID_BTN_CLOSE_TAB: usize = 1009;
const ID_TAB_BASE: usize = 2000;
const MAX_VISIBLE_TAB_BUTTONS: usize = 8;

const TIMER_HIBERNATE_CHECK: usize = 9001;
const MAX_LIVE_WEBVIEWS: usize = 5;
const IDLE_HIBERNATE_SECS: u64 = 10 * 60;

struct WebViewSlot {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

struct AppState {
    hwnd: HWND,
    url_edit: HWND,
    go_btn: HWND,
    adblock_btn: HWND,
    new_tab_btn: HWND,
    close_tab_btn: HWND,
    tab_buttons: Vec<(TabId, HWND)>,
    ui_font: HFONT,
    env: Option<ICoreWebView2Environment>,
    slots: HashMap<TabId, WebViewSlot>,
    tabs: TabManager,
    adblocker: AdBlocker,
    history: OmniboxIndex,
}

impl AppState {
    fn new(
        hwnd: HWND,
        url_edit: HWND,
        go_btn: HWND,
        adblock_btn: HWND,
        new_tab_btn: HWND,
        close_tab_btn: HWND,
        ui_font: HFONT,
    ) -> Self {
        Self {
            hwnd,
            url_edit,
            go_btn,
            adblock_btn,
            new_tab_btn,
            close_tab_btn,
            tab_buttons: Vec::new(),
            ui_font,
            env: None,
            slots: HashMap::new(),
            tabs: TabManager::new(MAX_LIVE_WEBVIEWS, Duration::from_secs(IDLE_HIBERNATE_SECS)),
            adblocker: AdBlocker::with_builtin_rules(),
            history: OmniboxIndex::new(500),
        }
    }

    fn webview_rect(&self) -> RECT {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        RECT {
            left: 0,
            top: HEADER_HEIGHT,
            right: rc.right.max(1),
            bottom: rc.bottom.max(HEADER_HEIGHT + 1),
        }
    }

    fn update_window_title(&self) {
        let page_title = self
            .tabs
            .active_tab()
            .map(|t| t.title.as_str())
            .unwrap_or("Rust Edge");
        let shield = if self.adblocker.enabled {
            format!("已拦截 {}", self.adblocker.blocked_count())
        } else {
            "拦截已关闭".to_string()
        };
        let full = format!("{page_title} — Rust Edge [{shield}]");
        let wide = HSTRING::from(full);
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &wide);
        }
        let btn_text = if self.adblocker.enabled {
            format!("拦截:{}", self.adblocker.blocked_count())
        } else {
            "拦截:关".to_string()
        };
        let btn_wide = HSTRING::from(btn_text);
        unsafe {
            let _ = SetWindowTextW(self.adblock_btn, &btn_wide);
        }
    }

    fn set_url_bar(&self, url: &str) {
        let wide = HSTRING::from(url);
        unsafe {
            let _ = SetWindowTextW(self.url_edit, &wide);
        }
    }

    fn layout_toolbar(&self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let w = rc.right.max(420);
        let nav_y = TAB_BAR_HEIGHT + 5;
        let nav_h = NAV_BAR_HEIGHT - 10;

        let url_x = 152;
        let right_controls = 152;
        let url_w = (w - url_x - right_controls).max(120);

        unsafe {
            let _ = SetWindowPos(self.new_tab_btn, None, w - 84, 3, 36, TAB_BAR_HEIGHT - 6, SWP_NOZORDER);
            let _ = SetWindowPos(self.close_tab_btn, None, w - 44, 3, 36, TAB_BAR_HEIGHT - 6, SWP_NOZORDER);
            let _ = SetWindowPos(self.url_edit, None, url_x, nav_y, url_w, nav_h, SWP_NOZORDER);
            let _ = SetWindowPos(self.go_btn, None, url_x + url_w + 6, nav_y, 52, nav_h, SWP_NOZORDER);
            let _ = SetWindowPos(self.adblock_btn, None, url_x + url_w + 62, nav_y, 84, nav_h, SWP_NOZORDER);
        }
    }

    fn sync_tab_buttons(&mut self) {
        for (_, btn_hwnd) in self.tab_buttons.drain(..) {
            unsafe {
                let _ = DestroyWindow(btn_hwnd);
            }
        }

        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let right_reserve = 92;
        let avail_width = (rc.right - right_reserve - 8).max(120);
        let active_id = self.tabs.active_id();
        let tab_list: Vec<(TabId, String)> = self
            .tabs
            .tabs()
            .iter()
            .take(MAX_VISIBLE_TAB_BUTTONS)
            .map(|t| {
                let marker = if Some(t.id) == active_id { "● " } else { "" };
                let label: String = t.title.chars().take(12).collect();
                (t.id, format!("{marker}{label}"))
            })
            .collect();

        let count = tab_list.len().max(1) as i32;
        let btn_w = (avail_width / count).clamp(72, 180);

        for (idx, (tab_id, title)) in tab_list.into_iter().enumerate() {
            let x = 4 + idx as i32 * (btn_w + 2);
            let title_h = HSTRING::from(title);
            let btn = unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    &title_h,
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    x,
                    3,
                    btn_w,
                    TAB_BAR_HEIGHT - 6,
                    Some(self.hwnd),
                    Some(HMENU((ID_TAB_BASE + idx) as _)),
                    None,
                    None,
                )
            };
            if let Ok(btn_hwnd) = btn {
                unsafe {
                    SendMessageW(
                        btn_hwnd,
                        WM_SETFONT,
                        Some(WPARAM(self.ui_font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
                self.tab_buttons.push((tab_id, btn_hwnd));
            }
        }
    }

    fn resize_active_webview(&self) {
        if let Some(active_id) = self.tabs.active_id() {
            if let Some(slot) = self.slots.get(&active_id) {
                let bounds = self.webview_rect();
                unsafe {
                    let _ = slot.controller.SetBounds(bounds);
                }
            }
        }
    }
}

type SharedState = Rc<RefCell<AppState>>;

thread_local! {
    static STATE: RefCell<Option<SharedState>> = const { RefCell::new(None) };
}

fn with_state<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&SharedState) -> R,
{
    STATE.with(|s| s.borrow().as_ref().map(f))
}

fn show_error(hwnd: HWND, text: &str) {
    let msg = HSTRING::from(text);
    unsafe {
        MessageBoxW(Some(hwnd), &msg, w!("Rust Edge 启动失败"), MB_OK | MB_ICONERROR);
    }
}

fn data_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local_app_data).join("RustEdgeBrowser")
    } else {
        std::env::temp_dir().join("RustEdgeBrowser")
    }
}

fn create_tab_and_webview(state: &SharedState, raw_url: &str) {
    let url = normalize_or_search(raw_url, DEFAULT_SEARCH_ENGINE);
    let tab_id = {
        let mut st = state.borrow_mut();
        let id = st.tabs.open_tab(url.clone());
        st.set_url_bar(&url);
        st.sync_tab_buttons();
        st.update_window_title();
        id
    };

    {
        let st = state.borrow();
        for (&id, slot) in &st.slots {
            if id != tab_id {
                unsafe {
                    let _ = slot.controller.SetIsVisible(false);
                }
            }
        }
    }

    ensure_webview_for_tab(state, tab_id, &url);
    run_hibernate_sweep(state);
}

fn ensure_webview_for_tab(state: &SharedState, tab_id: TabId, url: &str) {
    let (env_opt, hwnd, already_exists) = {
        let st = state.borrow();
        (st.env.clone(), st.hwnd, st.slots.contains_key(&tab_id))
    };

    if already_exists {
        let st = state.borrow();
        if let Some(slot) = st.slots.get(&tab_id) {
            unsafe {
                let _ = slot.controller.SetIsVisible(true);
                let _ = slot.controller.SetBounds(st.webview_rect());
            }
        }
        return;
    }

    let Some(env) = env_opt else {
        return;
    };

    let state_clone = Rc::clone(state);
    let nav_url = url.to_string();
    let env_for_handler = env.clone();

    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |res, controller| {
            if res.is_err() {
                return Ok(());
            }
            let Some(controller) = controller else {
                return Ok(());
            };

            let webview = unsafe { controller.CoreWebView2()? };

            unsafe {
                let _ = webview.AddWebResourceRequestedFilter(
                    w!("*"),
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                );
            }

            // 1. 网络请求拦截：接入 browser-core::AdBlocker
            {
                let st_req = Rc::clone(&state_clone);
                let env_resp = env_for_handler.clone();
                let mut token = 0i64;
                let req_handler = WebResourceRequestedEventHandler::create(Box::new(
                    move |_wv, args| {
                        let Some(args) = args else { return Ok(()) };
                        let Ok(req) = (unsafe { args.Request() }) else {
                            return Ok(());
                        };
                        let mut uri_ptr = PWSTR::null();
                        if unsafe { req.Uri(&mut uri_ptr) }.is_err() {
                            return Ok(());
                        }
                        let uri = take_pwstr(uri_ptr);

                        let blocked = {
                            let mut st = st_req.borrow_mut();
                            let hit = st.adblocker.should_block(&uri);
                            if hit {
                                st.update_window_title();
                            }
                            hit
                        };

                        if blocked {
                            if let Ok(resp) = unsafe {
                                env_resp.CreateWebResourceResponse(
                                    None,
                                    403,
                                    w!("Blocked"),
                                    w!("Content-Type: text/plain"),
                                )
                            } {
                                let _ = unsafe { args.SetResponse(&resp) };
                            }
                        }
                        Ok(())
                    },
                ));
                unsafe {
                    let _ = webview.add_WebResourceRequested(&req_handler, &mut token);
                }
            }

            // 2. 导航开始
            {
                let st_nav = Rc::clone(&state_clone);
                let mut token = 0i64;
                let nav_handler = NavigationStartingEventHandler::create(Box::new(
                    move |_wv, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut uri_ptr = PWSTR::null();
                        if unsafe { args.Uri(&mut uri_ptr) }.is_ok() {
                            let uri = take_pwstr(uri_ptr);
                            let mut st = st_nav.borrow_mut();
                            st.tabs.update_url(tab_id, &uri);
                            if st.tabs.active_id() == Some(tab_id) {
                                st.set_url_bar(&uri);
                            }
                        }
                        Ok(())
                    },
                ));
                unsafe {
                    let _ = webview.add_NavigationStarting(&nav_handler, &mut token);
                }
            }

            // 3. URL 变更（支持 SPA 路由）
            {
                let st_src = Rc::clone(&state_clone);
                let mut token = 0i64;
                let src_handler = SourceChangedEventHandler::create(Box::new(move |wv, _| {
                    if let Some(wv) = wv {
                        let mut uri_ptr = PWSTR::null();
                        if unsafe { wv.Source(&mut uri_ptr) }.is_ok() {
                            let uri = take_pwstr(uri_ptr);
                            let mut st = st_src.borrow_mut();
                            st.tabs.update_url(tab_id, &uri);
                            if st.tabs.active_id() == Some(tab_id) {
                                st.set_url_bar(&uri);
                            }
                        }
                    }
                    Ok(())
                }));
                unsafe {
                    let _ = webview.add_SourceChanged(&src_handler, &mut token);
                }
            }

            // 4. 页面标题变更：同步标签栏与本地历史
            {
                let st_title = Rc::clone(&state_clone);
                let mut token = 0i64;
                let title_handler =
                    DocumentTitleChangedEventHandler::create(Box::new(move |wv, _| {
                        if let Some(wv) = wv {
                            let mut title_ptr = PWSTR::null();
                            if unsafe { wv.DocumentTitle(&mut title_ptr) }.is_ok() {
                                let title = take_pwstr(title_ptr);
                                let mut st = st_title.borrow_mut();
                                st.tabs.update_title(tab_id, &title);
                                if let Some(url) = st.tabs.get(tab_id).map(|t| t.url.clone()) {
                                    st.history.record(url, title);
                                }
                                st.sync_tab_buttons();
                                st.update_window_title();
                            }
                        }
                        Ok(())
                    }));
                unsafe {
                    let _ = webview.add_DocumentTitleChanged(&title_handler, &mut token);
                }
            }

            let is_active = {
                let st = state_clone.borrow();
                let active = st.tabs.active_id() == Some(tab_id);
                let bounds = st.webview_rect();
                unsafe {
                    let _ = controller.SetBounds(bounds);
                    let _ = controller.SetIsVisible(active);
                }
                active
            };

            let target = HSTRING::from(nav_url.clone());
            unsafe {
                let _ = webview.Navigate(&target);
            }

            state_clone.borrow_mut().slots.insert(
                tab_id,
                WebViewSlot {
                    controller,
                    webview,
                },
            );

            if is_active {
                state_clone.borrow().resize_active_webview();
            }
            Ok(())
        },
    ));

    unsafe {
        let _ = env.CreateCoreWebView2Controller(hwnd, &handler);
    }
}

fn switch_to_tab(state: &SharedState, target_id: TabId) {
    let url_to_restore = {
        let mut st = state.borrow_mut();
        let Some(meta) = st.tabs.switch_to(target_id) else {
            return;
        };
        let url = meta.url.clone();
        for (&id, slot) in &st.slots {
            unsafe {
                let _ = slot.controller.SetIsVisible(id == target_id);
            }
        }
        st.set_url_bar(&url);
        st.sync_tab_buttons();
        st.update_window_title();
        url
    };

    ensure_webview_for_tab(state, target_id, &url_to_restore);
}

fn close_active_tab(state: &SharedState) {
    let next_active_id = {
        let mut st = state.borrow_mut();
        let Some(cur) = st.tabs.active_id() else {
            return;
        };
        if st.tabs.tabs().len() <= 1 {
            if let Some(slot) = st.slots.get(&cur) {
                let home = HSTRING::from(DEFAULT_HOME_URL);
                unsafe {
                    let _ = slot.webview.Navigate(&home);
                }
            }
            return;
        }
        if let Some(slot) = st.slots.remove(&cur) {
            unsafe {
                let _ = slot.controller.Close();
            }
        }
        let next = st.tabs.close_tab(cur);
        st.sync_tab_buttons();
        next
    };
    if let Some(next_id) = next_active_id {
        switch_to_tab(state, next_id);
    }
}

fn run_hibernate_sweep(state: &SharedState) {
    let to_hibernate = state.borrow_mut().tabs.collect_tabs_to_hibernate();
    if to_hibernate.is_empty() {
        return;
    }
    let mut st = state.borrow_mut();
    for tab_id in to_hibernate {
        if let Some(slot) = st.slots.remove(&tab_id) {
            unsafe {
                let _ = slot.controller.Close();
            }
        }
    }
}

fn navigate_from_url_bar(state: &SharedState) {
    let raw = {
        let st = state.borrow();
        let len = unsafe { GetWindowTextLengthW(st.url_edit) };
        if len <= 0 {
            return;
        }
        let mut buf = vec![0u16; len as usize + 1];
        unsafe {
            GetWindowTextW(st.url_edit, &mut buf);
        }
        String::from_utf16_lossy(&buf[..len as usize])
    };

    let target = normalize_or_search(&raw, DEFAULT_SEARCH_ENGINE);
    let st = state.borrow();
    st.set_url_bar(&target);
    if let Some(active_id) = st.tabs.active_id() {
        if let Some(slot) = st.slots.get(&active_id) {
            let h = HSTRING::from(target);
            unsafe {
                let _ = slot.webview.Navigate(&h);
            }
        }
    }
}

fn init_webview2_env(state: &SharedState) {
    let hwnd = state.borrow().hwnd;
    let user_data = HSTRING::from(data_dir().to_string_lossy().to_string());
    let state_clone = Rc::clone(state);

    let handler =
        CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |res, env| {
            if res.is_err() || env.is_none() {
                show_error(
                    hwnd,
                    "未检测到 Microsoft Edge WebView2 运行时。\n请先安装 Evergreen WebView2 Runtime 后再启动。",
                );
                return Ok(());
            }
            state_clone.borrow_mut().env = env;
            create_tab_and_webview(&state_clone, DEFAULT_HOME_URL);
            Ok(())
        }));

    let res = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &user_data, None, &handler)
    };
    if res.is_err() {
        show_error(
            hwnd,
            "无法初始化 WebView2 环境，请确认系统已安装 Edge WebView2 运行时。",
        );
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SIZE => {
            with_state(|state| {
                let mut st = state.borrow_mut();
                st.layout_toolbar();
                st.sync_tab_buttons();
                st.resize_active_webview();
            });
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_HIBERNATE_CHECK {
                with_state(run_hibernate_sweep);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd_id = wparam.0 & 0xFFFF;
            with_state(|state| match cmd_id {
                ID_BTN_BACK => {
                    let st = state.borrow();
                    if let Some(id) = st.tabs.active_id() {
                        if let Some(slot) = st.slots.get(&id) {
                            let _ = slot.webview.GoBack();
                        }
                    }
                }
                ID_BTN_FWD => {
                    let st = state.borrow();
                    if let Some(id) = st.tabs.active_id() {
                        if let Some(slot) = st.slots.get(&id) {
                            let _ = slot.webview.GoForward();
                        }
                    }
                }
                ID_BTN_RELOAD => {
                    let st = state.borrow();
                    if let Some(id) = st.tabs.active_id() {
                        if let Some(slot) = st.slots.get(&id) {
                            let _ = slot.webview.Reload();
                        }
                    }
                }
                ID_BTN_HOME => {
                    let st = state.borrow();
                    if let Some(id) = st.tabs.active_id() {
                        if let Some(slot) = st.slots.get(&id) {
                            let home = HSTRING::from(DEFAULT_HOME_URL);
                            let _ = slot.webview.Navigate(&home);
                        }
                    }
                }
                ID_BTN_GO => navigate_from_url_bar(state),
                ID_BTN_ADBLOCK => {
                    let mut st = state.borrow_mut();
                    st.adblocker.toggle();
                    st.update_window_title();
                }
                ID_BTN_NEW_TAB => create_tab_and_webview(state, DEFAULT_HOME_URL),
                ID_BTN_CLOSE_TAB => close_active_tab(state),
                id if (ID_TAB_BASE..ID_TAB_BASE + MAX_VISIBLE_TAB_BUTTONS).contains(&id) => {
                    let idx = id - ID_TAB_BASE;
                    let tab_id = state.borrow().tab_buttons.get(idx).map(|(tid, _)| *tid);
                    if let Some(tid) = tab_id {
                        switch_to_tab(state, tid);
                    }
                }
                _ => {}
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == 0x0D {
                let focused = GetFocus();
                let is_url_bar = with_state(|s| s.borrow().url_edit == focused).unwrap_or(false);
                if is_url_bar {
                    with_state(navigate_from_url_bar);
                    return LRESULT(0);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            with_state(|state| {
                let mut st = state.borrow_mut();
                for (_, slot) in st.slots.drain() {
                    let _ = slot.controller.Close();
                }
            });
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn create_button(
    parent: HWND,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
    font: HFONT,
) -> HWND {
    let label = HSTRING::from(text);
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            &label,
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            x,
            y,
            w,
            h,
            Some(parent),
            Some(HMENU(id as _)),
            None,
            None,
        )
        .expect("failed to create button")
    };
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
    hwnd
}

fn main() -> windows::core::Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;

        let hinstance = GetModuleHandleW(None)?;
        let class_name = w!("RustEdgeBrowserWndClass");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: CreateSolidBrush(COLORREF(0x00F5F5F5)),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            w!("Rust Edge — 初始化中..."),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1200,
            800,
            None,
            None,
            Some(hinstance.into()),
            None,
        )?;

        let ui_font = CreateFontW(
            -14,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            FONT_CHARSET(1),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(0),
            0,
            w!("Segoe UI"),
        );

        let new_tab_btn = create_button(hwnd, "+", 1110, 3, 36, TAB_BAR_HEIGHT - 6, ID_BTN_NEW_TAB, ui_font);
        let close_tab_btn = create_button(hwnd, "×", 1150, 3, 36, TAB_BAR_HEIGHT - 6, ID_BTN_CLOSE_TAB, ui_font);

        let nav_y = TAB_BAR_HEIGHT + 5;
        let nav_h = NAV_BAR_HEIGHT - 10;
        create_button(hwnd, "←", 8, nav_y, 32, nav_h, ID_BTN_BACK, ui_font);
        create_button(hwnd, "→", 44, nav_y, 32, nav_h, ID_BTN_FWD, ui_font);
        create_button(hwnd, "↻", 80, nav_y, 32, nav_h, ID_BTN_RELOAD, ui_font);
        create_button(hwnd, "⌂", 116, nav_y, 32, nav_h, ID_BTN_HOME, ui_font);

        let url_edit = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!("https://www.bing.com"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            152,
            nav_y,
            820,
            nav_h,
            Some(hwnd),
            Some(HMENU(ID_EDIT_URL as _)),
            None,
            None,
        )?;
        SendMessageW(
            url_edit,
            WM_SETFONT,
            Some(WPARAM(ui_font.0 as usize)),
            Some(LPARAM(1)),
        );

        let go_btn = create_button(hwnd, "前往", 978, nav_y, 52, nav_h, ID_BTN_GO, ui_font);
        let adblock_btn = create_button(hwnd, "拦截:0", 1034, nav_y, 84, nav_h, ID_BTN_ADBLOCK, ui_font);

        let state = Rc::new(RefCell::new(AppState::new(
            hwnd,
            url_edit,
            go_btn,
            adblock_btn,
            new_tab_btn,
            close_tab_btn,
            ui_font,
        )));
        STATE.with(|s| {
            *s.borrow_mut() = Some(Rc::clone(&state));
        });

        state.borrow().layout_toolbar();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetFocus(Some(url_edit));

        let _ = SetTimer(Some(hwnd), TIMER_HIBERNATE_CHECK, 60_000, None);
        init_webview2_env(&state);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            if msg.message == WM_KEYDOWN && msg.wParam.0 == 0x0D && msg.hwnd == url_edit {
                navigate_from_url_bar(&state);
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        STATE.with(|s| {
            *s.borrow_mut() = None;
        });
        CoUninitialize();
    }
    Ok(())
}
