use std::{
    collections::{BTreeMap, BTreeSet},
    ops::RangeInclusive,
    path::Path,
};

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use uuid::Uuid;

use crate::{
    import::Schedule,
    model::{self, Entry, ImportHistory, ImportedCourse, Result, State},
};

pub enum Scope {
    School(NaiveDate),
    Calendar(Option<RangeInclusive<DateTime<Utc>>>),
}

impl Scope {
    fn source(&self, path: &Path) -> Uuid {
        let path = path.to_string_lossy().to_lowercase();
        let key = match self {
            Self::School(monday) => format!("school:{monday}:{path}"),
            Self::Calendar(_) => format!("calendar:{path}"),
        };
        Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
    }

    fn can_remove(&self, course: &Entry) -> bool {
        match self {
            Self::School(_) => true,
            Self::Calendar(window) => course.start.is_some_and(|start| {
                window
                    .as_ref()
                    .is_some_and(|window| window.contains(&start))
            }),
        }
    }

    fn move_key<'a>(&self, course: &'a ImportedCourse) -> Option<(i64, MoveIdentity<'a>)> {
        let identity = course.identity.map(MoveIdentity::External);
        match self {
            Self::School(monday) => {
                let beijing = FixedOffset::east_opt(8 * 3600).expect("UTC+8");
                let date = course.entry.start?.with_timezone(&beijing).date_naive();
                let week = (date - *monday).num_days().div_euclid(7);
                Some((
                    week,
                    identity.unwrap_or(MoveIdentity::Title(&course.entry.title)),
                ))
            }
            Self::Calendar(_) => identity.map(|identity| (0, identity)),
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum MoveIdentity<'a> {
    External(Uuid),
    Title(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Remove,
    Update,
    Add,
}

pub struct Change {
    pub kind: ChangeKind,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
    pub protected: bool,
    pub selected: bool,
    id: Uuid,
    old_key: Option<Uuid>,
    new_course: Option<(Uuid, ImportedCourse)>,
}

impl Change {
    pub fn course(&self) -> &Entry {
        self.after
            .as_ref()
            .or(self.before.as_ref())
            .expect("import change has a course")
    }
}

pub struct Preview {
    pub changes: Vec<Change>,
    source: Uuid,
    history: ImportHistory,
}

impl Preview {
    pub fn new(state: &State, path: &Path, scope: Scope, schedule: Schedule) -> Result<Self> {
        let source = scope.source(path);
        let empty = ImportHistory::new();
        let previous = state.imports.get(&source).unwrap_or(&empty);
        if !state.imports.contains_key(&source) && schedule.entries.is_empty() {
            return Err("文件中没有可导入的课程".into());
        }
        if schedule.entries.values().any(|entry| !entry.validates()) {
            return Err("课表中有无效课程，请检查课程名称、教师、地点和时间".into());
        }

        let mut history = previous.clone();
        let mut changes = Vec::new();
        let mut incoming: ImportHistory = schedule
            .entries
            .into_iter()
            .map(|(id, entry)| {
                (
                    id,
                    ImportedCourse {
                        id,
                        entry,
                        identity: schedule.identity.get(&id).copied(),
                    },
                )
            })
            .collect();
        let owners: BTreeMap<_, _> = state
            .imports
            .iter()
            .flat_map(|(&owner, courses)| {
                courses
                    .iter()
                    .map(move |(&key, course)| (course.id, (owner, key)))
            })
            .collect();
        let mut matches: BTreeMap<_, _> = incoming
            .keys()
            .filter(|id| previous.contains_key(id))
            .map(|&id| (id, id))
            .collect();

        let mut new_groups = BTreeMap::<_, Vec<_>>::new();
        let mut old_groups = BTreeMap::<_, Vec<_>>::new();
        for (&id, course) in incoming.iter().filter(|(id, _)| !matches.contains_key(id)) {
            if let Some(key) = scope.move_key(course) {
                new_groups.entry(key).or_default().push(id);
            }
        }
        for (&id, course) in previous.iter().filter(|(id, _)| !matches.contains_key(id)) {
            if let Some(key) = scope.move_key(course) {
                old_groups.entry(key).or_default().push(id);
            }
        }
        for (key, new) in new_groups {
            if let ([new_id], Some([old_id])) =
                (new.as_slice(), old_groups.get(&key).map(Vec::as_slice))
            {
                matches.insert(*new_id, *old_id);
            }
        }
        let matched: BTreeSet<_> = matches.values().copied().collect();

        for (&key, course) in &mut incoming {
            let old_key = matches.get(&key).copied();
            let old = old_key.and_then(|id| previous.get(&id));
            let alias = schedule.aliases.get(&key).copied().filter(|id| {
                !state.entries.contains_key(&key)
                    && !owners.contains_key(id)
                    && state.entries.contains_key(id)
            });
            let occupied = owners
                .get(&key)
                .is_some_and(|&(_, other_key)| other_key != key);
            course.id = old.map_or_else(
                || {
                    alias.unwrap_or_else(|| {
                        if occupied {
                            Uuid::new_v5(&source, key.as_bytes())
                        } else {
                            key
                        }
                    })
                },
                |old| old.id,
            );
            let current = state.entries.get(&course.id);
            let other_owner = owners
                .get(&course.id)
                .is_some_and(|&(owner, _)| owner != source);
            let adopted = (!other_owner).then(|| (key, course.clone()));

            if old.is_some_and(|old| old.entry == course.entry) {
                if let Some((key, course)) = adopted {
                    history.insert(key, course);
                }
                continue;
            }

            let mut file_entry = course.entry.clone();
            if let Some(current) = current {
                file_entry.lead = current.lead;
                file_entry.done = current.done;
                file_entry.repeat = current.repeat;
                file_entry.conflict = current.conflict;
            }
            let merged = current.zip(old).and_then(|(current, old)| {
                model::merge_entry(Some(&old.entry), current, &course.entry)
            });
            let after = merged.as_ref().unwrap_or(&file_entry);
            if current == Some(after) {
                if let Some(old_key) = old_key {
                    history.remove(&old_key);
                }
                if let Some((key, course)) = adopted {
                    history.insert(key, course);
                }
                continue;
            }

            let legacy_title_only = alias.is_some()
                && current.is_some_and(|current| {
                    let mut renamed = current.clone();
                    renamed.title.clone_from(&file_entry.title);
                    renamed == file_entry
                });
            let protected = if old.is_some() {
                merged.is_none()
            } else {
                current.is_some() && !legacy_title_only
            };
            changes.push(Change {
                kind: if old.is_some() || current.is_some() {
                    ChangeKind::Update
                } else {
                    ChangeKind::Add
                },
                before: current.cloned(),
                after: Some(after.clone()),
                protected,
                selected: !protected,
                id: course.id,
                old_key,
                new_course: adopted,
            });
        }

        for (&key, course) in previous.iter().filter(|(key, _)| !matched.contains(key)) {
            if !scope.can_remove(&course.entry) {
                continue;
            }
            if let Some(current) = state.entries.get(&course.id) {
                let protected = *current != course.entry;
                changes.push(Change {
                    kind: ChangeKind::Remove,
                    before: Some(current.clone()),
                    after: None,
                    protected,
                    selected: !protected,
                    id: course.id,
                    old_key: Some(key),
                    new_course: None,
                });
            } else {
                history.remove(&key);
            }
        }
        changes.sort_by_key(|change| (change.kind, change.course().start, change.id));
        Ok(Self {
            changes,
            source,
            history,
        })
    }

    pub fn apply(&self, state: &mut State) -> Result<()> {
        let chosen = self.changes.iter().filter(|change| change.selected);
        if chosen
            .clone()
            .any(|change| state.entries.get(&change.id) != change.before.as_ref())
        {
            return Err("课表在预览期间已有更新，请返回并重新生成预览".into());
        }
        let mut entries = state.entries.clone();
        let mut history = self.history.clone();
        for change in chosen {
            if let Some(entry) = &change.after {
                entries.insert(change.id, entry.clone());
            } else {
                entries.remove(&change.id);
            }
            if let Some(key) = change.old_key {
                history.remove(&key);
            }
            if let Some((key, course)) = &change.new_course {
                history.insert(*key, course.clone());
            }
        }
        state.update_entries(entries);
        state.imports.insert(self.source, history);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{import, model::Alarm};

    const FILE: &str = "term.csv";
    const HEADER: &str = "课程名称,星期,开始节数,结束节数,老师,地点,周数\n";

    fn school(state: &State, file: &str, rows: &str) -> Preview {
        let monday = NaiveDate::from_ymd_opt(2030, 1, 7).unwrap();
        let csv = format!("{HEADER}{rows}");
        let entries = import::csv(csv.as_bytes(), monday, import::Campus::Changan).unwrap();
        Preview::new(
            state,
            Path::new(file),
            Scope::School(monday),
            Schedule {
                entries,
                ..Schedule::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn reimport_moves_and_cancels_courses_without_duplicating_them() {
        let mut state = State::default();
        let original = "课程甲,1,1,2,老师,A101,1\n课程乙,2,3,4,老师,B202,1\n";
        let first = school(&state, FILE, original);
        assert!(
            first
                .changes
                .iter()
                .all(|change| change.kind == ChangeKind::Add && change.selected)
        );
        first.apply(&mut state).unwrap();
        assert!(school(&state, FILE, original).changes.is_empty());

        let (&moved_id, moved) = state
            .entries
            .iter_mut()
            .find(|(_, entry)| entry.title == "课程甲")
            .unwrap();
        moved.lead = Some(25);
        let old_start = moved.start.unwrap();
        state.alarms.insert(
            moved_id,
            Alarm {
                due: old_start,
                snoozed: true,
                fired: false,
            },
        );
        let changed = "课程甲,1,5,6,老师,A101,1\n";
        let reimport = school(&state, FILE, changed);
        assert!(matches!(reimport.changes.as_slice(), [remove, update]
            if remove.kind == ChangeKind::Remove && update.kind == ChangeKind::Update
                && remove.selected && update.selected));
        reimport.apply(&mut state).unwrap();
        assert_eq!(state.entries.len(), 1);
        let course = &state.entries[&moved_id];
        assert!(course.start.unwrap() > old_start);
        assert_eq!(course.lead, Some(25));
        assert!(state.alarms.is_empty());
        assert!(school(&state, FILE, changed).changes.is_empty());
    }

    #[test]
    fn local_conflicts_require_selection_and_previews_reject_stale_entries() {
        let mut state = State::default();
        let original = "数据结构,1,1,2,老师,A101,1\n";
        school(&state, FILE, original).apply(&mut state).unwrap();
        let id = *state.entries.first_key_value().unwrap().0;
        state.entries.get_mut(&id).unwrap().place = "手工教室".into();
        let changed = "数据结构,1,1,2,老师,A202,1\n";
        let mut preview = school(&state, FILE, changed);
        assert!(preview.changes[0].protected);
        assert!(!preview.changes[0].selected);
        preview.apply(&mut state).unwrap();
        let json = serde_json::to_vec(&state).unwrap();
        let mut state: State = serde_json::from_slice(&json).unwrap();
        assert_eq!(state.entries[&id].place, "手工教室");
        assert!(!school(&state, FILE, changed).changes[0].selected);

        preview.changes[0].selected = true;
        state.entries.get_mut(&id).unwrap().teacher = "同步后的教师".into();
        assert!(preview.apply(&mut state).is_err());
        assert_eq!(state.entries[&id].place, "手工教室");
        let mut preview = school(&state, FILE, changed);
        preview.changes[0].selected = true;
        preview.apply(&mut state).unwrap();
        assert_eq!(state.entries[&id].place, "A202");
    }

    #[test]
    fn cancellations_are_scoped_to_tracked_files_and_preserve_manual_edits() {
        let mut state = State::default();
        let original = "数据结构,1,1,2,老师,A101,1\n";
        school(&state, FILE, original).apply(&mut state).unwrap();
        let id = *state.entries.first_key_value().unwrap().0;
        state.entries.get_mut(&id).unwrap().lead = None;
        let other = school(&state, "other.csv", "操作系统,2,3,4,老师,B202,1\n");
        assert_eq!(other.changes.len(), 1);
        other.apply(&mut state).unwrap();
        let mut preview = school(&state, FILE, "");
        assert!(matches!(preview.changes.as_slice(), [remove]
            if remove.kind == ChangeKind::Remove && remove.protected && !remove.selected));
        preview.changes[0].selected = true;
        preview.apply(&mut state).unwrap();
        assert!(!state.entries.contains_key(&id));
        assert_eq!(state.entries.len(), 1);
        assert!(school(&state, FILE, "").changes.is_empty());
    }

    #[test]
    fn identical_imports_adopt_legacy_data_and_do_not_restore_manual_deletions() {
        let mut state = State::default();
        let original = "课程甲,1,1,2,老师,A101,1\n课程乙,2,3,4,老师,B202,1\n";
        let monday = NaiveDate::from_ymd_opt(2030, 1, 7).unwrap();
        state.entries = import::csv(
            format!("{HEADER}{original}").as_bytes(),
            monday,
            import::Campus::Changan,
        )
        .unwrap();
        let first = school(&state, FILE, original);
        assert!(first.changes.is_empty());
        first.apply(&mut state).unwrap();
        let id = *state.entries.first_key_value().unwrap().0;
        state.entries.remove(&id);
        let second = school(&state, FILE, original);
        assert!(second.changes.is_empty());
        second.apply(&mut state).unwrap();
        assert!(!state.entries.contains_key(&id));
    }

    #[test]
    fn standalone_calendar_events_follow_uid_and_incomplete_files_keep_missing_courses() {
        let mut state = State::default();
        let now = "2030-01-07T00:00:00Z".parse().unwrap();
        let calendar = |state: &State, events: &str| {
            let bytes = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\n{events}END:VCALENDAR\r\n"
            );
            let parsed = import::ics(bytes.as_bytes(), now).unwrap();
            Preview::new(
                state,
                Path::new("calendar.ics"),
                Scope::Calendar((parsed.skipped == 0).then_some(parsed.window)),
                parsed.schedule,
            )
            .unwrap()
        };
        let event = |time| {
            format!(
                "BEGIN:VEVENT\r\nUID:lecture\r\nSUMMARY:讲座\r\nDTSTART:{time}\r\nEND:VEVENT\r\n"
            )
        };
        calendar(&state, &event("20300108T080000Z"))
            .apply(&mut state)
            .unwrap();
        let id = *state.entries.first_key_value().unwrap().0;
        let moved = calendar(&state, &event("20300109T080000Z"));
        assert!(matches!(moved.changes.as_slice(), [change] if change.kind == ChangeKind::Update));
        moved.apply(&mut state).unwrap();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(
            state.entries[&id].start.unwrap().to_rfc3339(),
            "2030-01-09T08:00:00+00:00"
        );
        let all_day = "BEGIN:VEVENT\r\nUID:all-day\r\nSUMMARY:全天\r\nDTSTART;VALUE=DATE:20300108\r\nEND:VEVENT\r\n";
        assert!(calendar(&state, all_day).changes.is_empty());
        let empty = calendar(&state, "");
        assert!(matches!(empty.changes.as_slice(), [change] if change.kind == ChangeKind::Remove));
    }
}
