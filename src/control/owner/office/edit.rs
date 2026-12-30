//! A write plan has a finite tail. Only one observed omission can be repaired,
//! and the replacement has to pass the same readback before Save.
use super::*;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Step {
    SelectAll,
    Home,
    Type(usize),
    Tab,
    Enter,
    Right,
    Extend,
    Copy,
    Verify,
    Save,
}
use self::Step::*;

pub(super) struct Edit {
    pub values: Vec<String>,
    pub steps: VecDeque<Step>,
    retried: bool,
}

impl Edit {
    pub fn new(kind: &Kind, values: Vec<String>) -> Self {
        let mut steps = VecDeque::new();
        match kind {
            Kind::Replace { .. } => steps.extend([SelectAll, Type(0), SelectAll, Copy, Verify]),
            Kind::Sort => steps.push_back(Type(0)),
            Kind::Row(_) | Kind::Fill(_) => {
                let anchored = matches!(kind, Kind::Row(_));
                if anchored {
                    steps.push_back(Home);
                }
                for i in 0..values.len() {
                    if i != 0 {
                        steps.push_back(Tab);
                    }
                    steps.push_back(Type(i));
                }
                steps.push_back(Enter);
                if anchored {
                    select_row(&mut steps, values.len());
                }
            }
            _ => unreachable!(),
        }
        steps.push_back(Save);
        Self {
            values,
            steps,
            retried: false,
        }
    }

    pub fn verify(&mut self, read: &str) -> Result<(), ControlError> {
        let line = if self.values.len() == 1 {
            read
        } else {
            read.strip_suffix("\r\n")
                .or_else(|| read.strip_suffix('\n'))
                .unwrap_or(read)
        };
        let cells = line.split('\t').collect::<Vec<_>>();
        if cells.len() != self.values.len() {
            return Err(changed());
        }
        let mut differences = cells
            .iter()
            .zip(&self.values)
            .enumerate()
            .filter(|(_, (a, b))| **a != b.as_str());
        let Some((index, (actual, expected))) = differences.next() else {
            return Ok(());
        };
        if self.retried
            || differences.next().is_some()
            || actual.is_empty()
            || !one_omission(expected, actual)
        {
            return Err(changed());
        }
        self.retried = true;
        self.steps.clear();
        if cells.len() == 1 {
            self.steps
                .extend([SelectAll, Type(0), SelectAll, Copy, Verify]);
        } else {
            self.steps.push_back(Home);
            self.steps.extend(std::iter::repeat_n(Right, index));
            self.steps.extend([Type(index), Enter]);
            select_row(&mut self.steps, cells.len());
        }
        self.steps.push_back(Save);
        Ok(())
    }
}

fn select_row(steps: &mut VecDeque<Step>, width: usize) {
    steps.push_back(Home);
    steps.extend(std::iter::repeat_n(Extend, width - 1));
    steps.extend([Copy, Verify]);
}

fn one_omission(expected: &str, actual: &str) -> bool {
    if expected.chars().count() != actual.chars().count() + 1 {
        return false;
    }
    let mut it = expected.chars();
    actual.chars().all(|c| it.any(|e| e == c))
}

#[cfg(target_os = "linux")]
impl Plan {
    pub(super) async fn edit_next(
        &mut self,
        work: &Work,
        window: &WindowIdentity,
        dirty: bool,
    ) -> Result<Option<Update>, ControlError> {
        loop {
            let step = *self
                .edit
                .as_ref()
                .and_then(|e| e.steps.front())
                .ok_or_else(changed)?;
            if step == Verify {
                if !self.copied(work).await? {
                    return Ok(None);
                }
                let data = self.read_copy(work).await?;
                let edit = self.edit.as_mut().ok_or_else(changed)?;
                edit.steps.pop_front();
                edit.verify(&data)?;
                continue;
            }
            if step == Save && !dirty {
                return Ok(None);
            }
            let edit = self.edit.as_mut().ok_or_else(changed)?;
            edit.steps.pop_front();
            let action = match step {
                SelectAll => Some(instant::select_document()),
                Home => instant::parse("回到顶部"),
                Tab => instant::parse("按制表键"),
                Enter => instant::parse("回车"),
                Right => Some(Update::Ready(Action::Key {
                    chord: vec!["Right".into()],
                })),
                Extend => Some(instant::extend_row()),
                Type(i) => Some(Update::Ready(Action::Text(edit.values[i].clone()))),
                Copy => {
                    self.begin_copy(work, window).await?;
                    instant::parse("复制")
                }
                Save => instant::parse("保存"),
                Verify => unreachable!(),
            };
            return action.ok_or_else(changed).map(Some);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_edit_exact_or_single_verified_omission_only() {
        let text = "中a文, x";
        for i in 0..text.chars().count() {
            let mut short = text.to_string();
            short.remove(text.char_indices().nth(i).unwrap().0);
            let mut plan = Edit::new(&Kind::Replace { descending: false }, vec![text.into()]);
            plan.verify(&short).unwrap();
            assert_eq!(
                plan.steps,
                [SelectAll, Type(0), SelectAll, Copy, Verify, Save]
            );
            assert!(plan.verify(&short).is_err());
            plan.verify(text).unwrap();
        }
        for invalid in ["", "中a文, y", "文, x", "中a文, x\n", "中a文, x\t"] {
            let mut plan = Edit::new(&Kind::Replace { descending: false }, vec![text.into()]);
            assert!(plan.verify(invalid).is_err());
        }
    }

    #[test]
    fn prop_edit_repair_only_one_cell_at_requested_index() {
        for n in 2..=6 {
            let cells = (0..n).map(|i| format!("12{i}")).collect::<Vec<_>>();
            let make = || Edit::new(&Kind::Row(vec![]), cells.clone());
            for i in 0..n {
                let mut plan = make();
                assert_eq!(plan.steps.iter().filter(|&&s| s == Extend).count(), n - 1);
                assert_eq!(plan.steps.back(), Some(&Save));
                let mut read = cells.clone();
                read[i].remove(0);
                plan.verify(&read.join("\t")).unwrap();
                assert_eq!(plan.steps.iter().filter(|&&s| s == Right).count(), i);
                assert_eq!(plan.steps[i + 1], Type(i));
                assert_eq!(
                    plan.steps.iter().rev().take(3).copied().collect::<Vec<_>>(),
                    [Save, Verify, Copy]
                );
                assert!(plan.verify(&read.join("\t")).is_err());
                read[(i + 1) % n].remove(0);
                assert!(make().verify(&read.join("\t")).is_err());
                assert!(make().verify(&cells[..n - 1].join("\t")).is_err());
            }
        }
    }
}
