//! Other agents that may use this house, as `/api/assistants` lists them.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AssistantsInfo {
    #[serde(default)]
    pub assistants: Vec<Assistant>,
    /// Where on the server they connect.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub public_url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Assistant {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub last_used_ms: Option<i64>,
    /// Permission key to on or off ([`PERMISSIONS`]).
    #[serde(default)]
    pub can: BTreeMap<String, bool>,
    /// What it did last, newest first.
    #[serde(default)]
    pub log: Vec<LogLine>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct LogLine {
    pub at_ms: i64,
    pub text: String,
}

impl Assistant {
    pub fn may(&self, key: &str) -> bool {
        self.can.get(key).copied().unwrap_or(false)
    }
}

/// A switch in Settings.
pub struct Permission {
    pub key: &'static str,
    pub label: &'static str,
    /// The permission this one is no use without.
    pub needs: Option<&'static str>,
}

const fn p(key: &'static str, label: &'static str, needs: Option<&'static str>) -> Permission {
    Permission { key, label, needs }
}

pub const PERMISSIONS: &[Permission] = &[
    p("calendar", "See the calendar", None),
    p("calendar_change", "Change the calendar", Some("calendar")),
    p("lists", "See lists and reminders", None),
    p("lists_change", "Change lists and reminders", Some("lists")),
    p("activity", "See activity and the daily brief", None),
    p("cameras", "Look at any camera", None),
    p("house", "See sensors and the garage door", None),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_server() {
        let i: AssistantsInfo = serde_json::from_str(
            r#"{"assistants":[{"id":"a","name":"Bob","created_ms":1,"last_used_ms":null,
                "can":{"calendar":true,"calendar_change":false},
                "log":[{"at_ms":5,"text":"Added milk to Shopping"}]}],
                "path":"/api/mcp","public_url":null}"#,
        )
        .unwrap();
        let a = &i.assistants[0];
        assert!(a.may("calendar") && !a.may("calendar_change") && !a.may("house"));
        assert_eq!(a.log[0].text, "Added milk to Shopping");
    }
}
