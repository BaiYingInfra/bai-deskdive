//! Local, bounded transformations of explicitly copied text. Never parse it as actions.
use super::{Kind, quoted};
pub(super) fn integer(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 15
        && n.bytes().all(|b| b.is_ascii_digit())
        && (n.len() == 1 || !n.starts_with('0'))
}

pub(super) fn label(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 48
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
}

pub(super) fn ordered_list(text: &str) -> Option<String> {
    let mut entries = std::collections::BTreeSet::new();
    for item in text.split([',', '，', '\n']) {
        let item = item.trim();
        if !label(item) {
            return None;
        }
        entries.insert(item);
        if entries.len() > 64 {
            return None;
        }
    }
    let result = entries.into_iter().collect::<Vec<_>>().join(", ");
    (result.chars().count() <= 256).then_some(result)
}

pub(super) fn extract_fields(text: &str, labels: &[String]) -> Option<Vec<String>> {
    let mut values = vec![None; labels.len()];
    for line in text.lines() {
        let Some((name, value)) = line.split_once([':', '：', '\t']) else {
            continue;
        };
        let Some(i) = labels.iter().position(|l| l == name.trim()) else {
            continue;
        };
        let value = value.trim();
        if values[i].is_some() || !integer(value) {
            return None;
        }
        values[i] = Some(value.to_owned());
    }
    values.into_iter().collect()
}

impl Kind {
    pub(super) fn data_command(text: &str) -> Option<(Self, &str)> {
        let text = text.strip_suffix("并保存")?;
        if let Some(title) = text
            .strip_prefix("复制选中列表，去重升序后用逗号和空格分隔，写入")
            .or_else(|| text.strip_prefix("复制选中列表，去重排序后写入"))
        {
            let title = quoted(title)?;
            return (title.ends_with(" - Mousepad") && !title.starts_with('*'))
                .then_some((Self::Sort, title));
        }
        let (fields, title) = text
            .strip_prefix("复制当前网页，提取")?
            .split_once("的数值，填入")?;
        let title = quoted(title.strip_suffix("当前单元格和右侧单元格")?)?;
        let (first, second) = fields
            .split_once("”和“")
            .map(|(a, b)| (a.strip_prefix('“'), b.strip_suffix('”')))
            .or_else(|| {
                fields
                    .split_once("\"和\"")
                    .map(|(a, b)| (a.strip_prefix('"'), b.strip_suffix('"')))
            })?;
        let (first, second) = (first?, second?);
        if !title.ends_with(".gnumeric - Gnumeric")
            || title.starts_with('*')
            || !label(first)
            || !label(second)
            || first == second
        {
            return None;
        }
        Some((Self::Fill([first.into(), second.into()]), title))
    }

    pub(super) fn focus_step(&self) -> Option<u8> {
        match self {
            Self::Replace { .. } | Self::Sort | Self::Transfer => Some(1),
            Self::Fill(_) | Self::Row(_) => Some(2),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Plan;
    use super::*;
    #[test]
    fn prop_office_list_is_sorted_unique_and_idempotent() {
        let words = ["北区", "A-2", "Q3"];
        for order in [
            [0, 1, 2],
            [2, 1, 0],
            [2, 0, 1],
            [1, 0, 2],
            [1, 2, 0],
            [0, 2, 1],
        ] {
            for delimiter in [",", "，", "\n", ", "] {
                for copies in 1..=3 {
                    let input = order.map(|i| words[i]).repeat(copies).join(delimiter);
                    let out = ordered_list(&input).unwrap();
                    assert_eq!(out, "A-2, Q3, 北区");
                    assert_eq!(ordered_list(&out), Some(out));
                }
            }
        }
        for bad in ["", "A,,B", "A,=1+1", "A,/path", "ab\0cd", "A;B", "A,ctrl+v"] {
            assert_eq!(ordered_list(bad), None);
        }
        assert!(ordered_list(&"x".repeat(49)).is_none());
    }

    #[test]
    fn prop_office_fields_require_exact_unique_unsigned_numbers() {
        let labels = ["销量".to_owned(), "Cost".to_owned()];
        for sep in [":", "：", "\t"] {
            for n in ["0", "2", "987654321012345"] {
                let first = format!("销量{sep} {n}");
                let second = format!("Cost{sep} 17");
                for page in [
                    format!("{first}\n{second}"),
                    format!("{second}\n去年销量: 57\n{first}"),
                ] {
                    assert_eq!(
                        extract_fields(&page, &labels),
                        Some(vec![n.to_owned(), "17".into()])
                    );
                    for extra in [&first, &second, "Cost: =2+9", "销量: 0"] {
                        assert_eq!(extract_fields(&format!("{page}\n{extra}"), &labels), None);
                    }
                }
                assert_eq!(extract_fields(&first, &labels), None);
                for v in [
                    "=SUM(A1)",
                    "-1",
                    "01",
                    "1e3",
                    "9.9",
                    "1\t2",
                    "9999999999999999",
                    "",
                ] {
                    assert_eq!(
                        extract_fields(&format!("{first}\nCost{sep}{v}"), &labels),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn prop_office_bulk_commands_bind_complete_titles_and_end_at_save() {
        for (cmd, steps) in [
            ("复制选中列表，去重排序后写入“~/日志 - Mousepad”并保存", 4),
            (
                "复制当前网页，提取“销量”和“成本”的数值，填入“数据.gnumeric - Gnumeric”当前单元格和右侧单元格并保存",
                8,
            ),
        ] {
            let mut plan = Plan::parse(cmd).unwrap();
            for i in 0..=steps {
                plan.step = i;
                assert_eq!(plan.pending(), i < steps);
            }
            for bad in [
                cmd.replace("并保存", ""),
                cmd.replace(" - ", " "),
                format!("{cmd}再发送"),
                cmd.replace("写入“", "写入“*").replace("填入“", "填入“*"),
            ] {
                assert!(Plan::parse(&bad).is_none());
            }
        }
    }
}
