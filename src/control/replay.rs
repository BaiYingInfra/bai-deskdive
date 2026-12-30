//! Zero-VLM coordinate-free semantic experience replay (LRU 60).
//! Only caches non-risky, layout-independent steps (never coordinates, typed
//! text, or passwords). Any step failure invalidates the recipe immediately.
use std::collections::VecDeque;

const MAX_REPLAY_ENTRIES: usize = 60;
const MAX_STEPS_PER_RECIPE: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReplayStep {
    FocusWindow(String),
    LaunchApp(String),
    OpenUrl(String),
    Key(Vec<String>),
}

#[derive(Default)]
pub(crate) struct SemanticReplayStore {
    entries: VecDeque<((String, String), Vec<ReplayStep>)>,
}

fn normalize_key(text: &str) -> String {
    text.trim()
        .trim_end_matches(['.', '!', '。', '！'])
        .to_ascii_lowercase()
}

pub(crate) fn is_risky_task(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "发送", "支付", "付款", "转账", "删除", "删掉", "清空", "购买", "下单", "密码", "提交订单",
        "send", "pay", "transfer", "delete", "remove", "buy", "purchase", "password", "rm ",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

impl SemanticReplayStore {
    pub(crate) fn record(&mut self, task: &str, app_key: &str, steps: Vec<ReplayStep>) -> bool {
        if steps.is_empty() || steps.len() > MAX_STEPS_PER_RECIPE || is_risky_task(task) {
            return false;
        }
        let key = (normalize_key(task), normalize_key(app_key));
        if key.0.is_empty() {
            return false;
        }
        self.entries.retain(|(k, _)| k != &key);
        if self.entries.len() >= MAX_REPLAY_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back((key, steps));
        true
    }

    pub(crate) fn lookup(&mut self, task: &str, app_key: &str) -> Option<Vec<ReplayStep>> {
        if is_risky_task(task) {
            return None;
        }
        let key = (normalize_key(task), normalize_key(app_key));
        let pos = self.entries.iter().position(|(k, _)| k == &key)?;
        let (k, steps) = self.entries.remove(pos)?;
        self.entries.push_back((k, steps.clone()));
        Some(steps)
    }

    pub(crate) fn invalidate(&mut self, task: &str, app_key: &str) {
        let key = (normalize_key(task), normalize_key(app_key));
        self.entries.retain(|(k, _)| k != &key);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

impl ReplayStep {
    pub(crate) fn from_update(update: &crate::control::Update) -> Option<Self> {
        use crate::control::{Action, Update};
        match update {
            Update::SemanticAction { intent, target, .. } => match intent.as_str() {
                "focus_window" => Some(Self::FocusWindow(target.clone())),
                "launch_app" => Some(Self::LaunchApp(target.clone())),
                "open_url" => Some(Self::OpenUrl(target.clone())),
                _ => None,
            },
            Update::Ready(Action::Key { chord }) if !chord.is_empty() => {
                Some(Self::Key(chord.clone()))
            }
            _ => None,
        }
    }

    pub(crate) fn to_update(&self) -> Option<crate::control::Update> {
        use crate::control::{Action, Update};
        match self {
            Self::FocusWindow(target) => Some(Update::SemanticAction {
                intent: "focus_window".into(),
                target: target.clone(),
                expected_effect: "Focus window".into(),
            }),
            Self::LaunchApp(target) => Some(Update::SemanticAction {
                intent: "launch_app".into(),
                target: target.clone(),
                expected_effect: "Launch application".into(),
            }),
            Self::OpenUrl(target) => Some(Update::SemanticAction {
                intent: "open_url".into(),
                target: target.clone(),
                expected_effect: "Open URL".into(),
            }),
            Self::Key(chord) if !chord.is_empty() => Some(Update::Ready(Action::Key {
                chord: chord.clone(),
            })),
            Self::Key(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_semantic_replay_excludes_coordinates_and_secrets() {
        let mut store = SemanticReplayStore::default();
        assert!(!store.record("发送消息给张三", "wechat", vec![ReplayStep::Key(vec!["Enter".into()])]));
        assert!(!store.record("删除文件", "thunar", vec![ReplayStep::Key(vec!["Delete".into()])]));
        assert!(!store.record("支付订单", "chrome", vec![ReplayStep::Key(vec!["Enter".into()])]));
        assert!(store.record(
            "打开项目白板",
            "chrome",
            vec![ReplayStep::OpenUrl("https://excalidraw.com".into())]
        ));
        assert_eq!(
            store.lookup("打开项目白板。", "CHROME"),
            Some(vec![ReplayStep::OpenUrl("https://excalidraw.com".into())])
        );
        store.invalidate("打开项目白板", "chrome");
        assert_eq!(store.lookup("打开项目白板", "chrome"), None);

        let open = ReplayStep::OpenUrl("https://excalidraw.com".into());
        assert_eq!(ReplayStep::from_update(&open.to_update().unwrap()), Some(open));
        let click = crate::control::Update::Ready(crate::control::Action::Click {
            target: crate::control::Target::Point(crate::control::NormPoint { x: 0.5, y: 0.5 }),
            button: crate::desktop::MouseButton::Left,
            count: 1,
        });
        assert_eq!(ReplayStep::from_update(&click), None);
        let text = crate::control::Update::Ready(crate::control::Action::Text("secret".into()));
        assert_eq!(ReplayStep::from_update(&text), None);

        for i in 0..70 {
            assert!(store.record(
                &format!("task-{i}"),
                "app",
                vec![ReplayStep::Key(vec!["Ctrl+R".into()])]
            ));
        }
        assert!(store.len() <= MAX_REPLAY_ENTRIES);
    }
}
