//! Compose source, transform, placement and commit constraints. All input
//! outside quoted fields must be accounted for before a local write is allowed.
use super::{Kind, quoted};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    Copy,
    Web,
    Selection,
    Unique,
    Asc,
    Desc,
    Separator,
    Replace,
    Write,
    Home,
    Across,
    Verify,
    Save,
    Glue,
}
use Slot::*;

const WORDS: &[(Slot, &[&str])] = &[
    (Copy, &["复制", "拷贝"]),
    (
        Web,
        &["网页", "浏览器", "页面", "浏览器里的页面", "浏览器中的网页"],
    ),
    (
        Selection,
        &["选中", "选好", "高亮", "框选", "选取", "选定", "选区"],
    ),
    (
        Unique,
        &[
            "去重",
            "去个重",
            "去一下重",
            "去下重",
            "把重复的去掉",
            "删除重复项",
            "删掉重复项",
            "删掉重复的",
            "去掉重复",
            "重复的只留一条",
            "去除重复项",
            "去掉重复项",
            "去掉重复的",
            "重复的只保留一份",
            "重复项只保留一个",
            "重复的只保留一个",
            "同名的只留一个",
            "移除重复项",
            "剔除重复项",
            "重复项只留一份",
            "重复的只留一个",
        ],
    ),
    (Asc, &["升序", "正序", "从小到大", "由小到大", "从低到高"]),
    (Desc, &["降序", "倒序", "从大到小", "由大到小", "从高到低"]),
    (
        Separator,
        &[
            "逗号和空格",
            "逗号加上一个空格",
            "逗号和一个空格",
            "逗号后面跟一个空格",
            "逗号加空格",
            "逗号再加一个空格",
            "逗号后加空格",
            "逗号加一个空格",
            "逗号后跟一个空格",
            "逗号后面加一个空格",
        ],
    ),
    (
        Replace,
        &["替换", "覆盖", "重写", "替换掉", "覆盖掉", "换掉"],
    ),
    (
        Write,
        &[
            "写入",
            "填入",
            "填到",
            "填好",
            "写到",
            "填进",
            "录入",
            "输入",
            "填写",
            "写进",
            "填上",
            "写上",
            "填",
            "写",
            "写进去",
            "填进去",
            "填过去",
            "填上去",
            "写上去",
        ],
    ),
    (Home, &["A1", "a1"]),
    (
        Across,
        &[
            "横向",
            "横着",
            "向右",
            "往右",
            "横排",
            "从左到右",
            "自左向右",
        ],
    ),
    (
        Verify,
        &[
            "核对", "检查", "核实", "校对", "比对", "校验", "确认", "对照", "复核",
        ],
    ),
    (Save, &["保存", "存盘", "存好"]),
    (
        Glue,
        &[
            "帮我",
            "麻烦",
            "帮忙",
            "能不能",
            "一下子",
            "这里",
            "那个",
            "那份",
            "这段",
            "这张",
            "那些",
            "上面",
            "里边",
            "里面",
            "刚才",
            "已经",
            "也",
            "接下来再",
            "接着再",
            "现在",
            "帮我先",
            "麻烦你",
            "顺便",
            "一下再",
            "一遍再",
            "看一下",
            "没问题的话",
            "没错的话",
            "无误的话",
            "正确的话",
            "每一项",
            "各项",
            "之间",
            "作为分隔符",
            "隔开来",
            "连在一起",
            "按要求",
            "原本",
            "原来",
            "整份",
            "全篇",
            "旧内容",
            "第一行",
            "第一格",
            "一个个",
            "一格",
            "一格一格",
            "挨个",
            "依次把",
            "照这个顺序",
            "顺着",
            "那页",
            "里头",
            "这页",
            "给我",
            "就",
            "接下来",
            "完成",
            "完",
            "完了",
            "没问题",
            "没错",
            "后再",
            "按顺序",
            "隔一下",
            "串起来",
            "连起来",
            "原来的内容",
            "全部",
            "原有内容",
            "全都",
            "半角",
            "按照",
            "做",
            "进行",
            "并用",
            "每项",
            "请",
            "把",
            "将",
            "先",
            "再",
            "接着",
            "然后",
            "并",
            "并且",
            "最后",
            "之后",
            "后",
            "在",
            "从",
            "按",
            "用",
            "以",
            "到",
            "对",
            "的",
            "里",
            "中",
            "我",
            "上",
            "当前",
            "这个",
            "这份",
            "这些",
            "整篇",
            "整个",
            "整页",
            "名单",
            "清单",
            "列表",
            "名字",
            "条目",
            "文本",
            "文字",
            "数据",
            "内容",
            "全文",
            "原文",
            "原内容",
            "结果",
            "表格",
            "文件",
            "文档",
            "单元格",
            "格子",
            "起",
            "开始",
            "依次",
            "顺序",
            "逐个",
            "分别",
            "一行",
            "排好",
            "排序",
            "排好序",
            "排个序",
            "排一下序",
            "排下序",
            "排完序",
            "排列",
            "排一下",
            "分开",
            "隔开",
            "分隔",
            "连接",
            "英文",
            "一下",
            "下来",
            "无误",
            "正确",
            "一遍",
            "好",
            "一份",
            "吧",
            "了",
            "，",
            ",",
            "。",
            "；",
            ";",
            "、",
            "：",
            ":",
            " ",
        ],
    ),
];

fn fields(s: &str) -> Option<(Vec<String>, &str)> {
    let end = [
        "的数值",
        "的数字",
        "这几项",
        "，从",
        "，把",
        "，依次",
        "，按",
        "，到",
        "，将",
        "，填",
        "，写",
        "，在",
        "；",
        "。",
        "，然后",
        "，再",
    ]
    .iter()
    .filter_map(|mark| s.find(mark))
    .min()?;
    let values = s[..end]
        .split(['、', ',', '，', '和', '与'])
        .map(|raw| {
            let part = raw.trim();
            let name = quoted(part).unwrap_or(part);
            super::data::label(name).then(|| name.to_owned())
        })
        .collect::<Option<Vec<_>>>()?;
    if !(2..=6).contains(&values.len())
        || values.iter().collect::<BTreeSet<_>>().len() != values.len()
    {
        return None;
    }
    let tail = &s[end..];
    Some((
        values,
        ["的数值", "的数字", "这几项"]
            .iter()
            .find_map(|m| tail.strip_prefix(m))
            .unwrap_or(tail),
    ))
}

fn file(s: &str) -> Option<(&str, &str)> {
    let quoted = s.starts_with(['“', '"']);
    let raw = if quoted {
        &s[s.chars().next()?.len_utf8()..]
    } else {
        s
    };
    let len = if quoted {
        raw.find(if s.starts_with('“') { '”' } else { '"' })?
    } else {
        raw.bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            .count()
    };
    let name = &raw[..len];
    if name.starts_with('.')
        || name.len() > 160
        || name.contains(['/', '\\', '*'])
        || name.chars().any(char::is_control)
        || !(name.ends_with(".txt") || name.ends_with(".gnumeric"))
    {
        return None;
    }
    let tail = &raw[len..];
    Some((
        name,
        if quoted {
            &tail[tail.chars().next()?.len_utf8()..]
        } else {
            tail
        },
    ))
}

pub(super) fn parse(mut s: &str) -> Option<(Kind, &str)> {
    if s.len() > 900 || !(s.contains(".txt") || s.contains(".gnumeric")) {
        return None;
    }
    let mut slots = BTreeSet::new();
    let mut filename = None;
    let mut labels = None;
    while !s.is_empty() {
        if let Some((name, tail)) = file(s) {
            if filename.replace(name).is_some() {
                return None;
            }
            s = tail;
            continue;
        }
        if let Some(tail) = [
            "提取出",
            "提取",
            "取出",
            "找出",
            "读取",
            "拿到",
            "摘出",
            "抓取",
            "取一下",
            "抽取",
            "读出",
            "获取",
        ]
        .iter()
        .find_map(|v| s.strip_prefix(v))
        {
            let (names, tail) = fields(tail.trim_start())?;
            if labels.replace(names).is_some() {
                return None;
            }
            s = tail;
            continue;
        }
        let (slot, len) = WORDS
            .iter()
            .flat_map(|(slot, words)| words.iter().map(move |w| (*slot, *w)))
            .filter(|(_, word)| s.starts_with(word))
            .map(|(slot, word)| (slot, word.len()))
            .max_by_key(|x| x.1)?;
        // Never invert source and destination (e.g. replacing the web selection).
        if matches!(slot, Replace | Write) && !(slots.contains(&Copy) && slots.contains(&Web)) {
            return None;
        }
        if slot == Replace && !slots.contains(&Selection) {
            return None;
        }
        // "写入…从 A1 往右填" repeats the same placement.
        if slot == Write && slots.contains(&Across) && slots.contains(&Write) && &s[..len] == "填"
        {
            s = &s[len..];
            continue;
        }
        // A leading "保存前" is a condition, not an early save.
        if slot == Save && !slots.contains(&Verify) {
            s = s[len..].strip_prefix('前')?;
            if !slots.insert(Save) {
                return None;
            }
            continue;
        }
        if slot != Glue && !slots.insert(slot) && slot != Verify {
            return None;
        }
        s = &s[len..];
    }
    let name = filename?;
    for k in [Copy, Web, Save, Verify] {
        if !slots.remove(&k) {
            return None;
        }
    }
    if name.ends_with(".txt") && labels.is_none() {
        slots.remove(&Write);
        let descending = slots.remove(&Desc);
        if descending == slots.remove(&Asc)
            || slots != BTreeSet::from([Selection, Unique, Separator, Replace])
        {
            return None;
        }
        Some((Kind::Replace { descending }, name))
    } else if name.ends_with(".gnumeric") && slots == BTreeSet::from([Home, Across, Write]) {
        Some((Kind::Row(labels?), name))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_intent_composes_complete_constraints_only() {
        for src in ["网页选区", "浏览器里选好的名单", "页面中高亮的内容"] {
            for (order, descending) in [
                ("升序", false),
                ("由大到小", true),
                ("从小到大排好序", false),
                ("降序排个序", true),
                ("正序排一下序", false),
            ] {
                for save in ["保存前检查", "核对后存盘"] {
                    let chunks = [
                        format!("拷贝{src}"),
                        "去重".into(),
                        order.into(),
                        "用逗号加空格分隔".into(),
                        "覆盖“a.txt”全文".into(),
                        save.into(),
                    ];
                    for flip in [false, true] {
                        let mut parts = chunks.clone();
                        if flip {
                            parts.swap(1, 2);
                        }
                        let text = parts.join("；");
                        assert_eq!(parse(&text), Some((Kind::Replace { descending }, "a.txt")));
                        for part in &parts {
                            assert_eq!(parse(&text.replace(part, "")), None);
                        }
                        for extra in ["另存", "不要", "追加", "升序", "降序", "b.txt", "发送给他"]
                        {
                            assert_eq!(parse(&format!("{extra}{text}")), None);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn prop_intent_spoken_particles_preserve_write_constraints() {
        for action in ["填进去", "写入", "填上去"] {
            for check in ["复核", "检查一下确认无误", "核对一遍"] {
                let text = format!(
                    "拷贝那页网页，从中提取出甲和乙，从 a.gnumeric 的 A1 往右{action}，{check}后保存"
                );
                assert_eq!(
                    parse(&text),
                    Some((Kind::Row(vec!["甲".into(), "乙".into()]), "a.gnumeric"))
                );
                for invalid in ["不要", "取消", "往下"] {
                    assert_eq!(
                        parse(&text.replace(action, &format!("{invalid}{action}"))),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn prop_intent_row_bounds_order_and_ambiguity() {
        assert!(parse("替换网页选区，复制 a.txt，去重升序用逗号和空格分隔，检查后保存").is_none());
        for n in 1..=7 {
            let names = (0..n).rev().map(|i| format!("产品{i}")).collect::<Vec<_>>();
            let text = format!(
                "复制当前页面，提取{}的数字，从 a.gnumeric 的 A1 向右填写，复核后保存",
                names.join("、")
            );
            if (2..=6).contains(&n) {
                assert_eq!(parse(&text), Some((Kind::Row(names), "a.gnumeric")));
                for (a, b) in [
                    ("产品1", "产品0"),
                    ("A1", "B1"),
                    ("复核后保存", "保存后复核"),
                    ("向右", "向下"),
                    ("a.gnumeric", "../a.gnumeric"),
                    ("页面", "选区"),
                ] {
                    assert_eq!(parse(&text.replace(a, b)), None);
                }
            } else {
                assert_eq!(parse(&text), None);
            }
        }
    }
}
