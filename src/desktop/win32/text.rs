//! Text decisions shared by the Win32 admission probe and the per-unit driver.
//! Neither the editor pin nor a normalized copy of the payload goes on the wire.
use crate::{control::RefusalCode, desktop::WindowIdentity};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextUnit {
    Scalar(char),
    LineBreak,
}

pub(crate) fn units(text: &str) -> impl Iterator<Item = TextUnit> + '_ {
    let mut chars = text.chars().peekable();
    std::iter::from_fn(move || {
        Some(match chars.next()? {
            '\r' => {
                chars.next_if_eq(&'\n');
                TextUnit::LineBreak
            }
            '\n' => TextUnit::LineBreak,
            ch => TextUnit::Scalar(ch),
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextTarget {
    Protected,
    ReadOnly,
    NativeMultiline,
    SingleLine,
    WebMultiline,
    Terminal,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Element {
    pub runtime_id: Vec<i32>,
    pub read_only: bool,
    pub editable: bool,
    pub multiline: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Host {
    Native,
    Browser,
    Terminal,
}

impl Host {
    pub fn identify(class: &str, app: Option<&str>) -> Self {
        let class = class.to_ascii_lowercase();
        let app = app.unwrap_or_default().to_ascii_lowercase();
        if matches!(
            class.as_str(),
            "consolewindowclass" | "cascadia_hosting_window_class"
        ) || matches!(
            app.as_str(),
            "windowsterminal.exe" | "openconsole.exe" | "conhost.exe"
        ) {
            Self::Terminal
        } else if class.starts_with("chrome_widgetwin_")
            || matches!(
                class.as_str(),
                "chrome_renderwidgethosthwnd" | "mozillawindowclass"
            )
        {
            Self::Browser
        } else {
            Self::Native
        }
    }
}

pub(crate) fn edit_target(style: i32) -> TextTarget {
    const ES_PASSWORD: i32 = 0x20;
    const ES_MULTILINE: i32 = 0x04;
    if style & ES_PASSWORD != 0 {
        TextTarget::Protected
    } else if super::edit_style_editable(style, 0) != Some(true) {
        TextTarget::ReadOnly
    } else if style & ES_MULTILINE != 0 {
        TextTarget::NativeMultiline
    } else {
        TextTarget::SingleLine
    }
}

pub(crate) struct Editor {
    pub window: WindowIdentity,
    pub child: Option<usize>,
    pub runtime_id: Option<Vec<i32>>,
    pub target: TextTarget,
}

impl Editor {
    pub fn admit(
        window: WindowIdentity,
        child: Option<usize>,
        native: TextTarget,
        host: Host,
        element: Option<Element>,
        multiline: bool,
    ) -> Result<Self, RefusalCode> {
        use RefusalCode::{InputUnavailable, PreflightUnavailable, ProtectedEntry};
        use TextTarget::*;
        if native == Protected {
            return Err(ProtectedEntry);
        }
        if native == ReadOnly || element.as_ref().is_some_and(|e| e.read_only) {
            return Err(InputUnavailable);
        }
        if window.process_id.is_none() || window.lifetime.is_none() || window.id.is_empty() {
            return Err(PreflightUnavailable);
        }
        let target = match (native, host, &element) {
            (NativeMultiline | SingleLine, _, _) => native,
            (_, Host::Terminal, _) => Terminal,
            (_, Host::Browser, Some(e)) if e.editable && e.multiline == Some(true) => WebMultiline,
            (_, _, Some(e)) if e.multiline == Some(false) => SingleLine,
            _ => Unknown,
        };
        if multiline && !matches!(target, NativeMultiline | WebMultiline | Terminal) {
            return Err(InputUnavailable);
        }
        // A line break can submit a form or command. Require a distinct
        // editor for it, even when ordinary text can use native focus.
        let runtime_id = element.map(|e| e.runtime_id).filter(|id| !id.is_empty());
        if multiline && runtime_id.is_none() && (child.is_none() || target == WebMultiline) {
            return Err(PreflightUnavailable);
        }
        Ok(Self {
            window,
            child,
            runtime_id,
            target,
        })
    }

    pub fn check(
        &mut self,
        window: &WindowIdentity,
        child: Option<usize>,
        element: Option<&Element>,
    ) -> Result<(), RefusalCode> {
        if self.window != *window || self.child != child {
            return Err(RefusalCode::StaleTarget);
        }
        if let Some(id) = &self.runtime_id {
            let live = element.ok_or(RefusalCode::PreflightUnavailable)?;
            if live.runtime_id != *id {
                return Err(RefusalCode::StaleTarget);
            }
        } else if let Some(live) = element.filter(|e| !e.runtime_id.is_empty()) {
            // UIA may first become available after admission. Bind the
            // remaining characters to that editor just as strictly.
            self.runtime_id = Some(live.runtime_id.clone());
        }
        if element.is_some_and(|e| e.read_only) {
            return Err(RefusalCode::InputUnavailable);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TextTarget::*;

    fn window() -> WindowIdentity {
        WindowIdentity {
            id: "0x44".into(),
            app: Some("editor.exe".into()),
            process_id: Some(9),
            lifetime: Some("81".into()),
        }
    }

    fn element(id: i32) -> Element {
        Element {
            runtime_id: vec![42, id],
            read_only: false,
            editable: true,
            multiline: Some(true),
        }
    }

    #[test]
    fn logical_units_preserve_consecutive_trailing_breaks_and_one_astral_scalar() {
        use TextUnit::{LineBreak, Scalar};
        assert_eq!(
            units("A\r\nB\nC\rD😀\r\r\n\n").collect::<Vec<_>>(),
            [
                Scalar('A'),
                LineBreak,
                Scalar('B'),
                LineBreak,
                Scalar('C'),
                LineBreak,
                Scalar('D'),
                Scalar('😀'),
                LineBreak,
                LineBreak,
                LineBreak
            ]
        );
    }

    #[test]
    fn multiline_is_admitted_only_for_verified_targets() {
        use Host::{Browser, Native};
        use RefusalCode::{InputUnavailable, ProtectedEntry};
        let admit = |native, host, element, multiline| {
            Editor::admit(window(), Some(55), native, host, element, multiline)
                .map(|editor| editor.target)
        };
        for (style, expected) in [
            (0x24, Err(ProtectedEntry)),
            (0x804, Err(InputUnavailable)),
            (0, Err(InputUnavailable)),
            (4, Ok(NativeMultiline)),
        ] {
            assert_eq!(admit(edit_target(style), Native, None, true), expected);
        }
        assert_eq!(admit(Unknown, Native, None, false), Ok(Unknown));
        assert_eq!(admit(Unknown, Native, None, true), Err(InputUnavailable));
        assert_eq!(
            admit(SingleLine, Browser, Some(element(3)), true),
            Err(InputUnavailable)
        );
        for class in [
            "Chrome_WidgetWin_1",
            "Chrome_WidgetWin_0",
            "MozillaWindowClass",
        ] {
            assert_eq!(
                admit(Unknown, Host::identify(class, None), Some(element(3)), true),
                Ok(WebMultiline)
            );
        }
        for element in [
            Element {
                editable: false,
                ..element(3)
            },
            Element {
                read_only: true,
                ..element(3)
            },
            Element {
                multiline: None,
                ..element(3)
            },
            Element {
                multiline: Some(false),
                ..element(3)
            },
        ] {
            assert_eq!(
                admit(Unknown, Browser, Some(element), true),
                Err(InputUnavailable)
            );
        }
        for (class, app) in [
            ("ConsoleWindowClass", None),
            ("CASCADIA_HOSTING_WINDOW_CLASS", None),
            ("host", Some("WindowsTerminal.exe")),
            ("host", Some("OpenConsole.exe")),
            ("host", Some("conhost.exe")),
        ] {
            assert_eq!(
                admit(Unknown, Host::identify(class, app), None, true),
                Ok(Terminal)
            );
        }
        assert_eq!(
            admit(
                Unknown,
                Host::identify("host", Some("NotWindowsTerminal.exe")),
                None,
                true
            ),
            Err(InputUnavailable)
        );
    }

    #[test]
    fn unchanged_child_still_requires_the_admitted_runtime_id() {
        let mut editor = Editor::admit(
            window(),
            Some(2),
            NativeMultiline,
            Host::Native,
            Some(element(7)),
            true,
        )
        .unwrap();
        assert_eq!(editor.check(&window(), Some(2), Some(&element(7))), Ok(()));
        assert_eq!(
            editor.check(&window(), Some(2), Some(&element(8))),
            Err(RefusalCode::StaleTarget)
        );
        assert_eq!(
            editor.check(&window(), Some(2), None),
            Err(RefusalCode::PreflightUnavailable)
        );
    }

    #[test]
    fn native_and_shared_renderer_pins_reject_missing_or_changed_editors() {
        use RefusalCode::{PreflightUnavailable, StaleTarget};
        let mut native =
            Editor::admit(window(), Some(2), NativeMultiline, Host::Native, None, true).unwrap();
        assert_eq!(native.check(&window(), Some(2), None), Ok(()));
        assert_eq!(native.check(&window(), Some(3), None), Err(StaleTarget));
        assert_eq!(native.check(&window(), None, None), Err(StaleTarget));
        assert_eq!(
            Editor::admit(window(), None, NativeMultiline, Host::Native, None, true).err(),
            Some(PreflightUnavailable)
        );
        assert_eq!(
            Editor::admit(
                window(),
                Some(2),
                Unknown,
                Host::Browser,
                Some(Element {
                    runtime_id: vec![],
                    ..element(1)
                }),
                true
            )
            .err(),
            Some(PreflightUnavailable)
        );
        let mut web = Editor::admit(
            window(),
            Some(2),
            Unknown,
            Host::Browser,
            Some(element(1)),
            true,
        )
        .unwrap();
        assert_eq!(web.check(&window(), Some(2), Some(&element(1))), Ok(()));
        assert_eq!(
            web.check(&window(), Some(2), None),
            Err(PreflightUnavailable)
        );
        assert_eq!(
            web.check(&window(), Some(2), Some(&element(2))),
            Err(StaleTarget)
        );
        let mut reused = window();
        reused.lifetime = Some("82".into());
        assert_eq!(
            web.check(&reused, Some(2), Some(&element(1))),
            Err(StaleTarget)
        );
    }

    #[test]
    fn ordinary_text_keeps_native_focus_and_binds_any_later_uia_identity() {
        use RefusalCode::{InputUnavailable, PreflightUnavailable, ProtectedEntry, StaleTarget};
        for (host, child) in [(Host::Native, None), (Host::Browser, Some(2))] {
            let admit = |window, target| Editor::admit(window, child, target, host, None, false);
            assert_eq!(admit(window(), Protected).err(), Some(ProtectedEntry));
            assert_eq!(admit(window(), ReadOnly).err(), Some(InputUnavailable));
            let mut missing = window();
            missing.lifetime = None;
            assert_eq!(admit(missing, Unknown).err(), Some(PreflightUnavailable));
            let mut editor = admit(window(), Unknown).unwrap();
            assert_eq!(editor.check(&window(), child, None), Ok(()));
            assert_eq!(editor.check(&window(), Some(8), None), Err(StaleTarget));
            let mut live = element(3);
            live.runtime_id.clear();
            live.read_only = true;
            assert_eq!(
                editor.check(&window(), child, Some(&live)),
                Err(InputUnavailable)
            );
            assert_eq!(editor.check(&window(), child, Some(&element(3))), Ok(()));
            assert_eq!(
                editor.check(&window(), child, Some(&element(4))),
                Err(StaleTarget)
            );
            assert_eq!(
                editor.check(&window(), child, None),
                Err(PreflightUnavailable)
            );
        }
    }
}
