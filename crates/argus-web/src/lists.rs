//! The family's lists and reminders: what `GET /api/lists` and
//! `GET /api/reminders` return, and the plain logic the Lists panel and
//! the Today card draw from (tested natively; the drawing is in
//! `web::lists`).

use serde::Deserialize;

/// `GET /api/lists`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ListsInfo {
    #[serde(default)]
    pub lists: Vec<List>,
    #[serde(default)]
    pub version: u64,
    /// Assistants, to say which of them added something.
    #[serde(default)]
    pub assistants: Option<Vec<Helper>>,
}

/// An assistant's id and name.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Helper {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct List {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Item {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub added_ms: i64,
    #[serde(default)]
    pub done_ms: Option<i64>,
}

impl List {
    /// What's still to get.
    pub fn open(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| !i.done)
    }

    /// Ticked off, most recent first.
    pub fn ticked(&self) -> Vec<&Item> {
        let mut v: Vec<&Item> = self.items.iter().filter(|i| i.done).collect();
        v.sort_by_key(|i| std::cmp::Reverse(i.done_ms));
        v
    }
}

/// `GET /api/reminders`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RemindersInfo {
    #[serde(default)]
    pub reminders: Vec<Reminder>,
    #[serde(default)]
    pub done: Vec<Reminder>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Reminder {
    pub id: String,
    pub text: String,
    pub due_ms: i64,
    #[serde(default)]
    pub person: Option<String>,
    #[serde(default)]
    pub repeat: String,
    #[serde(default)]
    pub done_ms: Option<i64>,
}

/// The repeats the server knows, with how the app says them.
pub const REPEATS: &[(&str, &str)] = &[
    ("never", "Once"),
    ("daily", "Every day"),
    ("weekdays", "Weekdays"),
    ("weekly", "Every week"),
    ("monthly", "Every month"),
];

/// "Every week", or nothing for a one-off.
pub fn repeat_label(repeat: &str) -> Option<&'static str> {
    REPEATS
        .iter()
        .find(|(k, _)| *k == repeat && *k != "never")
        .map(|(_, l)| *l)
}

/// The reminders to show on Today: those due already, then the rest of
/// today's (before `end_of_today`), soonest first.
pub fn for_today(list: &[Reminder], end_of_today: i64) -> Vec<&Reminder> {
    let mut v: Vec<&Reminder> = list
        .iter()
        .filter(|r| r.done_ms.is_none() && r.due_ms < end_of_today)
        .collect();
    v.sort_by_key(|r| r.due_ms);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rem(id: &str, due: i64, done: Option<i64>) -> Reminder {
        Reminder {
            id: id.into(),
            text: id.into(),
            due_ms: due,
            person: None,
            repeat: "never".into(),
            done_ms: done,
        }
    }

    #[test]
    fn today_shows_due_then_later_today() {
        let list = [
            rem("later", 50, None),
            rem("tomorrow", 200, None),
            rem("due", 10, None),
            rem("done", 5, Some(6)),
        ];
        let ids: Vec<&str> = for_today(&list, 100)
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(ids, ["due", "later"]);
        assert_eq!(repeat_label("weekly"), Some("Every week"));
        assert_eq!(repeat_label("never"), None);
    }

    #[test]
    fn lists_split_open_and_ticked() {
        let l: ListsInfo = serde_json::from_str(
            r#"{"version":3,"lists":[{"id":"a","name":"Shopping","items":[
              {"id":"1","text":"Milk","done":true,"done_ms":5,"added_ms":1},
              {"id":"2","text":"Eggs","added_ms":2},
              {"id":"3","text":"Bread","done":true,"done_ms":9,"added_ms":3}]}]}"#,
        )
        .unwrap();
        let s = &l.lists[0];
        assert_eq!(s.open().count(), 1);
        let t: Vec<&str> = s.ticked().iter().map(|i| i.text.as_str()).collect();
        assert_eq!(t, ["Bread", "Milk"]);
    }
}
