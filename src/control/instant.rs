//! Recognizes exact local commands and hands their updates to the control gate.
use url::Url;

use super::{Action, NormPoint, Target, Update};
use crate::desktop::WindowInfo;

impl Update {
    pub(crate) fn instant_scroll(delta: i32) -> Self {
        Self::Ready(Action::Scroll {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            delta,
        })
    }
}

pub(super) fn parse(text: &str) -> Option<Update> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 80 {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if [" and ", " then ", "然后", "接着", "并且", ";", "，", ","]
        .iter()
        .any(|connector| lower.contains(connector))
    {
        return None;
    }
    if lower.starts_with("open ") {
        return open_url(text["open ".len()..].trim());
    }
    if let Some(web) = parse_web_intent(text) {
        return Some(web);
    }

    let phrase = lower.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
    let phrase = phrase.trim_end_matches(['.', '!', '。', '！']);
    let action = match phrase {
        "clear" | "clear screen" | "clear annotations" | "clear overlay" | "清除标注"
        | "清空标注" => Action::Clear,
        _ => return keys(phrase).or_else(|| scroll_delta(phrase).map(Update::instant_scroll)),
    };
    Some(Update::Ready(action))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AppOrWindowIntent {
    FocusWindow(String),
    OpenApp(String),
}

pub(super) fn parse_app_or_window_intent(
    text: &str,
    active_window: Option<&WindowInfo>,
) -> Option<AppOrWindowIntent> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 36 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if [
        " and ", " then ", "然后", "接着", "并且", ";", "，", ",", "不要", "别", "吗", "?",
        "？", "怎么", "什么", "哪个", "我的", "这个", "那个", "一个",
    ]
    .iter()
    .any(|bad| lower.contains(bad))
    {
        return None;
    }
    let cleaned = trimmed.trim_end_matches(['.', '!', '。', '！']).trim();
    let (is_focus, raw_target) = if let Some(t) = cleaned
        .strip_prefix("切换到")
        .or_else(|| cleaned.strip_prefix("切到"))
        .or_else(|| cleaned.strip_prefix("回到"))
        .or_else(|| cleaned.strip_prefix("帮我切换到"))
        .or_else(|| cleaned.strip_prefix("请切换到"))
    {
        (true, t)
    } else if let Some(t) = cleaned
        .strip_prefix("帮我打开")
        .or_else(|| cleaned.strip_prefix("请帮我打开"))
        .or_else(|| cleaned.strip_prefix("请打开"))
        .or_else(|| cleaned.strip_prefix("打开"))
        .or_else(|| cleaned.strip_prefix("启动"))
        .or_else(|| cleaned.strip_prefix("开启"))
    {
        (false, t)
    } else if lower.starts_with("switch to ") {
        (true, cleaned.get("switch to ".len()..)?)
    } else if lower.starts_with("focus ") {
        (true, cleaned.get("focus ".len()..)?)
    } else if lower.starts_with("launch ") {
        (false, cleaned.get("launch ".len()..)?)
    } else {
        return None;
    };
    let target = raw_target
        .trim()
        .trim_end_matches("窗口")
        .trim_end_matches("应用")
        .trim_end_matches("软件")
        .trim();
    if target.is_empty()
        || target.chars().count() > 24
        || target.contains(['/', '\\', '里', '的', '中'])
        || target.starts_with("http://")
        || target.starts_with("https://")
    {
        return None;
    }
    // Never hijack browser-local nouns as OS app launches while a browser is focused.
    if !is_focus && is_browser(active_window) && is_browser_local_noun(target) {
        return None;
    }
    Some(if is_focus {
        AppOrWindowIntent::FocusWindow(target.to_owned())
    } else {
        AppOrWindowIntent::OpenApp(target.to_owned())
    })
}

pub(super) fn is_browser_local_noun(target: &str) -> bool {
    matches!(
        target.trim().to_ascii_lowercase().as_str(),
        "设置"
            | "历史"
            | "历史记录"
            | "下载"
            | "书签"
            | "扩展"
            | "开发者工具"
            | "settings"
            | "history"
            | "downloads"
            | "bookmarks"
    )
}

pub(super) fn needs_active_window_for_app_intent(intent: &AppOrWindowIntent) -> bool {
    matches!(intent, AppOrWindowIntent::OpenApp(target) if is_browser_local_noun(target))
}

pub(super) fn app_candidates(query: &str) -> Vec<String> {
    let q = query.trim();
    let lower = q.to_ascii_lowercase();
    let aliases: &[&str] = match lower.as_str() {
        "codex" | "chatgpt" | "openai" | "codex桌面" | "codex客户端" => {
            &["chatgpt", "ChatGPT", "codex"]
        }
        "浏览器" | "谷歌浏览器" | "谷歌" | "chrome" | "google chrome" => &[
            "Google-chrome",
            "google-chrome",
            "com.google.Chrome",
            "firefox",
        ],
        "火狐" | "火狐浏览器" | "firefox" => &["firefox", "Mozilla Firefox"],
        "微信" | "wechat" => &["微信", "wechat"],
        "飞书" | "feishu" | "lark" => &["飞书", "bytedance-feishu", "feishu", "Lark"],
        "钉钉" | "dingtalk" => &["钉钉", "com.alibabainc.dingtalk", "dingtalk"],
        "文件管理器" | "文件夹" | "文件" | "主文件夹" | "资源管理器" | "files" | "nautilus" => &[
            "主文件夹",
            "org.gnome.Nautilus",
            "nautilus",
            "Files",
            "explorer",
        ],
        "终端" | "命令行" | "terminal" => &[
            "org.gnome.Terminal",
            "gnome-terminal",
            "xfce4-terminal",
            "wt",
        ],
        "文本编辑器" | "文档编辑器" | "记事本" | "编辑器" | "text editor" | "notepad" => &[
            "org.gnome.TextEditor",
            "sublime_text",
            "gedit",
            "notepad",
        ],
        "vscode" | "vs code" | "代码编辑器" => &[
            "Visual Studio Code",
            "com.microsoft.VSCode",
            "code",
        ],
        "cursor" => &["Cursor", "cursor"],
        "opencode" => &["opencode-desktop", "ai.opencode.desktop", "OpenCode"],
        "antigravity" => &["antigravity-app", "Antigravity"],
        "计算器" | "calculator" => &["org.gnome.Calculator", "gnome-calculator", "Calculator"],
        "设置" | "系统设置" | "settings" => &["gnome-control-center", "Settings"],
        "画图" | "绘图" | "画板" => &["gimp", "inkscape", "krita", "pinta", "kolourpaint", "mspaint"],
        _ => &[],
    };
    let mut out = Vec::with_capacity(aliases.len() + 1);
    for &alias in aliases {
        if !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(alias)) {
            out.push(alias.to_owned());
        }
    }
    if !q.is_empty() && !out.iter().any(|existing| existing.eq_ignore_ascii_case(q)) {
        out.push(q.to_owned());
    }
    out
}

fn percent_encode_query(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len() * 2);
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char);
            }
            b' ' => encoded.push('+'),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                encoded.push('%');
                encoded.push(HEX[(byte >> 4) as usize] as char);
                encoded.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    encoded
}

fn parse_web_intent(text: &str) -> Option<Update> {
    let cleaned = text.trim().trim_end_matches(['.', '!', '。', '！']).trim();
    if cleaned.is_empty() || cleaned.chars().count() > 72 {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if ["不要", "别", "吗", "?", "？"].iter().any(|b| lower.contains(b)) {
        return None;
    }
    let exact_site = match lower.as_str() {
        "打开百度" => Some("https://www.baidu.com"),
        "打开b站" | "打开哔哩哔哩" | "打开bilibili" => Some("https://www.bilibili.com"),
        "打开知乎" => Some("https://www.zhihu.com"),
        "打开github" => Some("https://github.com"),
        "打开谷歌" | "打开google" => Some("https://www.google.com"),
        "打开白板" | "打开在线画图" | "打开在线白板" | "打开excalidraw" => {
            Some("https://excalidraw.com")
        }
        _ => None,
    };
    if let Some(url) = exact_site {
        return Some(Update::SemanticAction {
            intent: "open_url".into(),
            target: url.into(),
            expected_effect: "Open website".into(),
        });
    }
    let templates: &[(&[&str], &str)] = &[
        (
            &[
                "在谷歌搜索", "在谷歌搜", "谷歌搜索", "谷歌搜", "用谷歌搜索", "用谷歌搜",
                "google搜索", "google搜",
            ],
            "https://www.google.com/search?q=",
        ),
        (
            &["在b站搜索", "在b站搜", "b站搜索", "b站搜", "哔哩哔哩搜索", "在哔哩哔哩搜索"],
            "https://search.bilibili.com/all?keyword=",
        ),
        (
            &["在知乎搜索", "在知乎搜", "知乎搜索", "知乎搜"],
            "https://www.zhihu.com/search?type=content&q=",
        ),
        (
            &["在github搜索", "在github搜", "github搜索", "github搜"],
            "https://github.com/search?q=",
        ),
        (
            &[
                "打开浏览器搜索", "打开浏览器搜", "在浏览器搜索", "在浏览器搜", "浏览器搜索",
                "百度搜索", "百度搜", "用百度搜索", "用百度搜", "帮我搜索", "帮我搜一下",
                "帮我搜", "搜索一下", "搜一下",
            ],
            "https://www.baidu.com/s?wd=",
        ),
    ];
    for &(prefixes, base) in templates {
        for &prefix in prefixes {
            if lower.starts_with(prefix) {
                let query = cleaned.get(prefix.len()..)?.trim();
                if query.is_empty() || query.chars().count() > 60 {
                    return None;
                }
                let url = format!("{base}{}", percent_encode_query(query));
                return Some(Update::SemanticAction {
                    intent: "open_url".into(),
                    target: url,
                    expected_effect: "Open web search".into(),
                });
            }
        }
    }
    None
}

pub(super) fn scroll_followup(text: &str, last_delta: i32) -> Option<Update> {
    if last_delta == 0 {
        return None;
    }
    let phrase = text
        .trim()
        .to_ascii_lowercase()
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let phrase = phrase.trim_end_matches(['.', '!', '。', '！']);
    let delta = match phrase {
        "再来一次" | "再滚一次" | "继续滚" | "继续滑" | "more" => last_delta,
        "再滚一点" | "再滑一点" | "a little more" => {
            let half = last_delta / 2;
            if half == 0 { last_delta.signum() } else { half }
        }
        "再往下滚一点" | "再往下滑一点" => -2,
        "再往上滚一点" | "再往上滑一点" => 2,
        _ => return None,
    };
    Some(Update::instant_scroll(delta))
}

pub(super) fn is_browser_candidate(text: &str) -> bool {
    let fake_browser = WindowInfo {
        id: String::new(),
        title: "Browser".into(),
        app: Some("Firefox".into()),
        editable: None,
        bounds: None,
    };
    parse_browser(text, Some(&fake_browser)).is_some()
}

pub(super) fn parse_browser(text: &str, active_window: Option<&WindowInfo>) -> Option<Update> {
    if text.trim().chars().count() > 80 || !is_browser(active_window) {
        return None;
    }
    let phrase = text
        .to_ascii_lowercase()
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let (modifier, back, forward) = crate::desktop::BROWSER_SHORTCUTS;
    let keys: &[&str] = match phrase.trim_end_matches(['.', '!', '。', '！']) {
        "next tab" | "下一个标签页" | "下个标签页" => &["Ctrl", "Tab"],
        "previous tab" | "prev tab" | "上一个标签页" | "上个标签页" => &["Ctrl", "Shift", "Tab"],
        "new tab" | "新建标签页" | "新标签页" | "开个新标签" => &[modifier, "t"],
        "close tab" | "关闭标签页" | "关掉标签页" | "关闭当前标签页" => &[modifier, "w"],
        "reopen tab" | "恢复标签页" | "重新打开标签页" | "撤销关闭标签页" => {
            &[modifier, "Shift", "t"]
        }
        "address bar" | "地址栏" | "聚焦地址栏" | "跳到地址栏" => &[modifier, "l"],
        "select all" | "全选" => return Some(select_document()),
        "reload" | "refresh" | "刷新" | "刷新页面" | "重新加载" => &[modifier, "r"],
        "hard reload" | "hard refresh" | "强制刷新" => &[modifier, "Shift", "r"],
        "back" | "go back" | "后退" | "返回上一页" => &back,
        "forward" | "go forward" | "前进" => &forward,
        "find" | "查找" | "页内查找" => &[modifier, "f"],
        other => {
            if let Some(digit) = parse_tab_index(other) {
                return Some(Update::Ready(Action::Key {
                    chord: vec![modifier.to_owned(), digit.to_string()],
                }));
            }
            return None;
        }
    };
    let chord = keys.iter().map(|key| (*key).to_owned()).collect();
    Some(Update::Ready(Action::Key { chord }))
}

fn open_url(target: &str) -> Option<Update> {
    if target.starts_with('-') || target.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = Url::parse(target).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host()).then(|| Update::SemanticAction {
        intent: "open_url".into(),
        target: target.into(),
        expected_effect: "Open URL".into(),
    })
}

fn parse_tab_index(phrase: &str) -> Option<u8> {
    let raw = phrase
        .strip_prefix("tab ")
        .or_else(|| {
            phrase
                .strip_prefix("切换到第")
                .or_else(|| phrase.strip_prefix("切到第"))
                .or_else(|| phrase.strip_prefix("第"))
                .and_then(|s| s.strip_suffix("个标签页").or_else(|| s.strip_suffix("标签页")))
        })?
        .trim();
    match raw {
        "1" | "一" => Some(1),
        "2" | "二" | "两" => Some(2),
        "3" | "三" => Some(3),
        "4" | "四" => Some(4),
        "5" | "五" => Some(5),
        "6" | "六" => Some(6),
        "7" | "七" => Some(7),
        "8" | "八" => Some(8),
        "9" | "九" => Some(9),
        _ => None,
    }
}

fn parse_small_count(raw: &str, max: usize) -> Option<usize> {
    let n = match raw.trim() {
        "一" | "1" => 1,
        "二" | "两" | "2" => 2,
        "三" | "3" => 3,
        "四" | "4" => 4,
        "五" | "5" => 5,
        "六" | "6" => 6,
        "七" | "7" => 7,
        "八" | "8" => 8,
        "九" | "9" => 9,
        "十" | "10" => 10,
        other => other.parse::<usize>().ok()?,
    };
    (1..=max).contains(&n).then_some(n)
}

fn scroll_delta(phrase: &str) -> Option<i32> {
    // The desktop backends use positive for up (X11 button 4) and negative
    // for down (X11 button 5).
    match phrase {
        "scroll up" | "向上滚" | "向上滚动" | "往上滚" | "往上滑" | "向上滑" | "向上滑动" => {
            Some(3)
        }
        "scroll down" | "向下滚" | "向下滚动" | "往下滚" | "往下滑" | "向下滑" | "向下滑动" => {
            Some(-3)
        }
        "page up" | "上一页" | "向上翻页" | "往上翻页" | "多往上滚一点" | "往上多滚一点" => {
            Some(8)
        }
        "page down" | "下一页" | "向下翻页" | "往下翻页" | "多往下滚一点" | "往下多滚一点" => {
            Some(-8)
        }
        _ => {
            for (prefix, sign) in [
                ("向上滚", 1),
                ("往上滚", 1),
                ("向上滑", 1),
                ("往上滑", 1),
                ("向下滚", -1),
                ("往下滚", -1),
                ("向下滑", -1),
                ("往下滑", -1),
            ] {
                if let Some(rest) = phrase.strip_prefix(prefix)
                    && let Some(num) = rest
                        .strip_suffix('次')
                        .or_else(|| rest.strip_suffix('下'))
                        .or_else(|| rest.strip_suffix('格'))
                        .or_else(|| rest.strip_suffix('行'))
                    && let Some(count) = parse_small_count(num, 20)
                {
                    return Some(sign * ((count as i32) * 3).min(20));
                }
            }
            let (direction, count) = phrase.strip_prefix("scroll ")?.split_once(' ')?;
            let sign = match direction {
                "up" => 1,
                "down" => -1,
                _ => return None,
            };
            if !count.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let steps = count.bytes().fold(0, |steps, digit| {
                (steps * 10 + i32::from(digit - b'0')).min(20)
            });
            (steps > 0).then_some(sign * steps)
        }
    }
}

pub(super) fn is_browser(window: Option<&WindowInfo>) -> bool {
    const NAMES: &[&str] = &[
        "firefox", "chrome", "chromium", "brave", "safari", "vivaldi", "opera",
    ];
    const TITLE_EXACT: &[&str] = &[
        "firefox",
        "mozilla firefox",
        "google chrome",
        "chromium",
        "brave",
        "safari",
        "vivaldi",
        "opera",
        "microsoft edge",
    ];
    const TITLE_BROWSERS: &[&str] = &[
        "google chrome",
        "chrome",
        "chromium",
        "mozilla firefox",
        "firefox",
        "brave",
        "microsoft edge",
        "edge",
        "vivaldi",
        "opera",
        "safari",
    ];
    let Some(window) = window else { return false };
    let boundary = |c: char| !c.is_alphanumeric();
    let app = window
        .app
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    // Windows reports window classes here. Electron shares Chromium's classes.
    let generic = app.starts_with("chrome_widgetwin_")
        || matches!(
            app.as_str(),
            "chrome_renderwidgethosthwnd" | "mozillawindowclass"
        );
    if !app.is_empty() && !generic {
        // Hyphenated app IDs such as google-chrome and microsoft-edge split into tokens.
        return app
            .split(boundary)
            .any(|token| NAMES.contains(&token) || matches!(token, "msedge" | "edge" | "arc"));
    }
    let title = window.title.trim().to_ascii_lowercase();
    TITLE_EXACT.contains(&title.as_str())
        || TITLE_BROWSERS.iter().any(|browser| {
            title.ends_with(&format!(" - {browser}"))
                || title.ends_with(&format!(" — {browser}"))
                || title.ends_with(&format!(" | {browser}"))
                || title.ends_with(&format!(" ({browser})"))
        })
}

/// Only explicit, complete commands. Never split arbitrary speech on conjunctions.
fn keys(phrase: &str) -> Option<Update> {
    use super::{ActionBlock, ActionBlockStep};
    let modifier = crate::desktop::BROWSER_SHORTCUTS.0;
    let chord: Vec<String> = match phrase {
        "press enter" | "press the enter key" | "按回车" | "按下回车键" | "按回车键" | "回车"
        | "换行" => vec!["Enter".into()],
        "press tab" | "按下制表键" | "按制表键" | "按tab" => vec!["Tab".into()],
        "press escape" | "press esc" | "按esc" | "按退出键" | "退出全屏" => {
            vec!["Escape".into()]
        }
        "backspace" | "退格" | "删一个字" | "删掉一个字" => vec!["Backspace".into()],
        "press delete" | "按删除键" | "删除键" => vec!["Delete".into()],
        "press space" | "按空格" | "按空格键" | "空格键" => vec!["Space".into()],
        "copy" | "复制" => vec![modifier.into(), "c".into()],
        "paste" | "粘贴" => vec![modifier.into(), "v".into()],
        "cut" | "剪切" => vec![modifier.into(), "x".into()],
        "undo" | "撤销" | "撤回" => vec![modifier.into(), "z".into()],
        "redo" | "重做" | "恢复撤销" => vec![modifier.into(), "Shift".into(), "z".into()],
        "save" | "保存" | "保存文件" | "保存文档" => vec![modifier.into(), "s".into()],
        "scroll to top" | "回到顶部" | "滚到顶部" | "跳到顶部" => {
            vec![modifier.into(), "Home".into()]
        }
        "scroll to bottom" | "滚到底部" | "到底部" | "跳到底部" => {
            vec![modifier.into(), "End".into()]
        }
        "zoom in" | "放大" | "放大页面" => vec![modifier.into(), "=".into()],
        "zoom out" | "缩小" | "缩小页面" => vec![modifier.into(), "-".into()],
        "reset zoom" | "重置缩放" | "恢复缩放" => vec![modifier.into(), "0".into()],
        "toggle fullscreen" | "全屏" | "切换全屏" => vec!["F11".into()],
        "switch window" | "切换窗口" | "切回上一个窗口" | "上一个窗口" => {
            vec!["Alt".into(), "Tab".into()]
        }
        "show desktop" | "显示桌面" | "回到桌面" => {
            if cfg!(target_os = "macos") {
                vec!["F11".into()]
            } else {
                vec!["Super".into(), "d".into()]
            }
        }
        _ => {
            if let Some(num) = phrase
                .strip_prefix("退格")
                .and_then(|s| s.strip_suffix('次'))
                .or_else(|| {
                    phrase
                        .strip_prefix("删除")
                        .or_else(|| phrase.strip_prefix('删'))
                        .and_then(|s| s.strip_suffix("个字"))
                })
                && let Some(count) = parse_small_count(num, ActionBlock::MAX_STEPS)
            {
                let step = ActionBlockStep::PressKey {
                    chord: vec!["Backspace".into()],
                };
                return if count == 1 {
                    Some(Update::Ready(Action::Key {
                        chord: vec!["Backspace".into()],
                    }))
                } else {
                    Some(Update::Block(ActionBlock::new(vec![step; count]).ok()?))
                };
            }
            for (zh, en, key) in [
                ("左", "left", "Left"),
                ("右", "right", "Right"),
                ("上", "up", "Up"),
                ("下", "down", "Down"),
            ] {
                if phrase == format!("按两次{zh}方向键")
                    || phrase == format!("press the {en} arrow key twice")
                {
                    let step = ActionBlockStep::PressKey {
                        chord: vec![key.into()],
                    };
                    return Some(Update::Block(ActionBlock::new(vec![step; 2]).ok()?));
                }
                if let Some(num) = phrase
                    .strip_prefix('按')
                    .and_then(|s| s.strip_suffix(&format!("次{zh}方向键")))
                    .or_else(|| {
                        phrase
                            .strip_prefix(&format!("向{zh}移"))
                            .and_then(|s| s.strip_suffix('格'))
                    })
                    && let Some(count) = parse_small_count(num, ActionBlock::MAX_STEPS)
                {
                    let step = ActionBlockStep::PressKey {
                        chord: vec![key.into()],
                    };
                    return if count == 1 {
                        Some(Update::Ready(Action::Key {
                            chord: vec![key.into()],
                        }))
                    } else {
                        Some(Update::Block(ActionBlock::new(vec![step; count]).ok()?))
                    };
                }
                if phrase == format!("按{zh}方向键")
                    || phrase == format!("press the {en} arrow key")
                {
                    return Some(Update::Ready(Action::Key {
                        chord: vec![key.into()],
                    }));
                }
            }
            return None;
        }
    };
    Some(Update::Ready(Action::Key { chord }))
}

pub(super) struct ButtonPair<'a> {
    pub first: &'a str,
    pub second: &'a str,
    pub return_to: Option<&'a str>,
}

fn sequence_parts(text: &str) -> Option<(&str, &str)> {
    let command = text.trim().trim_end_matches(['。', '！', '!', '.']);
    let command = command.strip_prefix('请').unwrap_or(command);
    let command = command.strip_prefix('先').unwrap_or(command);
    let (first, last) = ["然后", "接着", "，再", ",再"]
        .into_iter()
        .find_map(|sep| command.split_once(sep))?;
    let first = first.trim_end_matches(['，', ',', ' ']);
    let last = last.trim();
    Some((first, last))
}

pub(super) fn focus_then_button(text: &str) -> Option<(String, &str)> {
    let (first, last) = sequence_parts(text)?;
    let AppOrWindowIntent::FocusWindow(title) = parse_app_or_window_intent(first, None)? else {
        return None;
    };
    let label = button_label(last).or_else(|| control_label(last))?;
    valid_sequence_label(label).then_some((title, label))
}

fn valid_sequence_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().count() <= 32
        && label.chars().all(|c| c.is_alphanumeric() || c == ' ')
        && ![
            "按钮", "然后", "接着", "并且", "再点", "再打", "不要", "别", " and ", " then ",
        ]
        .iter()
        .any(|part| label.contains(part))
}

pub(super) fn two_buttons(text: &str) -> Option<ButtonPair<'_>> {
    let (first, last) = sequence_parts(text)?;
    let destination = last
        .strip_prefix("返回到")
        .or_else(|| last.strip_prefix("回到"));
    let (a, b) = if destination.is_some() {
        // Only navigate back to an observed starting page. Never infer the
        // destination from a Back button alone.
        (
            first
                .strip_prefix("打开")
                .or_else(|| control_label(first))?,
            "返回",
        )
    } else {
        (
            button_label(first).or_else(|| control_label(first))?,
            button_label(last).or_else(|| control_label(last))?,
        )
    };
    for label in [Some(a), Some(b), destination].into_iter().flatten() {
        if !valid_sequence_label(label) {
            return None;
        }
    }
    if a.eq_ignore_ascii_case(b) || destination == Some(a) {
        return None;
    }
    Some(ButtonPair {
        first: a,
        second: b,
        return_to: destination,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SequenceAdvance {
    Continue,
    Stop,
    Normal,
}

// Once a second local step is pending, never fall back to normal turn
// handling or the model: either continue locally or fail closed.
pub(super) fn sequence_advance(
    pending: bool,
    instant_turn: bool,
    incomplete: bool,
    single_click: bool,
    running: bool,
    permitted: bool,
    executed: bool,
) -> SequenceAdvance {
    if !pending {
        return SequenceAdvance::Normal;
    }
    if instant_turn && !incomplete && !single_click && running && permitted && executed {
        SequenceAdvance::Continue
    } else {
        SequenceAdvance::Stop
    }
}

pub(super) fn button_label(text: &str) -> Option<&str> {
    let phrase = text.trim().trim_end_matches(['.', '!', '。', '！']);
    let label = phrase
        .strip_prefix("点击")
        .and_then(|s| s.strip_suffix("按钮"))
        .or_else(|| {
            phrase
                .strip_prefix("click the ")
                .and_then(|s| s.strip_suffix(" button"))
        })?
        .trim();
    (!label.is_empty()
        && label.chars().count() <= 32
        && label.chars().all(|c| c.is_alphanumeric() || c == ' ')
        && !["然后", "接着", "并且", " and ", " then "]
            .iter()
            .any(|p| label.contains(p)))
    .then_some(label)
}

/// Natural click phrasing without requiring the word "按钮" / "button".
/// Always fail-open to VLM when AT-SPI has 0 or >1 matches.
pub(super) fn control_label(text: &str) -> Option<&str> {
    let phrase = text.trim().trim_end_matches(['.', '!', '。', '！']).trim();
    if phrase.is_empty() || phrase.chars().count() > 28 {
        return None;
    }
    let lower = phrase.to_ascii_lowercase();
    if [
        "然后", "接着", "并且", " and ", " then ", "不要", "别", "吗", "?", "？", ",", "，", ";",
    ]
    .iter()
    .any(|bad| lower.contains(bad))
    {
        return None;
    }
    let label = if let Some(rest) = phrase
        .strip_prefix("帮我点击")
        .or_else(|| phrase.strip_prefix("请点击"))
        .or_else(|| phrase.strip_prefix("点一下"))
        .or_else(|| phrase.strip_prefix("点击"))
        .or_else(|| phrase.strip_prefix("点开"))
        .or_else(|| phrase.strip_prefix('点'))
    {
        rest.trim()
    } else if lower.starts_with("click ") {
        phrase.get("click ".len()..)?.trim()
    } else {
        return None;
    };
    if label.is_empty()
        || label.chars().count() > 20
        || label.ends_with("按钮")
        || label.to_ascii_lowercase().ends_with(" button")
        || matches!(
            label,
            "这里" | "那里" | "它" | "这个" | "那个" | "一下" | "here" | "there" | "it"
        )
        || label.contains(['的', '里', '中', '上', '下', '左', '右', '第', '/'])
        || !label
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '+'))
    {
        return None;
    }
    Some(label)
}

// This application-specific shortcut is never a general key.
pub(super) fn new_folder() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Ctrl".into(), "Shift".into(), "n".into()],
    })
}

pub(super) fn select_document() -> Update {
    Update::Ready(Action::Key {
        chord: vec![crate::desktop::BROWSER_SHORTCUTS.0.into(), "a".into()],
    })
}

pub(super) fn extend_row() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Shift".into(), "Right".into()],
    })
}

// All other instant keys are browser shortcuts and must re-check browser focus.
pub(super) fn general_key(update: &Update) -> bool {
    let modifier = crate::desktop::BROWSER_SHORTCUTS.0;
    matches!(
        update,
        Update::Ready(Action::Key { chord })
            if matches!(
                chord.as_slice(),
                [key] if matches!(
                    key.as_str(),
                    "Enter" | "Tab" | "Escape" | "Backspace" | "Delete" | "Space" | "F11"
                        | "Left" | "Right" | "Up" | "Down"
                )
            ) || matches!(
                chord.as_slice(),
                [m, key] if (m == modifier && matches!(key.as_str(), "c" | "v" | "x" | "z" | "s" | "Home" | "End" | "=" | "-" | "0"))
                    || (m == "Alt" && key == "Tab")
                    || (m == "Super" && key == "d")
            ) || matches!(
                chord.as_slice(),
                [m, shift, key] if m == modifier && shift == "Shift" && key == "z"
            )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_clear_and_scroll_phrases_follow_the_desktop_scroll_sign() {
        for text in [
            "clear",
            "  CLEAR\t SCREEN!  ",
            "clear annotations.",
            "clear overlay",
            "清除标注。",
            "清空标注！",
        ] {
            assert_eq!(parse(text), Some(Update::Ready(Action::Clear)), "{text}");
        }
        for (text, delta) in [
            ("scroll up", 3),
            ("向上滚", 3),
            ("scroll up 5", 5),
            ("scroll up 100000000000000000000", 20),
            ("page up", 8),
            ("scroll down", -3),
            ("向下滚", -3),
            ("scroll down 25", -20),
            ("page down", -8),
        ] {
            assert_eq!(
                parse(text),
                Some(Update::Ready(Action::Scroll {
                    target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                    delta,
                })),
                "{text}"
            );
        }
    }

    #[test]
    fn rejects_composite_and_unrecognized_commands() {
        for text in [
            "",
            "   ",
            "clear screen AND scroll up",
            "clear THEN next tab",
            "清除标注然后向上滚",
            "清除标注接着向上滚",
            "清除标注并且向上滚",
            "clear;scroll down",
            "clear,scroll down",
            "清除标注，向上滚",
            "scroll down 0",
            "scroll up -5",
            "scroll down 3 pages",
            "click here",
            "type hello",
            "again",
            "open terminal",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
        let long = format!("open https://example.com/{}", "界".repeat(60));
        assert_eq!(parse(&long), None);
    }

    #[test]
    fn tab_switching_requires_a_browser_name_or_token() {
        let window = |app: &str, title: &str| WindowInfo {
            editable: None,
            id: String::new(),
            title: title.into(),
            app: Some(app.into()),
            bounds: None,
        };
        let firefox = window("FireFox", "Inbox");
        let chrome = window("org.chromium.Chromium", "Draft");
        let safari = window("", "Inbox (Safari)");
        let editor = window("Editor", "Knowledge");
        let next = Some(Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "Tab".into()],
        }));
        let previous = Some(Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "Shift".into(), "Tab".into()],
        }));
        for app in [
            "Chrome_WidgetWin_1",
            "chrome_widgetwin_0",
            "Chrome_WidgetWin_2",
            "Chrome_RenderWidgetHostHWND",
        ] {
            assert_eq!(
                parse_browser(
                    "next tab",
                    Some(&window(app, "main.rs — Visual Studio Code"))
                ),
                None
            );
            for title in ["Inbox — Google Chrome", "Inbox — Microsoft Edge"] {
                assert_eq!(parse_browser("next tab", Some(&window(app, title))), next);
            }
        }
        assert_eq!(
            parse_browser(
                "next tab",
                Some(&window("MozillaWindowClass", "Docs — Mozilla Firefox"))
            ),
            next
        );
        assert_eq!(
            parse_browser("next tab", Some(&window("MozillaWindowClass", "Notes"))),
            None
        );
        assert_eq!(parse_browser("next tab", Some(&firefox)), next);
        assert_eq!(parse_browser("下一个标签页", Some(&chrome)), next);
        for text in ["previous tab", "prev tab", "上一个标签页"] {
            assert_eq!(parse_browser(text, Some(&safari)), previous);
        }
        assert_eq!(parse_browser("next tab", Some(&editor)), None);
        assert_eq!(parse_browser("next tab", None), None);
        assert_eq!(parse("next tab"), None);
        for w in [
            window("Editor", "Google Chrome"),
            window("", "Edge Case Handling — VS Code"),
            window("", "Arc"),
            window("", "Microsoft Edgeware"),
            window("", "firefox-notes.md"),
        ] {
            assert_eq!(parse_browser("next tab", Some(&w)), None);
        }
        assert_eq!(
            parse_browser("NEXT TAB!", Some(&window("", "Inbox — Microsoft Edge"))),
            next
        );
    }

    #[test]
    fn opens_only_a_single_http_url_and_preserves_its_spelling() {
        for target in ["https://example.com/Mixed?q=2", "http://localhost:8080"] {
            assert_eq!(
                parse(&format!("  OpEn  {target}  ")),
                Some(Update::SemanticAction {
                    intent: "open_url".into(),
                    target: target.into(),
                    expected_effect: "Open URL".into(),
                })
            );
        }
        for text in [
            "open ",
            "open example.com",
            "open https://",
            "open -https://example.com",
            "open ftp://example.com/",
            "open file:///tmp/example",
            "open https://example.com/ next please",
            "open https://exam\tple.com",
            "open https://example.com/\0abc",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn browser_shortcuts_are_exact_and_require_browser_focus() {
        let mut window = WindowInfo {
            editable: None,
            id: String::new(),
            title: "Inbox".into(),
            app: Some("Firefox".into()),
            bounds: None,
        };
        for text in [
            "select all and press delete",
            "find foo",
            "全选然后删除",
            "刷新并提交",
        ] {
            assert_eq!(parse_browser(text, Some(&window)), None, "{text}");
        }
        assert_eq!(
            parse_browser("  SELECT   ALL！ ", Some(&window)),
            parse_browser("全选", Some(&window))
        );
        window.app = Some("Editor".into());
        for text in ["select all", "刷新", "back", "forward", "查找"] {
            assert_eq!(parse_browser(text, Some(&window)), None);
            assert_eq!(parse_browser(text, None), None);
        }
    }
}

#[test]
fn prop_shortcuts_never_execute_a_prefix() {
    for direction in ["左", "右", "上", "下"] {
        let text = format!("按两次{direction}方向键");
        let Some(Update::Block(block)) = parse(&text) else {
            panic!()
        };
        assert_eq!(block.steps().len(), 2);
        for step in block.steps() {
            assert!(general_key(&Update::Ready(step.clone().into())));
        }
        for suffix in ["然后回车", "，不要按", "并且复制", "三次", " and click"] {
            assert!(parse(&format!("{text}{suffix}")).is_none());
            assert!(button_label(&format!("点击查询按钮{suffix}")).is_none());
        }
    }
    for shortcut in ["Tab", "r", "f", "a"] {
        assert!(!general_key(&Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), shortcut.into()]
        })));
    }
}

#[test]
fn prop_sequence_never_replays_partial_to_model() {
    for bits in 0..128u32 {
        let pending = bits & 1 != 0;
        let instant = bits & 2 != 0;
        let incomplete = bits & 4 != 0;
        let single = bits & 8 != 0;
        let running = bits & 16 != 0;
        let permitted = bits & 32 != 0;
        let executed = bits & 64 != 0;
        let good = instant && !incomplete && !single && running && permitted && executed;
        let got = sequence_advance(
            pending, instant, incomplete, single, running, permitted, executed,
        );
        if !pending {
            assert_eq!(got, SequenceAdvance::Normal);
        } else if good {
            assert_eq!(got, SequenceAdvance::Continue);
        } else {
            assert_eq!(
                got,
                SequenceAdvance::Stop,
                "partial sequence must never fall back: {bits:b}"
            );
        }
    }
}

#[test]
fn prop_sequence_requires_two_distinct_commands() {
    for separator in ["，然后", ",然后", "然后"] {
        for suffix in ["", "。", "！"] {
            let text = format!("先点击甲按钮{separator}点击乙按钮{suffix}");
            let pair = two_buttons(&text).unwrap();
            assert_eq!((pair.first, pair.second), ("甲", "乙"));
            for extra in ["然后点击丙按钮", "再点击甲按钮", "并且输入密码"] {
                assert!(two_buttons(&format!("{text}{extra}")).is_none());
            }
        }
    }
    assert!(two_buttons("先点击甲按钮然后点击甲按钮").is_none());
}

#[test]
fn prop_wave1_instant_shortcuts_and_web_search() {
    let modifier = crate::desktop::BROWSER_SHORTCUTS.0;
    for (text, expected) in [
        ("撤销", vec![modifier, "z"]),
        ("撤回。", vec![modifier, "z"]),
        ("重做", vec![modifier, "Shift", "z"]),
        ("复制", vec![modifier, "c"]),
        ("粘贴", vec![modifier, "v"]),
        ("剪切", vec![modifier, "x"]),
        ("保存文档", vec![modifier, "s"]),
        ("退格", vec!["Backspace"]),
        ("按空格", vec!["Space"]),
        ("按Esc", vec!["Escape"]),
        ("回车", vec!["Enter"]),
        ("回到顶部", vec![modifier, "Home"]),
        ("滚到底部", vec![modifier, "End"]),
        ("放大", vec![modifier, "="]),
        ("缩小", vec![modifier, "-"]),
        ("重置缩放", vec![modifier, "0"]),
        ("全屏", vec!["F11"]),
        ("切换窗口", vec!["Alt", "Tab"]),
    ] {
        let chord: Vec<String> = expected.into_iter().map(Into::into).collect();
        let update = Update::Ready(Action::Key { chord });
        assert_eq!(parse(text), Some(update.clone()), "{text}");
        assert!(general_key(&update), "{text} should be a general key");
    }

    let Some(Update::Block(bs)) = parse("退格三次") else {
        panic!("expected 3-step backspace block");
    };
    assert_eq!(bs.steps().len(), 3);
    assert_eq!(parse("退格五次"), None);
    assert_eq!(parse("向下滚三次"), Some(Update::instant_scroll(-9)));
    assert_eq!(parse("上一页"), Some(Update::instant_scroll(8)));
    assert_eq!(parse("下一页"), Some(Update::instant_scroll(-8)));

    assert_eq!(
        parse("百度搜索 Rust 异步教程"),
        Some(Update::SemanticAction {
            intent: "open_url".into(),
            target: "https://www.baidu.com/s?wd=Rust+%E5%BC%82%E6%AD%A5%E6%95%99%E7%A8%8B".into(),
            expected_effect: "Open web search".into(),
        })
    );
    assert_eq!(
        parse("打开白板"),
        Some(Update::SemanticAction {
            intent: "open_url".into(),
            target: "https://excalidraw.com".into(),
            expected_effect: "Open website".into(),
        })
    );
    assert_eq!(parse("不要百度搜索天气"), None);
    assert_eq!(parse("百度搜索吗？"), None);

    let chrome = WindowInfo {
        id: "1".into(),
        title: "Google Chrome".into(),
        app: Some("Google-chrome".into()),
        editable: None,
        bounds: None,
    };
    assert_eq!(
        parse_browser("新建标签页", Some(&chrome)),
        Some(Update::Ready(Action::Key {
            chord: vec![modifier.into(), "t".into()]
        }))
    );
    assert_eq!(
        parse_browser("第3个标签页", Some(&chrome)),
        Some(Update::Ready(Action::Key {
            chord: vec![modifier.into(), "3".into()]
        }))
    );
    assert!(is_browser_candidate("新建标签页"));
    assert!(is_browser_candidate("第3个标签页"));
}

#[test]
fn prop_app_intent_guards_browser_nouns_and_negations() {
    let chrome = WindowInfo {
        id: "1".into(),
        title: "Search - Google Chrome".into(),
        app: Some("Google-chrome".into()),
        editable: None,
        bounds: None,
    };
    let editor = WindowInfo {
        id: "2".into(),
        title: "notes.txt".into(),
        app: Some("org.gnome.TextEditor".into()),
        editable: None,
        bounds: None,
    };
    assert_eq!(
        parse_app_or_window_intent("打开 Codex", Some(&chrome)),
        Some(AppOrWindowIntent::OpenApp("Codex".into()))
    );
    assert_eq!(
        parse_app_or_window_intent("切换到微信。", Some(&chrome)),
        Some(AppOrWindowIntent::FocusWindow("微信".into()))
    );
    assert_eq!(
        parse_app_or_window_intent("Switch to RustGIS", Some(&chrome)),
        Some(AppOrWindowIntent::FocusWindow("RustGIS".into()))
    );
    // Browser-local nouns must NOT hijack OS app launch while browser is focused.
    for noun in ["打开设置", "打开历史记录", "打开下载", "打开书签"] {
        assert_eq!(parse_app_or_window_intent(noun, Some(&chrome)), None, "{noun}");
        assert!(parse_app_or_window_intent(noun, Some(&editor)).is_some(), "{noun}");
    }
    for rejected in [
        "不要打开微信",
        "别切换到Chrome",
        "打开我的一个文件夹",
        "打开微信然后发消息",
        "打开微信吗？",
        "打开 https://example.com",
    ] {
        assert_eq!(parse_app_or_window_intent(rejected, Some(&editor)), None, "{rejected}");
    }
    let codex_cands = app_candidates("Codex");
    assert!(codex_cands.iter().any(|c| c == "chatgpt"));
    assert!(codex_cands.iter().any(|c| c == "codex"));
}

#[test]
fn prop_scroll_followup_respects_sign_and_bounds() {
    assert_eq!(scroll_followup("再来一次", 0), None);
    assert_eq!(scroll_followup("再来一次", -6), Some(Update::instant_scroll(-6)));
    assert_eq!(scroll_followup("再滚一点", -6), Some(Update::instant_scroll(-3)));
    assert_eq!(scroll_followup("再滚一点", -1), Some(Update::instant_scroll(-1)));
    assert_eq!(scroll_followup("再往下滚一点", 3), Some(Update::instant_scroll(-2)));
    assert_eq!(scroll_followup("再往上滚一点", -3), Some(Update::instant_scroll(2)));
    assert_eq!(scroll_followup("打开微信", -3), None);
}

#[test]
fn prop_control_label_accepts_natural_clicks_and_rejects_ambiguous_phrases() {
    assert_eq!(control_label("点击发送"), Some("发送"));
    assert_eq!(control_label("点发送。"), Some("发送"));
    assert_eq!(control_label("点开设置"), Some("设置"));
    assert_eq!(control_label("帮我点击确认"), Some("确认"));
    assert_eq!(control_label("Click Submit"), Some("Submit"));
    for reject in [
        "点击发送按钮",
        "click the submit button",
        "点击这里",
        "点左上角",
        "点第一行第一个",
        "点击发送然后关闭",
        "不要点发送",
        "点击发送吗？",
        "点击",
    ] {
        assert_eq!(control_label(reject), None, "{reject}");
    }
}

#[test]
fn prop_natural_pairs_reject_partial_or_extra_actions() {
    for prefix in ["", "先", "请先"] {
        for join in ["然后", "，再", "接着"] {
            let command = format!("{prefix}点明细{join}点返回");
            let pair = two_buttons(&command).unwrap();
            assert_eq!(
                (pair.first, pair.second, pair.return_to),
                ("明细", "返回", None)
            );
            for suffix in ["，再点退出", "然后点退出", "并且点击删除", "吗"] {
                assert!(two_buttons(&format!("{command}{suffix}")).is_none());
            }
            let trip = format!("{prefix}打开预览{join}回到列表");
            let pair = two_buttons(&trip).unwrap();
            assert_eq!(
                (pair.first, pair.second, pair.return_to),
                ("预览", "返回", Some("列表"))
            );
        }
    }
    for command in [
        "不要打开预览，再回到列表",
        "点明细，再点明细",
        "打开列表，再回到列表",
        "先点明细，再点",
        "点这里，然后点预览",
        "打开预览，再回到列表吗？",
    ] {
        assert!(two_buttons(command).is_none(), "{command}");
    }
}

pub(super) fn is_whiteboard_window(title: &str, app: Option<&str>) -> bool {
    let haystack = format!("{} {}", title, app.unwrap_or("")).to_ascii_lowercase();
    ["excalidraw", "白板", "figma", "draw.io", "diagrams.net", "tldraw", "miro"]
        .iter()
        .any(|k| haystack.contains(k))
}

pub(super) fn is_whiteboard_key(update: &Update) -> bool {
    matches!(
        update,
        Update::Ready(Action::Key { chord })
            if matches!(
                chord.as_slice(),
                [k] if matches!(k.as_str(), "r" | "o" | "a" | "l" | "p" | "t" | "e" | "v")
            )
    )
}

pub(super) fn parse_whiteboard(text: &str) -> Option<Update> {
    let cleaned = text.trim().trim_end_matches(['.', '!', '。', '！']).trim();
    let key = match cleaned {
        "画矩形" | "矩形工具" | "画框" | "方框工具" => "r",
        "画圆" | "画椭圆" | "椭圆工具" | "圆形工具" => "o",
        "画箭头" | "箭头工具" => "a",
        "画直线" | "直线工具" => "l",
        "画笔" | "自由画笔" | "铅笔工具" => "p",
        "文本工具" | "加文字" | "文字工具" => "t",
        "橡皮擦" | "橡皮" => "e",
        "选择工具" | "回到选择" => "v",
        _ => return None,
    };
    Some(Update::Ready(Action::Key {
        chord: vec![key.into()],
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompoundLead {
    OpenApp(String),
    FocusWindow(String),
    OpenUrl(String),
}

/// Split natural compound commands whose leading clause is a deterministic
/// local step (app launch, window switch, or web search/site open) and whose
/// tail can be handed off to the VLM after the lead finishes.
pub(super) fn split_compound_prefix(text: &str) -> Option<(CompoundLead, String)> {
    let trimmed = text.trim();
    if trimmed.chars().count() < 6 || trimmed.chars().count() > 160 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if ["不要", "别", "取消", "吗", "?", "？"]
        .iter()
        .any(|b| lower.contains(b))
    {
        return None;
    }
    if ["帮我输入", "请输入", "输入", "打字", "听写"]
        .iter()
        .any(|d| trimmed.starts_with(d))
    {
        return None;
    }
    let (head, tail) = [
        "，然后", ",然后", "然后", "，接着", ",接着", "接着", "，再", ",再", "，", ",",
    ]
    .iter()
    .find_map(|sep| trimmed.split_once(sep))?;
    let head = head.trim();
    let tail = tail.trim();
    if head.is_empty() || tail.chars().count() < 2 {
        return None;
    }
    if let Some(Update::SemanticAction { intent, target, .. }) = parse_web_intent(head)
        && intent == "open_url"
    {
        return Some((CompoundLead::OpenUrl(target), tail.to_owned()));
    }
    match parse_app_or_window_intent(head, None) {
        Some(AppOrWindowIntent::OpenApp(name)) => {
            Some((CompoundLead::OpenApp(name), tail.to_owned()))
        }
        Some(AppOrWindowIntent::FocusWindow(name)) => {
            Some((CompoundLead::FocusWindow(name), tail.to_owned()))
        }
        None => None,
    }
}

/// Recognize voice requests explicitly delegating a task to Codex.
pub(super) fn parse_codex_handoff(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if ["不要", "别", "取消"].iter().any(|b| lower.contains(b)) {
        return None;
    }
    for prefix in [
        "让codex帮我",
        "让 codex 帮我",
        "叫codex帮我",
        "叫 codex 帮我",
        "用codex帮我",
        "用 codex 帮我",
        "让codex",
        "让 codex",
        "叫codex",
        "叫 codex",
        "用codex",
        "用 codex",
    ] {
        if lower.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim();
            if rest.chars().count() >= 2 {
                return Some(rest.to_owned());
            }
        }
    }
    None
}

#[test]
fn prop_whiteboard_shortcuts_require_whiteboard_focus() {
    assert!(is_whiteboard_window("Excalidraw - Google Chrome", Some("chrome")));
    assert!(is_whiteboard_window("在线白板", None));
    assert!(!is_whiteboard_window("项目笔记 - 文本编辑器", Some("org.gnome.TextEditor")));
    assert_eq!(
        parse_whiteboard("画矩形"),
        Some(Update::Ready(Action::Key {
            chord: vec!["r".into()]
        }))
    );
    assert_eq!(
        parse_whiteboard("画圆"),
        Some(Update::Ready(Action::Key {
            chord: vec!["o".into()]
        }))
    );
    assert_eq!(parse_whiteboard("打开白板"), None);
}

#[test]
fn prop_compound_prefix_splits_safe_leading_step_and_rejects_negations() {
    assert_eq!(
        split_compound_prefix("打开微信，给张三发消息说我五分钟后到"),
        Some((
            CompoundLead::OpenApp("微信".into()),
            "给张三发消息说我五分钟后到".into()
        ))
    );
    assert_eq!(
        split_compound_prefix("打开白板，画一个流程图"),
        Some((
            CompoundLead::OpenUrl("https://excalidraw.com".into()),
            "画一个流程图".into()
        ))
    );
    assert_eq!(
        split_compound_prefix("切换到微信，然后点击发送"),
        Some((CompoundLead::FocusWindow("微信".into()), "点击发送".into()))
    );
    assert!(split_compound_prefix("百度搜索 Rust 异步教程，然后点第一个")
        .is_some_and(|(lead, tail)| matches!(lead, CompoundLead::OpenUrl(u) if u.contains("baidu.com")) && tail == "点第一个"));
    for bad in [
        "不要打开微信，然后点发送",
        "输入你好，世界",
        "打开微信吗，然后呢？",
        "打开微信，啊",
    ] {
        assert_eq!(split_compound_prefix(bad), None, "{bad}");
    }
    assert_eq!(parse_codex_handoff("让 Codex 帮我修一下编译报错"), Some("修一下编译报错".into()));
    assert_eq!(parse_codex_handoff("不要让 Codex 改代码"), None);
}

#[test]
fn prop_focus_pair_needs_an_explicit_target_and_one_click() {
    for sep in ["然后", "，再", "接着"] {
        for prefix in ["先切换到", "请切到", "切换到"] {
            let text = format!("{prefix}清单{sep}点击预览按钮");
            assert_eq!(focus_then_button(&text), Some(("清单".into(), "预览")));
            for suffix in ["然后点保存", "，再点删除", "吗", "并且点击提交"] {
                assert!(focus_then_button(&format!("{text}{suffix}")).is_none());
            }
        }
    }
    for s in [
        "不要切换到清单，然后点预览",
        "打开清单，然后点预览",
        "切到清单，然后不要点击预览",
        "切到清单，然后点这里",
    ] {
        assert!(focus_then_button(s).is_none());
    }
}
