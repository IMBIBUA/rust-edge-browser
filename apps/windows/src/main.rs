#![windows_subsystem = "windows"]

//! Windows 极薄原生浏览器外壳（Edge Fluent 风格多标签版）：
//! - 纯 Win32 GDI 自绘顶栏（零额外依赖、极小体积、无 3D 丑按钮、无 Z-order 遮挡）。
//! - 接入 `browser-core`：广告/追踪拦截、多标签休眠调度、历史联想。
//! - 支持：标签页独立 × 关闭、中键关闭、+ 号紧跟标签右侧、target="_blank" 自动开新标签、
//!   Ctrl+T / Ctrl+W / Ctrl+L / F5 快捷键。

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
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, SourceChangedEventHandler,
    WebResourceRequestedEventHandler,
};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, InvalidateRect, Rectangle, RoundRect, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, FONT_CHARSET,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY, HBRUSH, HDC, HFONT, PAINTSTRUCT,
    PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, GetKeyState, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, LoadCursorW, MessageBoxW, PostQuitMessage,
    RegisterClassExW, SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, ES_AUTOHSCROLL, HMENU,
    IDC_ARROW, MB_ICONERROR, MB_OK, MSG, SWP_NOZORDER, SW_SHOW, WINDOW_STYLE, WM_CLOSE,
    WM_CTLCOLOREDIT, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
    WM_MOUSEMOVE, WM_PAINT, WM_SETFONT, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD,
    WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
};

// Edge 配色方案（COLORREF 格式为 0x00BBGGRR）
const CLR_TAB_BAR_BG: COLORREF = COLORREF(0x00EAE3DE); // #DEE3EA 柔冷灰蓝
const CLR_TAB_HOVER: COLORREF = COLORREF(0x00DFD4CD);  // #CDD4DF
const CLR_TAB_SEP: COLORREF = COLORREF(0x00C9C0B9);    // #B9C0C9
const CLR_WHITE: COLORREF = COLORREF(0x00FFFFFF);      // #FFFFFF
const CLR_NAV_BORDER: COLORREF = COLORREF(0x00E5E0DC); // #DCE0E5
const CLR_BTN_HOVER: COLORREF = COLORREF(0x00F2F0EE);  // #EEF0F2
const CLR_PILL_BG: COLORREF = COLORREF(0x00F5F3F1);    // #F1F3F5
const CLR_PILL_BORDER: COLORREF = COLORREF(0x00E2DDD8);// #D8DDE2
const CLR_EDGE_BLUE: COLORREF = COLORREF(0x00C06700);  // #0067C0
const CLR_SHIELD_BG: COLORREF = COLORREF(0x00FBEFE8);  // #E8EFFB
const CLR_SHIELD_HOVER: COLORREF = COLORREF(0x00F5E4D6);
const CLR_SHIELD_OFF_BG: COLORREF = COLORREF(0x00F0F0F0);
const CLR_TEXT: COLORREF = COLORREF(0x00242424);       // #242424
const CLR_TEXT_MUTED: COLORREF = COLORREF(0x00666666); // #666666
const CLR_CLOSE_HOVER_BG: COLORREF = COLORREF(0x00E3DFDB);

const ID_EDIT_URL: usize = 1005;
const EM_SETSEL: u32 = 0x00B1;
const TIMER_HIBERNATE_CHECK: usize = 9001;
const MAX_LIVE_WEBVIEWS: usize = 6;
const IDLE_HIBERNATE_SECS: u64 = 10 * 60;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HitTarget {
    None,
    Tab(TabId),
    TabClose(TabId),
    NewTab,
    Back,
    Forward,
    Reload,
    Home,
    Adblock,
}

#[derive(Clone, Copy)]
struct RectHit {
    rect: RECT,
    target: HitTarget,
}

fn pt_in_rect(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn px(logical: i32, dpi: u32) -> i32 {
    ((logical as i64 * dpi as i64) + 48) as i32 / 96
}

struct WebViewSlot {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

struct AppState {
    hwnd: HWND,
    url_edit: HWND,
    ui_font: HFONT,
    tab_font: HFONT,
    icon_font: HFONT,
    small_font: HFONT,
    pill_brush: HBRUSH,
    env: Option<ICoreWebView2Environment>,
    slots: HashMap<TabId, WebViewSlot>,
    tabs: TabManager,
    adblocker: AdBlocker,
    history: OmniboxIndex,
    hover: HitTarget,
    hits: Vec<RectHit>,
    dpi: u32,
}

impl AppState {
    fn new(hwnd: HWND, url_edit: HWND, dpi: u32) -> Self {
        let ui_font = make_font(-px(14, dpi), 400, w!("Segoe UI"));
        let tab_font = make_font(-px(13, dpi), 400, w!("Segoe UI"));
        let icon_font = make_font(-px(16, dpi), 400, w!("Segoe UI"));
        let small_font = make_font(-px(12, dpi), 500, w!("Segoe UI"));
        let pill_brush = unsafe { CreateSolidBrush(CLR_PILL_BG) };
        Self {
            hwnd,
            url_edit,
            ui_font,
            tab_font,
            icon_font,
            small_font,
            pill_brush,
            env: None,
            slots: HashMap::new(),
            tabs: TabManager::new(MAX_LIVE_WEBVIEWS, Duration::from_secs(IDLE_HIBERNATE_SECS)),
            adblocker: AdBlocker::with_builtin_rules(),
            history: OmniboxIndex::new(500),
            hover: HitTarget::None,
            hits: Vec::new(),
            dpi,
        }
    }

    fn tab_bar_h(&self) -> i32 {
        px(38, self.dpi)
    }

    fn nav_bar_h(&self) -> i32 {
        px(44, self.dpi)
    }

    fn header_h(&self) -> i32 {
        self.tab_bar_h() + self.nav_bar_h()
    }

    fn client_size(&self) -> (i32, i32) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        (rc.right.max(320), rc.bottom.max(200))
    }

    fn webview_rect(&self) -> RECT {
        let (w, h) = self.client_size();
        let top = self.header_h();
        RECT {
            left: 0,
            top,
            right: w.max(1),
            bottom: h.max(top + 1),
        }
    }

    fn update_window_title(&self) {
        let page_title = self
            .tabs
            .active_tab()
            .map(|t| t.title.as_str())
            .unwrap_or("新标签页");
        let full = format!("{page_title} — Rust Edge");
        let wide = HSTRING::from(full);
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &wide);
        }
        self.invalidate_header();
    }

    fn invalidate_header(&self) {
        let (w, _) = self.client_size();
        let rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: self.header_h(),
        };
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&rc), false);
        }
    }

    fn set_url_bar(&self, url: &str) {
        let wide = HSTRING::from(url);
        unsafe {
            let _ = SetWindowTextW(self.url_edit, &wide);
        }
    }

    fn layout_controls(&mut self) {
        let (w, _) = self.client_size();
        let d = self.dpi;
        let nav_y = self.tab_bar_h();
        let nav_h = self.nav_bar_h();

        // 地址栏胶囊左侧起始（4 个扁平图标按钮之后）
        let pill_left = px(154, d);
        let shield_w = px(92, d);
        let right_margin = px(10, d);
        let pill_right = (w - shield_w - right_margin - px(8, d)).max(pill_left + px(100, d));

        let edit_h = px(20, d);
        let edit_y = nav_y + (nav_h - edit_h) / 2;
        let edit_x = pill_left + px(14, d);
        let edit_w = (pill_right - pill_left - px(28, d)).max(60);

        unsafe {
            let _ = SetWindowPos(
                self.url_edit,
                None,
                edit_x,
                edit_y,
                edit_w,
                edit_h,
                SWP_NOZORDER,
            );
        }
        self.resize_active_webview();
        self.invalidate_header();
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

    fn paint_header(&mut self, hdc: HDC) {
        let (w, _) = self.client_size();
        let d = self.dpi;
        let tab_bar_h = self.tab_bar_h();
        let nav_bar_h = self.nav_bar_h();
        let header_h = tab_bar_h + nav_bar_h;

        self.hits.clear();

        unsafe {
            SetBkMode(hdc, TRANSPARENT);

            // 1. 背景填充：标签栏灰蓝底 + 导航栏纯白底
            let br_tab_bg = CreateSolidBrush(CLR_TAB_BAR_BG);
            let tab_bar_rc = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: tab_bar_h,
            };
            FillRect(hdc, &tab_bar_rc, br_tab_bg);
            let _ = DeleteObject(br_tab_bg.into());

            let br_white = CreateSolidBrush(CLR_WHITE);
            let nav_bar_rc = RECT {
                left: 0,
                top: tab_bar_h,
                right: w,
                bottom: header_h,
            };
            FillRect(hdc, &nav_bar_rc, br_white);
            let _ = DeleteObject(br_white.into());

            // 2. 多标签页绘制（仿 Edge 圆角顶部融合标签）
            let tab_count = self.tabs.tabs().len();
            let left_pad = px(8, d);
            let plus_size = px(30, d);
            let avail = (w - left_pad - plus_size - px(16, d)).max(px(80, d));
            let tab_w = if tab_count > 0 {
                (avail / tab_count as i32).clamp(px(82, d), px(220, d))
            } else {
                px(180, d)
            };
            let active_id = self.tabs.active_id();
            let tab_top = px(6, d);
            let tab_radius = px(14, d);
            let tabs_snapshot: Vec<(TabId, String)> = self
                .tabs
                .tabs()
                .iter()
                .map(|t| (t.id, t.title.clone()))
                .collect();

            let mut cur_x = left_pad;
            for (idx, (tid, title)) in tabs_snapshot.iter().enumerate() {
                let is_active = Some(*tid) == active_id;
                let is_hovered =
                    self.hover == HitTarget::Tab(*tid) || self.hover == HitTarget::TabClose(*tid);
                let tab_rc = RECT {
                    left: cur_x,
                    top: tab_top,
                    right: cur_x + tab_w,
                    bottom: tab_bar_h,
                };

                if is_active {
                    let br = CreateSolidBrush(CLR_WHITE);
                    let pen = CreatePen(PS_SOLID, 1, CLR_WHITE);
                    let old_br = SelectObject(hdc, br.into());
                    let old_pen = SelectObject(hdc, pen.into());
                    // 多画一段到底部，无缝接通下方白色导航栏
                    let _ = RoundRect(
                        hdc,
                        tab_rc.left,
                        tab_rc.top,
                        tab_rc.right,
                        tab_bar_h + tab_radius,
                        tab_radius,
                        tab_radius,
                    );
                    SelectObject(hdc, old_br);
                    SelectObject(hdc, old_pen);
                    let _ = DeleteObject(br.into());
                    let _ = DeleteObject(pen.into());
                } else if is_hovered {
                    let br = CreateSolidBrush(CLR_TAB_HOVER);
                    let pen = CreatePen(PS_SOLID, 1, CLR_TAB_HOVER);
                    let old_br = SelectObject(hdc, br.into());
                    let old_pen = SelectObject(hdc, pen.into());
                    let _ = RoundRect(
                        hdc,
                        tab_rc.left + px(2, d),
                        tab_rc.top + px(1, d),
                        tab_rc.right - px(2, d),
                        tab_bar_h - px(3, d),
                        px(10, d),
                        px(10, d),
                    );
                    SelectObject(hdc, old_br);
                    SelectObject(hdc, old_pen);
                    let _ = DeleteObject(br.into());
                    let _ = DeleteObject(pen.into());
                } else if idx > 0 {
                    // 非活跃标签之间画细分隔线
                    let prev_active = tabs_snapshot
                        .get(idx - 1)
                        .map(|(pid, _)| Some(*pid) == active_id)
                        .unwrap_or(false);
                    if !prev_active {
                        let sep_rc = RECT {
                            left: cur_x,
                            top: tab_top + px(6, d),
                            right: cur_x + 1,
                            bottom: tab_bar_h - px(7, d),
                        };
                        let br_sep = CreateSolidBrush(CLR_TAB_SEP);
                        FillRect(hdc, &sep_rc, br_sep);
                        let _ = DeleteObject(br_sep.into());
                    }
                }

                // 标签内右侧 × 关闭按钮
                let close_sz = px(20, d);
                let close_rc = RECT {
                    left: tab_rc.right - close_sz - px(7, d),
                    top: tab_rc.top + (tab_bar_h - tab_rc.top - close_sz) / 2,
                    right: tab_rc.right - px(7, d),
                    bottom: tab_rc.top + (tab_bar_h - tab_rc.top + close_sz) / 2,
                };
                if self.hover == HitTarget::TabClose(*tid) {
                    let br = CreateSolidBrush(CLR_CLOSE_HOVER_BG);
                    let pen = CreatePen(PS_SOLID, 1, CLR_CLOSE_HOVER_BG);
                    let old_br = SelectObject(hdc, br.into());
                    let old_pen = SelectObject(hdc, pen.into());
                    let _ = RoundRect(
                        hdc,
                        close_rc.left,
                        close_rc.top,
                        close_rc.right,
                        close_rc.bottom,
                        px(8, d),
                        px(8, d),
                    );
                    SelectObject(hdc, old_br);
                    SelectObject(hdc, old_pen);
                    let _ = DeleteObject(br.into());
                    let _ = DeleteObject(pen.into());
                }

                // 标签标题文字
                let mut text_rc = RECT {
                    left: tab_rc.left + px(12, d),
                    top: tab_rc.top,
                    right: close_rc.left - px(4, d),
                    bottom: tab_rc.bottom,
                };
                let old_font = SelectObject(hdc, self.tab_font.into());
                SetTextColor(hdc, if is_active { CLR_TEXT } else { CLR_TEXT_MUTED });
                let mut title_w: Vec<u16> = title.encode_utf16().collect();
                DrawTextW(
                    hdc,
                    &mut title_w,
                    &mut text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                // 关闭符号 ×
                let mut x_rc = close_rc;
                SetTextColor(
                    hdc,
                    if self.hover == HitTarget::TabClose(*tid) {
                        CLR_TEXT
                    } else {
                        CLR_TEXT_MUTED
                    },
                );
                let mut x_lbl: Vec<u16> = "×".encode_utf16().collect();
                DrawTextW(
                    hdc,
                    &mut x_lbl,
                    &mut x_rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                SelectObject(hdc, old_font);

                self.hits.push(RectHit {
                    rect: close_rc,
                    target: HitTarget::TabClose(*tid),
                });
                self.hits.push(RectHit {
                    rect: tab_rc,
                    target: HitTarget::Tab(*tid),
                });

                cur_x += tab_w;
            }

            // 紧跟最后一个标签右侧的 + 新建标签按钮
            let plus_rc = RECT {
                left: cur_x + px(4, d),
                top: tab_top + px(1, d),
                right: cur_x + px(4, d) + plus_size,
                bottom: tab_top + px(1, d) + plus_size - px(2, d),
            };
            if self.hover == HitTarget::NewTab {
                let br = CreateSolidBrush(CLR_TAB_HOVER);
                let pen = CreatePen(PS_SOLID, 1, CLR_TAB_HOVER);
                let old_br = SelectObject(hdc, br.into());
                let old_pen = SelectObject(hdc, pen.into());
                let _ = RoundRect(
                    hdc,
                    plus_rc.left,
                    plus_rc.top,
                    plus_rc.right,
                    plus_rc.bottom,
                    px(10, d),
                    px(10, d),
                );
                SelectObject(hdc, old_br);
                SelectObject(hdc, old_pen);
                let _ = DeleteObject(br.into());
                let _ = DeleteObject(pen.into());
            }
            let old_font = SelectObject(hdc, self.icon_font.into());
            SetTextColor(hdc, CLR_TEXT);
            let mut plus_lbl: Vec<u16> = "+".encode_utf16().collect();
            let mut plus_text_rc = plus_rc;
            DrawTextW(
                hdc,
                &mut plus_lbl,
                &mut plus_text_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old_font);
            self.hits.push(RectHit {
                rect: plus_rc,
                target: HitTarget::NewTab,
            });

            // 3. 导航栏左侧扁平按钮（← → ↻ ⌂）
            let nav_y = tab_bar_h;
            let btn_sz = px(32, d);
            let btn_top = nav_y + (nav_bar_h - btn_sz) / 2;
            let nav_buttons = [
                (HitTarget::Back, "←", px(8, d)),
                (HitTarget::Forward, "→", px(44, d)),
                (HitTarget::Reload, "↻", px(80, d)),
                (HitTarget::Home, "⌂", px(116, d)),
            ];
            let old_font = SelectObject(hdc, self.icon_font.into());
            for (target, icon, bx) in nav_buttons {
                let brc = RECT {
                    left: bx,
                    top: btn_top,
                    right: bx + btn_sz,
                    bottom: btn_top + btn_sz,
                };
                if self.hover == target {
                    let br = CreateSolidBrush(CLR_BTN_HOVER);
                    let pen = CreatePen(PS_SOLID, 1, CLR_BTN_HOVER);
                    let old_br = SelectObject(hdc, br.into());
                    let old_pen = SelectObject(hdc, pen.into());
                    let _ = RoundRect(
                        hdc,
                        brc.left,
                        brc.top,
                        brc.right,
                        brc.bottom,
                        px(12, d),
                        px(12, d),
                    );
                    SelectObject(hdc, old_br);
                    SelectObject(hdc, old_pen);
                    let _ = DeleteObject(br.into());
                    let _ = DeleteObject(pen.into());
                }
                SetTextColor(hdc, CLR_TEXT);
                let mut lbl: Vec<u16> = icon.encode_utf16().collect();
                let mut trc = brc;
                DrawTextW(
                    hdc,
                    &mut lbl,
                    &mut trc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                self.hits.push(RectHit { rect: brc, target });
            }
            SelectObject(hdc, old_font);

            // 4. Edge 风格圆角胶囊地址栏外框
            let pill_left = px(154, d);
            let shield_w = px(92, d);
            let right_margin = px(10, d);
            let pill_right = (w - shield_w - right_margin - px(8, d)).max(pill_left + px(100, d));
            let pill_top = nav_y + px(6, d);
            let pill_bottom = nav_y + nav_bar_h - px(6, d);
            let pill_border = if GetFocus() == self.url_edit {
                CLR_EDGE_BLUE
            } else {
                CLR_PILL_BORDER
            };

            let br_pill = CreateSolidBrush(CLR_PILL_BG);
            let pen_pill = CreatePen(PS_SOLID, 1, pill_border);
            let old_br = SelectObject(hdc, br_pill.into());
            let old_pen = SelectObject(hdc, pen_pill.into());
            let _ = RoundRect(
                hdc,
                pill_left,
                pill_top,
                pill_right,
                pill_bottom,
                pill_bottom - pill_top,
                pill_bottom - pill_top,
            );
            SelectObject(hdc, old_br);
            SelectObject(hdc, old_pen);
            let _ = DeleteObject(br_pill.into());
            let _ = DeleteObject(pen_pill.into());

            // 5. 右侧盾牌风拦截开关胶囊
            let shield_rc = RECT {
                left: pill_right + px(8, d),
                top: pill_top,
                right: pill_right + px(8, d) + shield_w,
                bottom: pill_bottom,
            };
            let s_bg = if self.adblocker.enabled {
                if self.hover == HitTarget::Adblock {
                    CLR_SHIELD_HOVER
                } else {
                    CLR_SHIELD_BG
                }
            } else {
                CLR_SHIELD_OFF_BG
            };
            let br_s = CreateSolidBrush(s_bg);
            let pen_s = CreatePen(PS_SOLID, 1, s_bg);
            let old_br = SelectObject(hdc, br_s.into());
            let old_pen = SelectObject(hdc, pen_s.into());
            let _ = RoundRect(
                hdc,
                shield_rc.left,
                shield_rc.top,
                shield_rc.right,
                shield_rc.bottom,
                shield_rc.bottom - shield_rc.top,
                shield_rc.bottom - shield_rc.top,
            );
            SelectObject(hdc, old_br);
            SelectObject(hdc, old_pen);
            let _ = DeleteObject(br_s.into());
            let _ = DeleteObject(pen_s.into());

            let s_text = if self.adblocker.enabled {
                format!("拦截 {}", self.adblocker.blocked_count())
            } else {
                "拦截 关".to_string()
            };
            let old_font = SelectObject(hdc, self.small_font.into());
            SetTextColor(
                hdc,
                if self.adblocker.enabled {
                    CLR_EDGE_BLUE
                } else {
                    CLR_TEXT_MUTED
                },
            );
            let mut s_lbl: Vec<u16> = s_text.encode_utf16().collect();
            let mut s_rc = shield_rc;
            DrawTextW(
                hdc,
                &mut s_lbl,
                &mut s_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old_font);
            self.hits.push(RectHit {
                rect: shield_rc,
                target: HitTarget::Adblock,
            });

            // 6. 导航栏底部分隔细线
            let line_rc = RECT {
                left: 0,
                top: header_h - 1,
                right: w,
                bottom: header_h,
            };
            let br_line = CreateSolidBrush(CLR_NAV_BORDER);
            let _ = Rectangle(hdc, 0, header_h - 1, w, header_h);
            FillRect(hdc, &line_rc, br_line);
            let _ = DeleteObject(br_line.into());
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> HitTarget {
        for hit in &self.hits {
            if pt_in_rect(hit.rect, x, y) {
                return hit.target;
            }
        }
        HitTarget::None
    }
}

fn make_font(height: i32, weight: i32, name: PCWSTR) -> HFONT {
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            FONT_CHARSET(1),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(5), // ClearType 锐利字体
            0,
            name,
        )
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

            // 1. 网络请求拦截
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
                                st.invalidate_header();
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

            // 2. 拦截 target="_blank" 新窗口请求，转为浏览器内新标签页打开
            {
                let st_new = Rc::clone(&state_clone);
                let mut token = 0i64;
                let new_win_handler =
                    NewWindowRequestedEventHandler::create(Box::new(move |_wv, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut uri_ptr = PWSTR::null();
                        if unsafe { args.Uri(&mut uri_ptr) }.is_ok() {
                            let uri = take_pwstr(uri_ptr);
                            let _ = unsafe { args.SetHandled(true) };
                            create_tab_and_webview(&st_new, &uri);
                        }
                        Ok(())
                    }));
                unsafe {
                    let _ = webview.add_NewWindowRequested(&new_win_handler, &mut token);
                }
            }

            // 3. 导航开始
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

            // 4. URL 变更（含 SPA）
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

            // 5. 标题变更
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
        st.update_window_title();
        url
    };
    ensure_webview_for_tab(state, target_id, &url_to_restore);
}

fn close_tab_by_id(state: &SharedState, target_id: TabId) {
    let next_active_id = {
        let mut st = state.borrow_mut();
        if st.tabs.tabs().len() <= 1 {
            if let Some(slot) = st.slots.get(&target_id) {
                let home = HSTRING::from(DEFAULT_HOME_URL);
                unsafe {
                    let _ = slot.webview.Navigate(&home);
                }
            }
            return;
        }
        if let Some(slot) = st.slots.remove(&target_id) {
            unsafe {
                let _ = slot.controller.Close();
            }
        }
        let next = st.tabs.close_tab(target_id);
        st.update_window_title();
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

fn handle_click(state: &SharedState, target: HitTarget) {
    match target {
        HitTarget::Tab(id) => switch_to_tab(state, id),
        HitTarget::TabClose(id) => close_tab_by_id(state, id),
        HitTarget::NewTab => create_tab_and_webview(state, DEFAULT_HOME_URL),
        HitTarget::Back => {
            let st = state.borrow();
            if let Some(id) = st.tabs.active_id() {
                if let Some(slot) = st.slots.get(&id) {
                    unsafe {
                        let _ = slot.webview.GoBack();
                    }
                }
            }
        }
        HitTarget::Forward => {
            let st = state.borrow();
            if let Some(id) = st.tabs.active_id() {
                if let Some(slot) = st.slots.get(&id) {
                    unsafe {
                        let _ = slot.webview.GoForward();
                    }
                }
            }
        }
        HitTarget::Reload => {
            let st = state.borrow();
            if let Some(id) = st.tabs.active_id() {
                if let Some(slot) = st.slots.get(&id) {
                    unsafe {
                        let _ = slot.webview.Reload();
                    }
                }
            }
        }
        HitTarget::Home => {
            let st = state.borrow();
            if let Some(id) = st.tabs.active_id() {
                if let Some(slot) = st.slots.get(&id) {
                    let home = HSTRING::from(DEFAULT_HOME_URL);
                    unsafe {
                        let _ = slot.webview.Navigate(&home);
                    }
                }
            }
        }
        HitTarget::Adblock => {
            let mut st = state.borrow_mut();
            st.adblocker.toggle();
            st.invalidate_header();
        }
        HitTarget::None => {}
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            with_state(|state| {
                state.borrow_mut().paint_header(hdc);
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            SetTextColor(hdc, CLR_TEXT);
            SetBkColor(hdc, CLR_PILL_BG);
            if let Some(brush) = with_state(|s| s.borrow().pill_brush) {
                return LRESULT(brush.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            with_state(|state| {
                let mut st = state.borrow_mut();
                let new_hover = st.hit_test(x, y);
                if new_hover != st.hover {
                    st.hover = new_hover;
                    st.invalidate_header();
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            with_state(|state| {
                let target = state.borrow().hit_test(x, y);
                handle_click(state, target);
            });
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            with_state(|state| {
                let target = state.borrow().hit_test(x, y);
                if let HitTarget::Tab(id) | HitTarget::TabClose(id) = target {
                    close_tab_by_id(state, id);
                }
            });
            LRESULT(0)
        }
        WM_SIZE => {
            with_state(|state| {
                state.borrow_mut().layout_controls();
            });
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_HIBERNATE_CHECK {
                with_state(run_hibernate_sweep);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let ctrl_down = (GetKeyState(0x11) as u16 & 0x8000) != 0;
            if ctrl_down {
                match wparam.0 as u8 {
                    b'T' => {
                        with_state(|s| create_tab_and_webview(s, DEFAULT_HOME_URL));
                        return LRESULT(0);
                    }
                    b'W' => {
                        with_state(|s| {
                            let active = s.borrow().tabs.active_id();
                            if let Some(id) = active {
                                close_tab_by_id(s, id);
                            }
                        });
                        return LRESULT(0);
                    }
                    b'L' => {
                        with_state(|s| {
                            let edit = s.borrow().url_edit;
                            let _ = SetFocus(Some(edit));
                            SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                            s.borrow().invalidate_header();
                        });
                        return LRESULT(0);
                    }
                    _ => {}
                }
            }
            if wparam.0 == 0x74 {
                // F5
                with_state(|s| handle_click(s, HitTarget::Reload));
                return LRESULT(0);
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
            hbrBackground: CreateSolidBrush(CLR_TAB_BAR_BG),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            w!("新标签页 — Rust Edge"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1240,
            820,
            None,
            None,
            Some(hinstance.into()),
            None,
        )?;

        let dpi = GetDpiForWindow(hwnd).max(96);

        // 无边框 EDIT，嵌入在自绘的 Edge 圆角胶囊地址栏内
        let url_edit = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            w!("https://www.bing.com"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            160,
            50,
            700,
            20,
            Some(hwnd),
            Some(HMENU(ID_EDIT_URL as _)),
            None,
            None,
        )?;

        let state = Rc::new(RefCell::new(AppState::new(hwnd, url_edit, dpi)));
        SendMessageW(
            url_edit,
            WM_SETFONT,
            Some(WPARAM(state.borrow().ui_font.0 as usize)),
            Some(LPARAM(1)),
        );

        STATE.with(|s| {
            *s.borrow_mut() = Some(Rc::clone(&state));
        });

        state.borrow_mut().layout_controls();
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
