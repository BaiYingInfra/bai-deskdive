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

    let phrase = lower.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
    let phrase = phrase.trim_end_matches(['.', '!', '。', '！']);
    let action = match phrase {
        "clear" | "clear screen" | "clear annotations" | "clear overlay" | "清除标注"
        | "清空标注" => Action::Clear,
        _ => return keys(phrase).or_else(|| scroll_delta(phrase).map(Update::instant_scroll)),
    };
    Some(Update::Ready(action))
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
        "next tab" | "下一个标签页" => &["Ctrl", "Tab"],
        "previous tab" | "prev tab" | "上一个标签页" => &["Ctrl", "Shift", "Tab"],
        "select all" | "全选" => &[modifier, "a"],
        "reload" | "refresh" | "刷新" | "刷新页面" | "重新加载" => &[modifier, "r"],
        "back" | "go back" | "后退" | "返回上一页" => &back,
        "forward" | "go forward" | "前进" => &forward,
        "find" | "查找" | "页内查找" => &[modifier, "f"],
        _ => return None,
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

fn scroll_delta(phrase: &str) -> Option<i32> {
    // The desktop backends use positive for up (X11 button 4) and negative
    // for down (X11 button 5).
    match phrase {
        "scroll up" | "向上滚" | "向上滚动" => Some(3),
        "scroll down" | "向下滚" | "向下滚动" => Some(-3),
        "page up" => Some(8),
        "page down" => Some(-8),
        _ => {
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
    let key = match phrase {
        "press enter" | "press the enter key" | "按回车" | "按下回车键" | "按回车键" => {
            "Enter"
        }
        "press tab" | "按下制表键" => "Tab",
        "copy" | "复制" => "c",
        "paste" | "粘贴" => "v",
        _ => {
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
    let chord = if matches!(key, "c" | "v") {
        vec![crate::desktop::BROWSER_SHORTCUTS.0.into(), key.into()]
    } else {
        vec![key.into()]
    };
    Some(Update::Ready(Action::Key { chord }))
}

pub(super) fn two_buttons(text: &str) -> Option<(&str, &str)> {
    let (first, last) = text.trim().strip_prefix('先')?.split_once("然后")?;
    let a = button_label(first.trim_end_matches(['，', ',']))?;
    let b = button_label(last)?;
    (a != b && !a.contains("按钮") && !b.contains("按钮")).then_some((a, last))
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

// All other instant keys are browser shortcuts and must re-check browser focus.
pub(super) fn general_key(update: &Update) -> bool {
    matches!(update,Update::Ready(Action::Key{chord}) if matches!(chord.as_slice(),[key] if matches!(key.as_str(),"Enter"|"Tab"|"Left"|"Right"|"Up"|"Down")) || matches!(chord.as_slice(),[modifier,key] if modifier==crate::desktop::BROWSER_SHORTCUTS.0 && matches!(key.as_str(),"c"|"v")))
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
            let (a, b) = two_buttons(&text).unwrap();
            assert_eq!((a, button_label(b)), ("甲", Some("乙")));
            for extra in ["然后点击丙按钮", "再点击甲按钮", "并且输入密码"] {
                assert!(two_buttons(&format!("{text}{extra}")).is_none());
            }
        }
    }
    assert!(two_buttons("先点击甲按钮然后点击甲按钮").is_none());
}
