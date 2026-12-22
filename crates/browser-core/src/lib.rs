//! `browser-core`: 跨平台（Windows / Android）共享的纯 Rust 浏览器核心。
//!
//! 职责边界：
//! - URL 规范化与搜索词识别
//! - 零正则、微秒级域名/关键字广告与追踪拦截器
//! - 多标签状态机与后台空闲休眠调度器
//! - 地址栏前缀/子串历史联想索引

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

/// 默认搜索引擎 URL 模板（`%s` 会被替换为 URL 编码后的查询词）。
pub const DEFAULT_SEARCH_ENGINE: &str = "https://www.bing.com/search?q=%s";
/// 默认新标签页地址。
pub const DEFAULT_HOME_URL: &str = "https://www.bing.com";

/// 将用户输入解析为可直接导航的 URL 或搜索地址。
pub fn normalize_or_search(input: &str, search_template: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return DEFAULT_HOME_URL.to_string();
    }

    // 已有明确协议
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("about:")
        || lower.starts_with("edge://")
        || lower.starts_with("file://")
    {
        return trimmed.to_string();
    }

    // 包含空白字符 -> 搜索词
    if trimmed.chars().any(char::is_whitespace) {
        return build_search_url(trimmed, search_template);
    }

    // 本地主机 / IPv4 / 疑似域名
    let host_part = trimmed.split('/').next().unwrap_or(trimmed);
    let host_only = host_part.split(':').next().unwrap_or(host_part);
    if host_only.eq_ignore_ascii_case("localhost") || is_ipv4(host_only) {
        return format!("http://{trimmed}");
    }
    if host_only.contains('.') && !host_only.starts_with('.') && !host_only.ends_with('.') {
        return format!("https://{trimmed}");
    }

    build_search_url(trimmed, search_template)
}

fn is_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
}

fn build_search_url(query: &str, search_template: &str) -> String {
    let encoded = percent_encode_query(query);
    if search_template.contains("%s") {
        search_template.replace("%s", &encoded)
    } else {
        format!("{search_template}{encoded}")
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

/// 从 URL 中提取小写域名（忽略协议、端口、路径和查询参数）。
pub fn extract_host(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        return Some(&host_port[..=end]);
    }
    let host = host_port.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// 微秒级无正则广告与追踪拦截器。
///
/// 匹配策略：
/// 1. 域名后缀 Hash 集合匹配：按 `.` 逐级剥离，`O(域名层级)` 复杂度。
/// 2. 路径/URL 高频广告追踪特征子串匹配（仅在开启时生效）。
#[derive(Debug, Clone)]
pub struct AdBlocker {
    pub enabled: bool,
    blocked_domains: HashSet<String>,
    blocked_keywords: Vec<String>,
    blocked_count: u64,
}

impl Default for AdBlocker {
    fn default() -> Self {
        Self::with_builtin_rules()
    }
}

impl AdBlocker {
    /// 创建内置常用广告与追踪域名规则的拦截器。
    pub fn with_builtin_rules() -> Self {
        const BUILTIN_DOMAINS: &[&str] = &[
            "doubleclick.net",
            "googlesyndication.com",
            "googleadservices.com",
            "googletagmanager.com",
            "google-analytics.com",
            "adservice.google.com",
            "analytics.tiktok.com",
            "bat.bing.com",
            "ads.yahoo.com",
            "cpro.baidustatic.com",
            "pos.baidu.com",
            "hm.baidu.com",
            "cnzz.com",
            "taboola.com",
            "outbrain.com",
            "scorecardresearch.com",
            "quantserve.com",
            "hotjar.com",
            "mixpanel.com",
            "segment.io",
            "amazon-adsystem.com",
            "adsrvr.org",
            "criteo.com",
            "criteo.net",
            "pubmatic.com",
            "rubiconproject.com",
            "openx.net",
            "moatads.com",
            "pagead2.googlesyndication.com",
        ];

        const BUILTIN_KEYWORDS: &[&str] = &[
            "/pagead/",
            "/adserver/",
            "/doubleclick/",
            "/pixel?",
        ];

        let mut blocker = Self {
            enabled: true,
            blocked_domains: HashSet::with_capacity(BUILTIN_DOMAINS.len()),
            blocked_keywords: BUILTIN_KEYWORDS.iter().map(|s| s.to_string()).collect(),
            blocked_count: 0,
        };
        for domain in BUILTIN_DOMAINS {
            blocker.add_domain(domain);
        }
        blocker
    }

    pub fn add_domain(&mut self, domain: &str) {
        let normalized = domain.trim().trim_start_matches('.').to_ascii_lowercase();
        if !normalized.is_empty() {
            self.blocked_domains.insert(normalized);
        }
    }

    /// 批量加载极简规则文本（支持 `||example.com^`、hosts 格式 `0.0.0.0 example.com` 与纯域名）。
    pub fn load_filter_text(&mut self, content: &str) -> usize {
        let mut added = 0usize;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('!') || line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("||") {
                let domain = rest.split(['^', '/', '$']).next().unwrap_or("");
                if !domain.is_empty() && !domain.contains('*') {
                    self.add_domain(domain);
                    added += 1;
                }
                continue;
            }
            if line.starts_with("0.0.0.0 ") || line.starts_with("127.0.0.1 ") {
                if let Some(domain) = line.split_whitespace().nth(1) {
                    if domain != "localhost" {
                        self.add_domain(domain);
                        added += 1;
                    }
                }
                continue;
            }
            if !line.contains(' ') && !line.contains('/') && line.contains('.') {
                self.add_domain(line);
                added += 1;
            }
        }
        added
    }

    /// 判断请求 URL 是否应被拦截；命中时会自增计数。
    pub fn should_block(&mut self, url: &str) -> bool {
        if !self.enabled {
            return false;
        }
        if self.matches(url) {
            self.blocked_count += 1;
            return true;
        }
        false
    }

    /// 无副作用匹配检查（便于只读多线程场景）。
    pub fn matches(&self, url: &str) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(host) = extract_host(url) {
            let host_lower = host.to_ascii_lowercase();
            let mut candidate = host_lower.as_str();
            loop {
                if self.blocked_domains.contains(candidate) {
                    return true;
                }
                match candidate.find('.') {
                    Some(pos) => candidate = &candidate[pos + 1..],
                    None => break,
                }
            }
        }
        let lower = url.to_ascii_lowercase();
        self.blocked_keywords.iter().any(|kw| lower.contains(kw))
    }

    pub fn blocked_count(&self) -> u64 {
        self.blocked_count
    }

    pub fn domain_count(&self) -> usize {
        self.blocked_domains.len()
    }

    pub fn toggle(&mut self) -> bool {
        self.enabled = !self.enabled;
        self.enabled
    }
}

/// 唯一标签 ID。
pub type TabId = u64;

/// 标签页状态：休眠态只保留元数据，平台外壳可据此安全销毁 WebView 实例释放内存。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabState {
    Active,
    Background,
    Hibernated,
}

#[derive(Debug, Clone)]
pub struct TabMeta {
    pub id: TabId,
    pub url: String,
    pub title: String,
    pub state: TabState,
    pub last_active: Instant,
}

/// 跨平台多标签状态机与休眠调度器。
pub struct TabManager {
    next_id: TabId,
    tabs: Vec<TabMeta>,
    active_id: Option<TabId>,
    idle_hibernate_after: Duration,
    max_live_tabs: usize,
}

impl TabManager {
    pub fn new(max_live_tabs: usize, idle_hibernate_after: Duration) -> Self {
        Self {
            next_id: 1,
            tabs: Vec::new(),
            active_id: None,
            idle_hibernate_after,
            max_live_tabs: max_live_tabs.max(1),
        }
    }

    pub fn open_tab(&mut self, url: impl Into<String>) -> TabId {
        let now = Instant::now();
        let id = self.next_id;
        self.next_id += 1;

        for tab in &mut self.tabs {
            if tab.state == TabState::Active {
                tab.state = TabState::Background;
            }
        }

        self.tabs.push(TabMeta {
            id,
            url: url.into(),
            title: "新标签页".to_string(),
            state: TabState::Active,
            last_active: now,
        });
        self.active_id = Some(id);
        id
    }

    pub fn switch_to(&mut self, id: TabId) -> Option<&TabMeta> {
        let now = Instant::now();
        if !self.tabs.iter().any(|t| t.id == id) {
            return None;
        }
        for tab in &mut self.tabs {
            if tab.id == id {
                tab.state = TabState::Active;
                tab.last_active = now;
            } else if tab.state == TabState::Active {
                tab.state = TabState::Background;
            }
        }
        self.active_id = Some(id);
        self.active_tab()
    }

    pub fn close_tab(&mut self, id: TabId) -> Option<TabId> {
        let pos = self.tabs.iter().position(|t| t.id == id)?;
        self.tabs.remove(pos);

        if self.active_id == Some(id) {
            if self.tabs.is_empty() {
                self.active_id = None;
            } else {
                let new_pos = pos.min(self.tabs.len() - 1);
                let new_id = self.tabs[new_pos].id;
                self.tabs[new_pos].state = TabState::Active;
                self.tabs[new_pos].last_active = Instant::now();
                self.active_id = Some(new_id);
            }
        }
        self.active_id
    }

    pub fn update_url(&mut self, id: TabId, url: impl Into<String>) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            tab.url = url.into();
        }
    }

    pub fn update_title(&mut self, id: TabId, title: impl Into<String>) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            let t = title.into();
            if !t.is_empty() {
                tab.title = t;
            }
        }
    }

    /// 找出需要休眠的后台标签（超过空闲时长或活跃 WebView 数量超出上限），
    /// 并标记为 `Hibernated`，返回它们的 ID 供外壳销毁对应 WebView。
    pub fn collect_tabs_to_hibernate(&mut self) -> Vec<TabId> {
        let now = Instant::now();
        let mut to_hibernate = Vec::new();

        // 1) 超时休眠
        for tab in &mut self.tabs {
            if tab.state == TabState::Background
                && now.duration_since(tab.last_active) >= self.idle_hibernate_after
            {
                tab.state = TabState::Hibernated;
                to_hibernate.push(tab.id);
            }
        }

        // 2) 超过最大常驻数，按最久未访问淘汰
        let mut live_bg: Vec<(usize, Instant)> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.state == TabState::Background)
            .map(|(idx, t)| (idx, t.last_active))
            .collect();

        let live_total = live_bg.len() + usize::from(self.active_id.is_some());
        if live_total > self.max_live_tabs {
            let evict_count = live_total - self.max_live_tabs;
            live_bg.sort_by_key(|(_, ts)| *ts);
            for (idx, _) in live_bg.into_iter().take(evict_count) {
                self.tabs[idx].state = TabState::Hibernated;
                to_hibernate.push(self.tabs[idx].id);
            }
        }

        to_hibernate
    }

    pub fn tabs(&self) -> &[TabMeta] {
        &self.tabs
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.active_id
    }

    pub fn active_tab(&self) -> Option<&TabMeta> {
        let id = self.active_id?;
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn get(&self, id: TabId) -> Option<&TabMeta> {
        self.tabs.iter().find(|t| t.id == id)
    }
}

/// 轻量地址栏历史/书签联想索引。
#[derive(Debug, Default)]
pub struct OmniboxIndex {
    entries: VecDeque<(String, String)>, // (url, title)
    max_entries: usize,
}

impl OmniboxIndex {
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max_entries: max_entries.max(32),
        }
    }

    pub fn record(&mut self, url: impl Into<String>, title: impl Into<String>) {
        let url = url.into();
        let title = title.into();
        if url.is_empty() || url.starts_with("about:") {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(u, _)| u == &url) {
            self.entries.remove(pos);
        }
        self.entries.push_front((url, title));
        while self.entries.len() > self.max_entries {
            self.entries.pop_back();
        }
    }

    pub fn suggest(&self, query: &str, limit: usize) -> Vec<(&str, &str)> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self
                .entries
                .iter()
                .take(limit)
                .map(|(u, t)| (u.as_str(), t.as_str()))
                .collect();
        }
        self.entries
            .iter()
            .filter(|(u, t)| {
                u.to_ascii_lowercase().contains(&q) || t.to_ascii_lowercase().contains(&q)
            })
            .take(limit)
            .map(|(u, t)| (u.as_str(), t.as_str()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_or_search() {
        assert_eq!(
            normalize_or_search("rust-lang.org", DEFAULT_SEARCH_ENGINE),
            "https://rust-lang.org"
        );
        assert_eq!(
            normalize_or_search("http://localhost:8080", DEFAULT_SEARCH_ENGINE),
            "http://localhost:8080"
        );
        assert_eq!(
            normalize_or_search("127.0.0.1:3000/api", DEFAULT_SEARCH_ENGINE),
            "http://127.0.0.1:3000/api"
        );
        assert_eq!(
            normalize_or_search("rust 浏览器", DEFAULT_SEARCH_ENGINE),
            "https://www.bing.com/search?q=rust+%E6%B5%8F%E8%A7%88%E5%99%A8"
        );
    }

    #[test]
    fn test_adblocker_matching() {
        let mut blocker = AdBlocker::with_builtin_rules();
        assert!(blocker.should_block("https://sub.doubleclick.net/pixel.js"));
        assert!(blocker.should_block("https://example.com/pagead/show.js"));
        assert!(!blocker.should_block("https://www.rust-lang.org/"));
        assert_eq!(blocker.blocked_count(), 2);

        let added = blocker.load_filter_text("! comment\n||tracker.example.org^\n0.0.0.0 ads.demo.net\n");
        assert_eq!(added, 2);
        assert!(blocker.matches("https://a.tracker.example.org/collect"));
        assert!(blocker.matches("https://ads.demo.net/banner.png"));
    }

    #[test]
    fn test_tab_manager_hibernation() {
        let mut tm = TabManager::new(2, Duration::from_secs(300));
        let t1 = tm.open_tab("https://a.com");
        let t2 = tm.open_tab("https://b.com");
        let _t3 = tm.open_tab("https://c.com");

        let evicted = tm.collect_tabs_to_hibernate();
        assert_eq!(evicted, vec![t1]);
        assert_eq!(tm.get(t1).unwrap().state, TabState::Hibernated);
        assert_eq!(tm.get(t2).unwrap().state, TabState::Background);
    }
}
